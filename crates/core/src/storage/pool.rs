// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Myggiz B.V.

#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

//! SQLite connection pool with at-rest encryption via `age`.
//!
//! Lifecycle:
//!
//! 1. `Pool::open(data_dir, seed)`:
//!    - If `<data_dir>/skattr.sqlite.age` exists and
//!      `<data_dir>/skattr.sqlite` does not, decrypt .age → .sqlite.
//!    - Open a `rusqlite::Connection` on the plaintext file.
//!    - Apply pragmas: foreign_keys=ON, journal_mode=WAL, synchronous=NORMAL.
//!    - Run migrations.
//!    - Wrap the Connection in a `Mutex`.
//! 2. Queries via `pool.with(|c| { ... })` or `pool.transaction(|tx| { ... })`.
//! 3. `Pool::close(&self)`: `wal_checkpoint(TRUNCATE)` to fold the WAL into
//!    the main file, drop the Connection, encrypt plaintext → .age, then
//!    remove the plaintext DB, its `-wal`/`-shm` sidecars, and the sentinel.
//!    Idempotent + guarded, so it can run through a shared `Arc` at daemon
//!    teardown and a `Drop` backstop calls it for abnormal exits.
//!
//! Crash model: a `skattr.sqlite.open` sentinel is written while the
//! plaintext DB is live and removed on clean close. If the process dies
//! without closing, the plaintext `skattr.sqlite` remains on disk. The next
//! `Pool::open` re-encrypts that residue only after `PRAGMA quick_check`
//! reports `ok`. That check means the file is a consistent database, not
//! that every row payload was examined. A flipped byte inside a row payload
//! is not caught. A partial or corrupt plaintext is moved aside and, when an
//! `.age` exists, replaced by a decrypt of that file.
//!
//! The damaged bytes stay in the data directory, next to `skattr.sqlite.age`,
//! as `skattr.sqlite.corrupt-<stamp>.age`. WAL and SHM copies use the same
//! stamp: `skattr.sqlite-wal.corrupt-<stamp>.age` and
//! `skattr.sqlite-shm.corrupt-<stamp>.age`. They are age-encrypted with the
//! same storage passphrase as `skattr.sqlite.age`. Skattr never deletes them.
//! Delete the file when the crashed copy is no longer needed. If sealing
//! fails, the plaintext `skattr.sqlite.corrupt-<stamp>` is left in place and
//! the next open tries again. [`Recovery::FromOlderCopy`] is returned for the
//! restore itself and for any later open that still finds one of those
//! plaintext files.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use zeroize::Zeroizing;

use super::StorageErrorKind;
use crate::error::{CoreError, Result};
use crate::identity::derive::{hkdf_expand, INFO_STORAGE_V1};
use crate::identity::Seed;

/// Construct the typed error returned when an accessor runs against a
/// pool whose connection has already been taken (closed).
fn pool_closed() -> CoreError {
    CoreError::Storage(StorageErrorKind::Other("pool is closed".into()))
}

/// Whether this open should delete temps left by a dead process.
#[derive(Clone, Copy, PartialEq, Eq)]
enum TempCleanup {
    /// This caller owns the directory. Remove abandoned temps.
    RemoveAbandoned,
    /// Another process may be writing a temp here. Leave them.
    LeaveInUse,
}

/// What [`Pool::open`] did when a damaged database or an unsealed
/// quarantine was present.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Recovery {
    /// No rollback, and no unsealed `.corrupt-*` file was found.
    None,
    /// The pool is the last `.age`. `quarantine` is the damaged database:
    /// the `.age` file when sealing worked, otherwise the plaintext file
    /// still in the data directory.
    FromOlderCopy { quarantine: PathBuf },
}

/// A pool plus whether this open rolled back to an older encrypted copy.
pub struct Opened {
    /// The open pool.
    pub pool: Pool,
    /// `FromOlderCopy` when the live file was rejected, or when an unsealed
    /// `.corrupt-*` file from an earlier restore was still in the data directory.
    pub recovery: Recovery,
}

impl std::ops::Deref for Opened {
    type Target = Pool;
    fn deref(&self) -> &Pool {
        &self.pool
    }
}

impl std::ops::DerefMut for Opened {
    fn deref_mut(&mut self) -> &mut Pool {
        &mut self.pool
    }
}

/// SQLite connection pool. Single writer, WAL mode.
pub struct Pool {
    conn: Mutex<Option<rusqlite::Connection>>,
    encrypted_path: PathBuf,
    working_path: PathBuf,
    /// Marker file (`<data_dir>/skattr.sqlite.open`) present while the
    /// plaintext DB is live; removed on clean close / Drop.
    sentinel_path: PathBuf,
    /// `false` for `in_memory()` test pools — the Drop backstop is a no-op.
    persistent: bool,
    /// Age passphrase (hex of the HKDF output). Held by the pool so
    /// `close()` can re-encrypt without re-deriving.
    passphrase: Zeroizing<String>,
}

impl Pool {
    /// Open (or create) the storage DB under `data_dir`, keyed by `seed`.
    ///
    /// Removes abandoned atomic-write temps first. [`Self::open_attached`]
    /// skips that, for a second open of a directory a daemon is already using.
    pub fn open(data_dir: &Path, seed: &Seed) -> Result<Opened> {
        Self::open_inner(data_dir, seed, TempCleanup::RemoveAbandoned)
    }

    /// Like [`Self::open`], but does not delete temp files. Used when another
    /// process may be writing one in `data_dir`.
    #[cfg(any(test, feature = "test-harness"))]
    pub fn open_attached(data_dir: &Path, seed: &Seed) -> Result<Opened> {
        Self::open_inner(data_dir, seed, TempCleanup::LeaveInUse)
    }

    fn open_inner(data_dir: &Path, seed: &Seed, temps: TempCleanup) -> Result<Opened> {
        std::fs::create_dir_all(data_dir)?;
        if temps == TempCleanup::RemoveAbandoned {
            crate::fs_atomic::cleanup_abandoned_temps(data_dir);
            // Older builds wrote a fixed `skattr.snapshot` name.
            if let Err(e) = remove_file_retry(&data_dir.join("skattr.snapshot")) {
                tracing::warn!(
                    error_kind = ?e.kind(),
                    "failed to remove plaintext database snapshot"
                );
            }
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // Private to the owning user: the dir holds the encrypted DB +
            // sentinels. Enforce even if a prior umask created it 0755.
            std::fs::set_permissions(data_dir, std::fs::Permissions::from_mode(0o700))?;
        }
        let encrypted_path = data_dir.join("skattr.sqlite.age");
        let working_path = data_dir.join("skattr.sqlite");
        let sentinel_path = data_dir.join("skattr.sqlite.open");

        let storage_key = hkdf_expand::<32>(seed.as_bytes(), INFO_STORAGE_V1)?;
        let passphrase = Zeroizing::new(hex::encode(storage_key.as_ref()));

        // Crash residue: plaintext present before we touch anything. The clean
        // path is `.age` present + `.sqlite` absent, so a pre-existing `.sqlite`
        // means the prior run did not close cleanly. Computed BEFORE decrypt so
        // the clean path (which creates `.sqlite`) is never misclassified.
        let residue = working_path.exists();
        let mut sealed_leftover: Option<PathBuf> = None;

        // Decrypt .age → .sqlite if needed. A stale WAL from a discarded
        // plaintext must not be replayed onto the freshly decrypted file.
        if encrypted_path.exists() && !working_path.exists() {
            remove_wal_sidecars(&working_path)?;
            decrypt_db(&encrypted_path, &working_path, &passphrase)?;
            // The encrypted copy decrypted. Seal any damaged file kept from
            // an earlier attempt so it is not left as plaintext.
            sealed_leftover = seal_quarantined_plaintext(data_dir, &passphrase);
        }

        // SQLite treats a zero-byte file as a new empty database, so
        // `quick_check` would return ok and the residue branch would
        // overwrite a good `.age`. Do not open it.
        let empty_residue = residue && encrypted_path.exists() && file_is_empty(&working_path)?;

        let mut quarantine: Option<PathBuf> = None;
        let mut conn = if empty_residue {
            let (conn, path) = restore_from_encrypted(&working_path, &encrypted_path, &passphrase)?;
            quarantine = Some(path);
            conn
        } else {
            match rusqlite::Connection::open(&working_path) {
                Ok(conn) => conn,
                Err(e) if residue && encrypted_path.exists() && sqlite_error_is_corrupt(&e) => {
                    let (conn, path) =
                        restore_from_encrypted(&working_path, &encrypted_path, &passphrase)?;
                    quarantine = Some(path);
                    conn
                }
                Err(e) => {
                    return Err(CoreError::Storage(StorageErrorKind::Other(format!(
                        "open sqlite: {e}"
                    ))));
                }
            }
        };

        // Re-encrypt only a residue that passed quick_check. Restoring from
        // `.age` must not rewrite that file.
        let mut reencrypt_residue = false;
        if residue && quarantine.is_none() {
            match quick_check_ok(&conn) {
                Ok(true) => {
                    reencrypt_residue = true;
                    // The live file checked out, so a damaged copy set aside
                    // by an earlier failed restore is no longer the only copy.
                    sealed_leftover = seal_quarantined_plaintext(data_dir, &passphrase);
                }
                Ok(false) if encrypted_path.exists() => {
                    drop(conn);
                    let (restored, path) =
                        restore_from_encrypted(&working_path, &encrypted_path, &passphrase)?;
                    quarantine = Some(path);
                    conn = restored;
                }
                Ok(false) => {
                    return Err(CoreError::Storage(StorageErrorKind::Other(format!(
                        "plaintext database {} failed quick_check and no encrypted copy exists; left it in place",
                        working_path.display()
                    ))));
                }
                Err(e) => return Err(e),
            }
        }

        apply_pragmas(&conn)?;
        crate::storage::migrations::apply(&mut conn)?;

        // The plaintext stays live for this session and is encrypted again
        // at close.
        if reencrypt_residue {
            conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
                .map_err(|e| {
                    CoreError::Storage(StorageErrorKind::Other(format!("boot checkpoint: {e}")))
                })?;
            encrypt_db(&working_path, &encrypted_path, &passphrase)?;
            tracing::warn!("recovered crash residue: re-encrypted storage DB on boot");
        }

        // Mark the plaintext DB live (removed by close / Drop).
        std::fs::write(&sentinel_path, b"").map_err(|e| {
            CoreError::Storage(StorageErrorKind::Other(format!("write sentinel: {e}")))
        })?;

        Ok(Opened {
            pool: Self {
                conn: Mutex::new(Some(conn)),
                encrypted_path,
                working_path,
                sentinel_path,
                persistent: true,
                passphrase,
            },
            recovery: match quarantine {
                Some(quarantine) => Recovery::FromOlderCopy { quarantine },
                None => match sealed_leftover {
                    Some(quarantine) => {
                        tracing::warn!(
                            quarantine = %quarantine.display(),
                            "found an unsealed damaged database from an earlier restore"
                        );
                        Recovery::FromOlderCopy { quarantine }
                    }
                    None => Recovery::None,
                },
            },
        })
    }

    /// Execute a read-only closure under the connection lock.
    pub(crate) fn with<F, R>(&self, f: F) -> Result<R>
    where
        F: FnOnce(&rusqlite::Connection) -> Result<R>,
    {
        let guard = self.conn.lock().map_err(|_| {
            CoreError::Storage(StorageErrorKind::Other("pool mutex poisoned".into()))
        })?;
        let conn = guard.as_ref().ok_or_else(pool_closed)?;
        f(conn)
    }

    /// Execute a closure with a mutable connection under the lock. Use
    /// for INSERT/UPDATE/DELETE outside of an explicit transaction.
    pub(crate) fn with_mut<F, R>(&self, f: F) -> Result<R>
    where
        F: FnOnce(&mut rusqlite::Connection) -> Result<R>,
    {
        let mut guard = self.conn.lock().map_err(|_| {
            CoreError::Storage(StorageErrorKind::Other("pool mutex poisoned".into()))
        })?;
        let conn = guard.as_mut().ok_or_else(pool_closed)?;
        f(conn)
    }

    /// Run a closure inside a SQLite transaction. Commits on Ok, rolls
    /// back on Err.
    pub(crate) fn transaction<F, R>(&self, f: F) -> Result<R>
    where
        F: FnOnce(&rusqlite::Transaction<'_>) -> Result<R>,
    {
        let mut guard = self.conn.lock().map_err(|_| {
            CoreError::Storage(StorageErrorKind::Other("pool mutex poisoned".into()))
        })?;
        let conn = guard.as_mut().ok_or_else(pool_closed)?;
        let tx = conn
            .transaction()
            .map_err(|e| CoreError::Storage(StorageErrorKind::Other(format!("begin tx: {e}"))))?;
        let result = f(&tx)?;
        tx.commit()
            .map_err(|e| CoreError::Storage(StorageErrorKind::Other(format!("commit: {e}"))))?;
        Ok(result)
    }

    /// Graceful shutdown: checkpoint the WAL into the main DB, close the
    /// connection, encrypt plaintext → ciphertext, and remove the plaintext
    /// DB, its WAL/SHM sidecars, and the sentinel.
    ///
    /// Takes `&self` and is idempotent: it can be called through a shared
    /// `Arc<Pool>` at daemon teardown (sole ownership is NOT required), and a
    /// second call (or the `Drop` backstop) is a no-op once the plaintext is
    /// gone. In-memory pools (`persistent == false`) are a no-op.
    pub fn close(&self) -> Result<()> {
        if !self.persistent {
            return Ok(());
        }
        // Already closed (plaintext removed by a prior close) → nothing to do.
        // This guard is checked without holding a lock; it is safe because the
        // daemon teardown closes the pool from a single thread, and every other
        // `Arc<Pool>` clone is dropped sequentially after that (so a clone's
        // `Drop`-driven close only ever runs once the plaintext is already gone).
        if !self.working_path.exists() {
            return Ok(());
        }
        {
            let mut guard = self.conn.lock().map_err(|_| {
                CoreError::Storage(StorageErrorKind::Other(
                    "pool mutex poisoned during close".into(),
                ))
            })?;
            if let Some(conn) = guard.as_ref() {
                conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
                    .map_err(|e| {
                        CoreError::Storage(StorageErrorKind::Other(format!("wal_checkpoint: {e}")))
                    })?;
            }
            let _ = guard.take(); // drop the connection so SQLite releases the files
        }
        encrypt_db(&self.working_path, &self.encrypted_path, &self.passphrase)?;
        remove_plaintext_artifacts(&self.working_path, &self.sentinel_path);
        Ok(())
    }

    /// Return the highest applied migration version. Reads from the
    /// `schema_version` table that the migrations runner maintains.
    pub fn schema_version(&self) -> Result<u32> {
        self.with(|c| {
            let v: u32 = c
                .query_row(
                    "SELECT COALESCE(MAX(version), 0) FROM schema_version",
                    [],
                    |r| r.get(0),
                )
                .map_err(|e| {
                    CoreError::Storage(StorageErrorKind::Other(format!("schema_version: {e}")))
                })?;
            Ok(v)
        })
    }

    /// Write a consistent, encrypted snapshot of the live DB to `out_age`
    /// without closing the pool. Checkpoints the WAL, `VACUUM INTO` a temp
    /// plaintext copy, encrypts it under the storage passphrase, and removes
    /// the temp. Used by `Command::ExportBackup`.
    pub(crate) fn snapshot_encrypted(&self, out_age: &Path) -> Result<()> {
        let parent = match self.working_path.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
            _ => PathBuf::from("."),
        };
        // Unique name so two exports don't share a file, and so a crash
        // leftover matches `cleanup_abandoned_temps`.
        let snap =
            crate::fs_atomic::fresh_temp_path(&parent, std::ffi::OsStr::new("skattr.snapshot"));
        let result = (|| -> Result<()> {
            {
                let guard = self.conn.lock().map_err(|_| {
                    CoreError::Storage(StorageErrorKind::Other("pool mutex poisoned".into()))
                })?;
                let conn = guard.as_ref().ok_or_else(pool_closed)?;
                conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
                    .map_err(|e| {
                        CoreError::Storage(StorageErrorKind::Other(format!("checkpoint: {e}")))
                    })?;
                // Remove any stale snapshot from a previous crash-mid-export;
                // VACUUM INTO fails if the destination file already exists.
                let _ = std::fs::remove_file(&snap);
                // VACUUM INTO writes a consistent snapshot even with an active WAL.
                conn.execute("VACUUM INTO ?1", [snap.to_string_lossy().as_ref()])
                    .map_err(|e| {
                        CoreError::Storage(StorageErrorKind::Other(format!("vacuum into: {e}")))
                    })?;
            }
            encrypt_db(&snap, out_age, &self.passphrase)
        })();
        if let Err(e) = std::fs::remove_file(&snap) {
            if e.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!(
                    error_kind = ?e.kind(),
                    "failed to remove plaintext database snapshot"
                );
            }
        }
        result
    }

    /// Test-only: construct a Pool from an in-memory connection. Skips
    /// all encryption + file-path bookkeeping. Used by repo unit tests
    /// and integration tests under the `test-harness` feature.
    #[cfg(any(test, feature = "test-harness"))]
    #[allow(clippy::expect_used)]
    pub fn in_memory() -> Self {
        let mut conn = rusqlite::Connection::open_in_memory().expect("in-memory sqlite");
        apply_pragmas(&conn).expect("pragmas");
        crate::storage::migrations::apply(&mut conn).expect("migrations");
        Self {
            conn: Mutex::new(Some(conn)),
            encrypted_path: PathBuf::from("/dev/null"),
            working_path: PathBuf::from("/dev/null"),
            sentinel_path: PathBuf::from("/dev/null"),
            persistent: false,
            passphrase: Zeroizing::new(String::new()),
        }
    }

    /// Test-only: take the connection out of the pool to simulate a
    /// post-close state, so accessor error paths can be exercised.
    #[cfg(any(test, feature = "test-harness"))]
    pub(crate) fn take_conn_for_test(&self) {
        if let Ok(mut g) = self.conn.lock() {
            let _ = g.take();
        }
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        // Best-effort backstop for an abnormal exit / a clone that outlived an
        // explicit close. `close` is guarded (in-memory + already-closed → no-op)
        // and idempotent; errors can't be returned from Drop, so log + swallow.
        if let Err(e) = self.close() {
            tracing::warn!(error = %e, "Pool::drop close failed; plaintext may remain");
        }
    }
}

fn apply_pragmas(conn: &rusqlite::Connection) -> Result<()> {
    conn.pragma_update(None, "foreign_keys", "ON")
        .map_err(|e| {
            CoreError::Storage(StorageErrorKind::Other(format!("pragma foreign_keys: {e}")))
        })?;
    conn.pragma_update(None, "journal_mode", "WAL")
        .map_err(|e| {
            CoreError::Storage(StorageErrorKind::Other(format!("pragma journal_mode: {e}")))
        })?;
    conn.pragma_update(None, "synchronous", "NORMAL")
        .map_err(|e| {
            CoreError::Storage(StorageErrorKind::Other(format!("pragma synchronous: {e}")))
        })?;
    Ok(())
}

/// Fixed scrypt work factor (`N = 2^12`) for the at-rest DB. The passphrase is a
/// full-entropy derived key, so scrypt stretching is security-irrelevant; we pin
/// a fast, deterministic factor rather than age's device-speed auto-calibration,
/// whose output a slower/loaded machine's decrypt guard later rejects. The
/// factor is kept near the floor because this path runs on every close and on
/// every boot (crash-residue re-encrypt). See `transport::hs_key` for the full
/// rationale.
const AGE_WORK_FACTOR: u8 = 12;

/// Ceiling accepted on decrypt (`N = 2^22`) — a fixed bound in place of age's
/// per-device default, so a DB written with a higher device-calibrated factor is
/// always readable regardless of the reading machine's speed.
const AGE_MAX_WORK_FACTOR: u8 = 22;

fn decrypt_db(encrypted: &Path, plaintext: &Path, passphrase: &Zeroizing<String>) -> Result<()> {
    let ciphertext = std::fs::read(encrypted)?;
    let decryptor = age::Decryptor::new_buffered(&ciphertext[..])
        .map_err(|e| CoreError::Storage(StorageErrorKind::Other(format!("age decryptor: {e}"))))?;
    if !decryptor.is_scrypt() {
        return Err(CoreError::Storage(StorageErrorKind::Other(
            "unexpected age recipient type on storage DB".into(),
        )));
    }
    let mut identity = age::scrypt::Identity::new(age::secrecy::SecretString::from(
        passphrase.as_str().to_string(),
    ));
    identity.set_max_work_factor(AGE_MAX_WORK_FACTOR);
    let mut reader = decryptor
        .decrypt(std::iter::once(&identity as &dyn age::Identity))
        .map_err(|e| CoreError::Storage(StorageErrorKind::Other(format!("age decrypt: {e}"))))?;

    // The plaintext path appears only after a complete, durable write. A
    // failed decrypt must not leave a partial `skattr.sqlite` for the next
    // boot to treat as crash residue.
    crate::fs_atomic::atomic_write_with(plaintext, |out| {
        std::io::copy(&mut reader, out).map(|_| ())
    })
    .map_err(|e| CoreError::Storage(StorageErrorKind::Other(format!("write plaintext: {e}"))))?;
    Ok(())
}

fn wal_sidecars(working: &Path) -> [PathBuf; 2] {
    let mut wal = working.as_os_str().to_owned();
    wal.push("-wal");
    let mut shm = working.as_os_str().to_owned();
    shm.push("-shm");
    [PathBuf::from(wal), PathBuf::from(shm)]
}

fn remove_plaintext_artifacts(working: &Path, sentinel: &Path) {
    // Sentinel last, and only after the DB file itself is gone.
    if let Err(e) = remove_file_retry(working) {
        tracing::warn!(
            error_kind = ?e.kind(),
            "failed to remove plaintext database file"
        );
        for sidecar in wal_sidecars(working) {
            if let Err(err) = remove_file_retry(&sidecar) {
                tracing::warn!(
                    error_kind = ?err.kind(),
                    "failed to remove plaintext database sidecar"
                );
            }
        }
        return;
    }
    for sidecar in wal_sidecars(working) {
        if let Err(e) = remove_file_retry(&sidecar) {
            tracing::warn!(
                error_kind = ?e.kind(),
                "failed to remove plaintext database sidecar"
            );
        }
    }
    if let Err(e) = remove_file_retry(sentinel) {
        tracing::warn!(
            error_kind = ?e.kind(),
            "failed to remove plaintext database sentinel"
        );
    }
}

fn remove_file_retry(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => {
            #[cfg(windows)]
            if crate::fs_atomic::is_transient_sharing(&e) {
                std::thread::sleep(std::time::Duration::from_millis(50));
                return match std::fs::remove_file(path) {
                    Ok(()) => Ok(()),
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
                    Err(err) => Err(err),
                };
            }
            Err(e)
        }
    }
}

fn remove_wal_sidecars(working: &Path) -> Result<()> {
    for sidecar in wal_sidecars(working) {
        match std::fs::remove_file(&sidecar) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(CoreError::Storage(StorageErrorKind::Other(format!(
                    "remove plaintext sidecar: {e}"
                ))));
            }
        }
    }
    Ok(())
}

fn sqlite_error_is_corrupt(err: &rusqlite::Error) -> bool {
    matches!(
        err.sqlite_error_code(),
        Some(rusqlite::ErrorCode::DatabaseCorrupt | rusqlite::ErrorCode::NotADatabase)
    )
}

/// `Ok(true)` only when `PRAGMA quick_check` returns a single `ok`.
/// Corruption errors are `Ok(false)` so the caller can restore from `.age`
/// instead of treating them as a fatal open failure.
fn quick_check_ok(conn: &rusqlite::Connection) -> Result<bool> {
    let mut stmt = match conn.prepare("PRAGMA quick_check") {
        Ok(stmt) => stmt,
        Err(e) if sqlite_error_is_corrupt(&e) => return Ok(false),
        Err(e) => {
            return Err(CoreError::Storage(StorageErrorKind::Other(format!(
                "quick_check: {e}"
            ))));
        }
    };
    let mut rows = match stmt.query([]) {
        Ok(rows) => rows,
        Err(e) if sqlite_error_is_corrupt(&e) => return Ok(false),
        Err(e) => {
            return Err(CoreError::Storage(StorageErrorKind::Other(format!(
                "quick_check: {e}"
            ))));
        }
    };
    let mut saw_ok = false;
    let mut saw_bad = false;
    loop {
        match rows.next() {
            Ok(Some(row)) => {
                let msg: String = row.get(0).map_err(|e| {
                    CoreError::Storage(StorageErrorKind::Other(format!("quick_check: {e}")))
                })?;
                if msg == "ok" {
                    saw_ok = true;
                } else {
                    saw_bad = true;
                }
            }
            Ok(None) => break,
            Err(e) if sqlite_error_is_corrupt(&e) => return Ok(false),
            Err(e) => {
                return Err(CoreError::Storage(StorageErrorKind::Other(format!(
                    "quick_check: {e}"
                ))));
            }
        }
    }
    Ok(saw_ok && !saw_bad)
}

fn restore_from_encrypted(
    working: &Path,
    encrypted: &Path,
    passphrase: &Zeroizing<String>,
) -> Result<(rusqlite::Connection, PathBuf)> {
    let moved = quarantine_plaintext(working)?;
    decrypt_db(encrypted, working, passphrase)?;
    // The `.age` is the last clean copy, older than the crashed session.
    // Sealing is best-effort. The working file is already the restored copy,
    // so a seal error is logged and the plaintext quarantine is kept.
    let quarantine = seal_moved(&moved, passphrase)?;
    tracing::warn!(
        quarantine = %quarantine.display(),
        "restored storage from the last encrypted copy; damaged database kept"
    );
    let conn = rusqlite::Connection::open(working)
        .map_err(|e| CoreError::Storage(StorageErrorKind::Other(format!("open sqlite: {e}"))))?;
    Ok((conn, quarantine))
}

fn seal_moved(moved: &[PathBuf], passphrase: &Zeroizing<String>) -> Result<PathBuf> {
    let Some(fallback) = moved.first() else {
        return Err(CoreError::Storage(StorageErrorKind::Other(
            "quarantine produced no file to encrypt".into(),
        )));
    };
    let mut reported = None;
    for path in moved {
        if !path.exists() {
            continue;
        }
        match seal_one(path, passphrase) {
            Ok(sealed) => {
                if reported.is_none() {
                    reported = Some(sealed);
                }
            }
            Err(_) => {
                tracing::warn!("failed to encrypt quarantined database; plaintext left in place");
                if reported.is_none() {
                    reported = Some(path.clone());
                }
            }
        }
    }
    Ok(reported.unwrap_or_else(|| fallback.clone()))
}

#[cfg(test)]
thread_local! {
    static FAIL_NEXT_SEAL: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
fn fail_next_seal() {
    FAIL_NEXT_SEAL.with(|flag| flag.set(true));
}

fn seal_one(path: &Path, passphrase: &Zeroizing<String>) -> Result<PathBuf> {
    #[cfg(test)]
    if FAIL_NEXT_SEAL.with(|flag| flag.replace(false)) {
        return Err(CoreError::Storage(StorageErrorKind::Other(
            "encrypt quarantined database failed".into(),
        )));
    }
    let name = path.file_name().ok_or_else(|| {
        CoreError::Storage(StorageErrorKind::Other(
            "quarantine path has no file name".into(),
        ))
    })?;
    let sealed = path.with_file_name(format!("{}.age", name.to_string_lossy()));
    encrypt_db(path, &sealed, passphrase)?;
    remove_file_retry(path).map_err(|e| {
        CoreError::Storage(StorageErrorKind::Other(format!(
            "remove quarantined plaintext {}: {e}",
            path.display()
        )))
    })?;
    Ok(sealed)
}

fn quarantine_plaintext(working: &Path) -> Result<Vec<PathBuf>> {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let mut moved = Vec::new();
    moved.push(move_aside(working, stamp)?);
    for sidecar in wal_sidecars(working) {
        match move_aside(&sidecar, stamp) {
            Ok(dest) => moved.push(dest),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => match std::fs::remove_file(&sidecar) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    return Err(CoreError::Storage(StorageErrorKind::Other(format!(
                        "remove plaintext sidecar: {e}"
                    ))));
                }
            },
        }
    }
    Ok(moved)
}

/// Seal leftover plaintext quarantines. Returns the main database's path:
/// the `.age` when sealing worked, otherwise the plaintext file.
fn seal_quarantined_plaintext(data_dir: &Path, passphrase: &Zeroizing<String>) -> Option<PathBuf> {
    let entries = match std::fs::read_dir(data_dir) {
        Ok(entries) => entries,
        Err(_) => return None,
    };
    let mut reported = None;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !is_quarantine_plaintext(&name) {
            continue;
        }
        let path = entry.path();
        let main = is_main_quarantine_plaintext(&name);
        let sealed = path.with_file_name(format!("{name}.age"));
        match encrypt_db(&path, &sealed, passphrase) {
            Ok(()) => {
                if let Err(e) = remove_file_retry(&path) {
                    tracing::warn!(
                        error_kind = ?e.kind(),
                        "failed to remove quarantined plaintext database"
                    );
                }
                if main && reported.is_none() {
                    reported = Some(sealed);
                }
            }
            Err(_) => {
                tracing::warn!("failed to encrypt quarantined database; plaintext left in place");
                if main && reported.is_none() {
                    reported = Some(path);
                }
            }
        }
    }
    reported
}

fn is_main_quarantine_plaintext(name: &str) -> bool {
    name.starts_with("skattr.sqlite.corrupt-") && !name.ends_with(".age")
}

fn is_quarantine_plaintext(name: &str) -> bool {
    (name.starts_with("skattr.sqlite.corrupt-")
        || name.starts_with("skattr.sqlite-wal.corrupt-")
        || name.starts_with("skattr.sqlite-shm.corrupt-"))
        && !name.ends_with(".age")
}

fn file_is_empty(path: &Path) -> Result<bool> {
    let meta = std::fs::metadata(path)
        .map_err(|e| CoreError::Storage(StorageErrorKind::Other(format!("stat plaintext: {e}"))))?;
    Ok(meta.len() == 0)
}

fn move_aside(path: &Path, stamp: u128) -> std::io::Result<PathBuf> {
    let name = path.file_name().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "path has no file name")
    })?;
    let dest = path.with_file_name(format!("{}.corrupt-{stamp}", name.to_string_lossy()));
    std::fs::rename(path, &dest)?;
    Ok(dest)
}

fn encrypt_db(plaintext: &Path, encrypted: &Path, passphrase: &Zeroizing<String>) -> Result<()> {
    let mut recipient = age::scrypt::Recipient::new(age::secrecy::SecretString::from(
        passphrase.as_str().to_string(),
    ));
    recipient.set_work_factor(AGE_WORK_FACTOR);
    let encryptor =
        age::Encryptor::with_recipients(std::iter::once(&recipient as &dyn age::Recipient))
            .map_err(|e| {
                CoreError::Storage(StorageErrorKind::Other(format!("age recipients: {e}")))
            })?;

    let mut input = std::fs::File::open(plaintext)?;
    crate::fs_atomic::atomic_write_with(encrypted, |out| {
        let mut writer = encryptor.wrap_output(out)?;
        std::io::copy(&mut input, &mut writer)?;
        writer.finish()?;
        Ok(())
    })
    .map_err(|e| CoreError::Storage(StorageErrorKind::Other(format!("write ciphertext: {e}"))))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn quarantine_files(dir: &Path) -> Vec<std::path::PathBuf> {
        let mut paths: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|ent| ent.unwrap().path())
            .filter(|path| {
                let name = path.file_name().unwrap().to_string_lossy();
                name.contains(".corrupt-") && !name.ends_with(".age")
            })
            .collect();
        paths.sort();
        paths
    }

    fn dir_has_sealed_quarantine(dir: &Path) -> bool {
        std::fs::read_dir(dir).unwrap().any(|ent| {
            let name = ent.unwrap().file_name().to_string_lossy().into_owned();
            name.contains(".corrupt-") && name.ends_with(".age")
        })
    }

    fn dir_has_plaintext_quarantine(dir: &Path) -> bool {
        std::fs::read_dir(dir).unwrap().any(|ent| {
            let name = ent.unwrap().file_name().to_string_lossy().into_owned();
            name.contains(".corrupt-") && !name.ends_with(".age")
        })
    }

    fn dir_has_atomic_temp(dir: &Path) -> bool {
        std::fs::read_dir(dir)
            .unwrap()
            .any(|ent| ent.unwrap().file_name().to_string_lossy().contains(".tmp-"))
    }

    #[test]
    fn in_memory_pool_has_migrated_schema() {
        let pool = Pool::in_memory();
        let count: i64 = pool
            .with(|c| {
                c.query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='contacts'",
                    [],
                    |r| r.get(0),
                )
                .map_err(|e| CoreError::Storage(StorageErrorKind::Other(e.to_string())))
            })
            .unwrap();
        assert_eq!(count, 1);
    }

    #[test]
    fn close_checkpoints_wal_and_removes_all_plaintext_files() {
        let tmp = tempfile::tempdir().unwrap();
        let seed = Seed::generate().unwrap();
        let pool = Pool::open(tmp.path(), &seed).unwrap();
        pool.with_mut(|c| {
            c.execute(
                "INSERT INTO identity (id, public_key, created_at) VALUES (1, ?1, ?2)",
                rusqlite::params![&[0xAAu8; 32][..], 7i64],
            )
            .map_err(|e| CoreError::Storage(StorageErrorKind::Other(e.to_string())))?;
            Ok(())
        })
        .unwrap();
        pool.close().unwrap();

        assert!(!tmp.path().join("skattr.sqlite").exists());
        assert!(!tmp.path().join("skattr.sqlite-wal").exists());
        assert!(!tmp.path().join("skattr.sqlite-shm").exists());
        assert!(tmp.path().join("skattr.sqlite.age").exists());

        let pool = Pool::open(tmp.path(), &seed).unwrap();
        let ts: i64 = pool
            .with(|c| {
                c.query_row("SELECT created_at FROM identity WHERE id = 1", [], |r| {
                    r.get(0)
                })
                .map_err(|e| CoreError::Storage(StorageErrorKind::Other(e.to_string())))
            })
            .unwrap();
        assert_eq!(ts, 7);
        pool.close().unwrap();
    }

    #[test]
    fn accessor_after_close_returns_typed_error() {
        let pool = Pool::in_memory();
        pool.take_conn_for_test();
        let err = pool.with(|_| Ok(())).expect_err("closed pool must error");
        assert!(matches!(err, CoreError::Storage(_)));
    }

    #[test]
    fn open_close_roundtrip_preserves_data() {
        let tmp = tempfile::tempdir().unwrap();
        let seed = Seed::generate().unwrap();

        // Open, write a row, close.
        let pool = Pool::open(tmp.path(), &seed).unwrap();
        pool.with_mut(|c| {
            c.execute(
                "INSERT INTO identity (id, public_key, created_at) VALUES (1, ?1, ?2)",
                rusqlite::params![&[0xAAu8; 32][..], 12345i64],
            )
            .map_err(|e| CoreError::Storage(StorageErrorKind::Other(e.to_string())))?;
            Ok(())
        })
        .unwrap();
        pool.close().unwrap();

        // Plaintext file is gone; encrypted file exists.
        assert!(!tmp.path().join("skattr.sqlite").exists());
        assert!(tmp.path().join("skattr.sqlite.age").exists());

        // Reopen with the same seed, read the row back.
        let pool = Pool::open(tmp.path(), &seed).unwrap();
        let (pub_len, ts): (usize, i64) = pool
            .with(|c| {
                c.query_row(
                    "SELECT LENGTH(public_key), created_at FROM identity WHERE id = 1",
                    [],
                    |r| Ok((r.get::<_, i64>(0)? as usize, r.get(1)?)),
                )
                .map_err(|e| CoreError::Storage(StorageErrorKind::Other(e.to_string())))
            })
            .unwrap();
        assert_eq!(pub_len, 32);
        assert_eq!(ts, 12345);
        pool.close().unwrap();
    }

    #[test]
    fn crash_residue_is_reencrypted_on_open_and_sentinel_tracks_live_state() {
        let tmp = tempfile::tempdir().unwrap();
        let seed = Seed::generate().unwrap();

        // First clean session: sentinel exists while live; close removes it.
        // `seen_messages` is an unconstrained multi-row table (`identity` is a
        // singleton via `CHECK (id = 1)`, so it cannot hold two rows).
        let pool = Pool::open(tmp.path(), &seed).unwrap();
        assert!(tmp.path().join("skattr.sqlite.open").exists());
        pool.with_mut(|c| {
            c.execute(
                "INSERT INTO seen_messages (sender, message_id, seen_at) VALUES (?1, ?2, ?3)",
                rusqlite::params![&[0xBBu8; 32][..], &[0x01u8; 16][..], 11i64],
            )
            .map_err(|e| CoreError::Storage(StorageErrorKind::Other(e.to_string())))?;
            Ok(())
        })
        .unwrap();
        pool.close().unwrap();
        assert!(
            !tmp.path().join("skattr.sqlite.open").exists(),
            "sentinel removed on clean close"
        );

        // Simulate a crash mid-session: open, write more, then mem::forget so no
        // close + no Drop runs — plaintext + sentinel are left on disk.
        {
            let pool = Pool::open(tmp.path(), &seed).unwrap();
            pool.with_mut(|c| {
                c.execute(
                    "INSERT INTO seen_messages (sender, message_id, seen_at) VALUES (?1, ?2, ?3)",
                    rusqlite::params![&[0xCCu8; 32][..], &[0x02u8; 16][..], 22i64],
                )
                .map_err(|e| CoreError::Storage(StorageErrorKind::Other(e.to_string())))?;
                c.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
                    .map_err(|e| CoreError::Storage(StorageErrorKind::Other(e.to_string())))?;
                Ok(())
            })
            .unwrap();
            std::mem::forget(pool);
        }
        assert!(
            tmp.path().join("skattr.sqlite").exists(),
            "crash left plaintext residue"
        );

        // Next boot: open detects residue and re-encrypts to .age; both rows survive.
        let pool = Pool::open(tmp.path(), &seed).unwrap();
        let n: i64 = pool
            .with(|c| {
                c.query_row("SELECT COUNT(*) FROM seen_messages", [], |r| r.get(0))
                    .map_err(|e| CoreError::Storage(StorageErrorKind::Other(e.to_string())))
            })
            .unwrap();
        assert_eq!(n, 2, "both rows survive crash + re-encrypt-on-boot");
        pool.close().unwrap();

        // The reopened+closed .age reflects both rows.
        let pool = Pool::open(tmp.path(), &seed).unwrap();
        let n: i64 = pool
            .with(|c| {
                c.query_row("SELECT COUNT(*) FROM seen_messages", [], |r| r.get(0))
                    .map_err(|e| CoreError::Storage(StorageErrorKind::Other(e.to_string())))
            })
            .unwrap();
        assert_eq!(n, 2);
        pool.close().unwrap();
    }

    #[test]
    fn drop_without_close_encrypts_persistent_pool() {
        let tmp = tempfile::tempdir().unwrap();
        let seed = Seed::generate().unwrap();
        {
            let pool = Pool::open(tmp.path(), &seed).unwrap();
            pool.with_mut(|c| {
                c.execute(
                    "INSERT INTO seen_messages (sender, message_id, seen_at) VALUES (?1, ?2, ?3)",
                    rusqlite::params![&[0xDDu8; 32][..], &[0x01u8; 16][..], 33i64],
                )
                .map_err(|e| CoreError::Storage(StorageErrorKind::Other(e.to_string())))?;
                Ok(())
            })
            .unwrap();
            // No close(): pool drops at end of scope → Drop safety-net runs.
        }
        assert!(
            !tmp.path().join("skattr.sqlite").exists(),
            "Drop removed plaintext"
        );
        assert!(
            !tmp.path().join("skattr.sqlite.open").exists(),
            "Drop removed sentinel"
        );
        assert!(
            tmp.path().join("skattr.sqlite.age").exists(),
            "Drop encrypted to .age"
        );
        let pool = Pool::open(tmp.path(), &seed).unwrap();
        let n: i64 = pool
            .with(|c| {
                c.query_row("SELECT COUNT(*) FROM seen_messages", [], |r| r.get(0))
                    .map_err(|e| CoreError::Storage(StorageErrorKind::Other(e.to_string())))
            })
            .unwrap();
        assert_eq!(n, 1);
        pool.close().unwrap();
    }

    #[test]
    fn drop_after_close_is_noop_no_double_encrypt() {
        let tmp = tempfile::tempdir().unwrap();
        let seed = Seed::generate().unwrap();
        let pool = Pool::open(tmp.path(), &seed).unwrap();
        pool.close().unwrap(); // removes working_path; self drops → Drop sees it gone.
        assert!(tmp.path().join("skattr.sqlite.age").exists());
        // Reopen still works (the .age wasn't corrupted by a double-encrypt).
        Pool::open(tmp.path(), &seed).unwrap().close().unwrap();
    }

    #[test]
    fn in_memory_drop_is_noop() {
        let pool = Pool::in_memory();
        drop(pool); // must not panic / must not touch /dev/null
    }

    #[test]
    fn open_with_wrong_seed_fails() {
        let tmp = tempfile::tempdir().unwrap();
        let seed_a = Seed::generate().unwrap();
        let seed_b = Seed::generate().unwrap();

        let pool = Pool::open(tmp.path(), &seed_a).unwrap();
        pool.close().unwrap();

        let err = Pool::open(tmp.path(), &seed_b)
            .err()
            .expect("wrong seed must fail to decrypt");
        assert!(matches!(err, CoreError::Storage(_)));
    }

    #[test]
    fn transaction_commits_on_ok() {
        let pool = Pool::in_memory();
        pool.transaction(|tx| {
            tx.execute(
                "INSERT INTO identity (id, public_key, created_at) VALUES (1, ?1, ?2)",
                rusqlite::params![&[0xBBu8; 32][..], 999i64],
            )
            .map_err(|e| CoreError::Storage(StorageErrorKind::Other(e.to_string())))?;
            Ok(())
        })
        .unwrap();
        let count: i64 = pool
            .with(|c| {
                c.query_row("SELECT COUNT(*) FROM identity", [], |r| r.get(0))
                    .map_err(|e| CoreError::Storage(StorageErrorKind::Other(e.to_string())))
            })
            .unwrap();
        assert_eq!(count, 1);
    }

    #[test]
    fn transaction_rolls_back_on_err() {
        let pool = Pool::in_memory();
        let err = pool.transaction::<_, ()>(|tx| {
            tx.execute(
                "INSERT INTO identity (id, public_key, created_at) VALUES (1, ?1, ?2)",
                rusqlite::params![&[0xCCu8; 32][..], 100i64],
            )
            .map_err(|e| CoreError::Storage(StorageErrorKind::Other(e.to_string())))?;
            Err(CoreError::Storage(StorageErrorKind::Other(
                "force rollback".into(),
            )))
        });
        assert!(err.is_err());
        let count: i64 = pool
            .with(|c| {
                c.query_row("SELECT COUNT(*) FROM identity", [], |r| r.get(0))
                    .map_err(|e| CoreError::Storage(StorageErrorKind::Other(e.to_string())))
            })
            .unwrap();
        assert_eq!(count, 0, "transaction closure Err must roll back");
    }

    #[test]
    fn snapshot_encrypted_produces_decryptable_db() {
        let dir = tempfile::tempdir().unwrap();
        let seed = crate::identity::Seed::generate().unwrap();
        let pool = Pool::open(dir.path(), &seed).unwrap();
        // write a row so the snapshot has content
        pool.with_mut(|c| {
            c.execute("CREATE TABLE t(x)", []).unwrap();
            c.execute("INSERT INTO t VALUES (42)", []).unwrap();
            Ok(())
        })
        .unwrap();
        let out = dir.path().join("snap.age");
        pool.snapshot_encrypted(&out).unwrap();
        assert!(out.exists(), "snapshot .age written");
        // temp plaintext snapshot must be gone
        assert!(
            !std::fs::read_dir(dir.path()).unwrap().any(|ent| {
                ent.unwrap()
                    .file_name()
                    .to_string_lossy()
                    .contains(".skattr.snapshot.tmp-")
            }),
            "snapshot plaintext temp must be gone"
        );
        // decrypt-verify the snapshot round-trips the row
        let restored = dir.path().join("restored.sqlite");
        decrypt_db(&out, &restored, &pool.passphrase).unwrap();
        let conn = rusqlite::Connection::open(&restored).unwrap();
        let x: i64 = conn.query_row("SELECT x FROM t", [], |r| r.get(0)).unwrap();
        assert_eq!(x, 42);
        pool.close().unwrap();
        std::fs::write(dir.path().join("skattr.snapshot"), b"leftover-plaintext").unwrap();
        let pool = Pool::open(dir.path(), &seed).unwrap();
        assert!(
            !dir.path().join("skattr.snapshot").exists(),
            "open removes a snapshot left by a crashed export"
        );
        assert!(matches!(pool.recovery, Recovery::None));
        pool.close().unwrap();
    }

    #[test]
    fn truncated_age_does_not_leave_partial_plaintext() {
        let tmp = tempfile::tempdir().unwrap();
        let seed = Seed::generate().unwrap();
        Pool::open(tmp.path(), &seed).unwrap().close().unwrap();

        let age_path = tmp.path().join("skattr.sqlite.age");
        let mut bytes = std::fs::read(&age_path).unwrap();
        assert!(bytes.len() > 64, "age file unexpectedly small");
        // Keep a parseable header so decryption starts, then cut the tail so
        // the stream fails after plaintext bytes have been written.
        bytes.truncate(bytes.len() - 32);
        std::fs::write(&age_path, &bytes).unwrap();

        let err = Pool::open(tmp.path(), &seed)
            .err()
            .expect("truncated age must fail");
        assert!(matches!(err, CoreError::Storage(_)));
        assert!(
            !tmp.path().join("skattr.sqlite").exists(),
            "failed decrypt must not leave a partial plaintext DB"
        );
        assert!(
            !dir_has_atomic_temp(tmp.path()),
            "failed decrypt must not leave a temp file"
        );
    }

    #[test]
    fn corrupt_plaintext_residue_does_not_overwrite_good_age() {
        let tmp = tempfile::tempdir().unwrap();
        let seed = Seed::generate().unwrap();
        let pool = Pool::open(tmp.path(), &seed).unwrap();
        pool.with_mut(|c| {
            c.execute(
                "INSERT INTO seen_messages (sender, message_id, seen_at) VALUES (?1, ?2, ?3)",
                rusqlite::params![&[0xABu8; 32][..], &[0x03u8; 16][..], 77i64],
            )
            .map_err(|e| CoreError::Storage(StorageErrorKind::Other(e.to_string())))?;
            Ok(())
        })
        .unwrap();
        // Snapshot the live plaintext, then close so `.age` holds that row.
        pool.with_mut(|c| {
            c.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
                .map_err(|e| CoreError::Storage(StorageErrorKind::Other(e.to_string())))?;
            Ok(())
        })
        .unwrap();
        let live = std::fs::read(tmp.path().join("skattr.sqlite")).unwrap();
        pool.close().unwrap();

        let age_path = tmp.path().join("skattr.sqlite.age");
        let good_age = std::fs::read(&age_path).unwrap();

        // Interrupted decrypt: a partial copy of a real DB, plus a file that
        // is not a database at all. Either must not replace the good `.age`.
        let mut partial = live;
        partial.truncate(partial.len() / 2);
        std::fs::write(tmp.path().join("skattr.sqlite"), &partial).unwrap();

        let pool = Pool::open(tmp.path(), &seed).expect("open restores from .age");
        let n: i64 = pool
            .with(|c| {
                c.query_row("SELECT COUNT(*) FROM seen_messages", [], |r| r.get(0))
                    .map_err(|e| CoreError::Storage(StorageErrorKind::Other(e.to_string())))
            })
            .unwrap();
        assert_eq!(n, 1, "restored DB must contain the pre-crash row");
        assert_eq!(
            std::fs::read(&age_path).unwrap(),
            good_age,
            "corrupt plaintext must not be re-encrypted over the good .age"
        );
        assert!(!dir_has_plaintext_quarantine(tmp.path()));
        assert!(dir_has_sealed_quarantine(tmp.path()));
        assert!(matches!(pool.recovery, Recovery::FromOlderCopy { .. }));
        pool.close().unwrap();
    }

    #[test]
    fn page_corrupt_residue_is_not_reencrypted_over_good_age() {
        let tmp = tempfile::tempdir().unwrap();
        let seed = Seed::generate().unwrap();
        let pool = Pool::open(tmp.path(), &seed).unwrap();
        pool.with_mut(|c| {
            c.execute(
                "INSERT INTO seen_messages (sender, message_id, seen_at) VALUES (?1, ?2, ?3)",
                rusqlite::params![&[0xACu8; 32][..], &[0x04u8; 16][..], 88i64],
            )
            .map_err(|e| CoreError::Storage(StorageErrorKind::Other(e.to_string())))?;
            c.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
                .map_err(|e| CoreError::Storage(StorageErrorKind::Other(e.to_string())))?;
            Ok(())
        })
        .unwrap();
        let mut live = std::fs::read(tmp.path().join("skattr.sqlite")).unwrap();
        pool.close().unwrap();

        let age_path = tmp.path().join("skattr.sqlite.age");
        let good_age = std::fs::read(&age_path).unwrap();

        // Flip a byte past the SQLite header so the file still opens, but
        // is not intact. Re-encrypting it would destroy the good `.age`.
        let at = 4096.min(live.len().saturating_sub(1));
        live[at] ^= 0xFF;
        std::fs::write(tmp.path().join("skattr.sqlite"), &live).unwrap();

        let pool = Pool::open(tmp.path(), &seed).expect("open restores from .age");
        let n: i64 = pool
            .with(|c| {
                c.query_row("SELECT COUNT(*) FROM seen_messages", [], |r| r.get(0))
                    .map_err(|e| CoreError::Storage(StorageErrorKind::Other(e.to_string())))
            })
            .unwrap();
        assert_eq!(n, 1, "restored DB must contain the pre-crash row");
        assert_eq!(std::fs::read(&age_path).unwrap(), good_age);
        assert!(
            !dir_has_plaintext_quarantine(tmp.path()),
            "damaged plaintext must not remain after restore"
        );
        assert!(dir_has_sealed_quarantine(tmp.path()));
        assert!(matches!(pool.recovery, Recovery::FromOlderCopy { .. }));
        pool.close().unwrap();
    }

    #[test]
    fn empty_plaintext_residue_does_not_overwrite_good_age() {
        let tmp = tempfile::tempdir().unwrap();
        let seed = Seed::generate().unwrap();
        let pool = Pool::open(tmp.path(), &seed).unwrap();
        pool.with_mut(|c| {
            c.execute(
                "INSERT INTO seen_messages (sender, message_id, seen_at) VALUES (?1, ?2, ?3)",
                rusqlite::params![&[0xADu8; 32][..], &[0x05u8; 16][..], 99i64],
            )
            .map_err(|e| CoreError::Storage(StorageErrorKind::Other(e.to_string())))?;
            Ok(())
        })
        .unwrap();
        pool.close().unwrap();

        let age_path = tmp.path().join("skattr.sqlite.age");
        let good_age = std::fs::read(&age_path).unwrap();
        // The previous decrypt path created the file before writing. A crash
        // there leaves a zero-byte database, which SQLite would otherwise
        // open as a new empty DB.
        std::fs::write(tmp.path().join("skattr.sqlite"), b"").unwrap();

        let pool = Pool::open(tmp.path(), &seed).expect("open restores from .age");
        let n: i64 = pool
            .with(|c| {
                c.query_row("SELECT COUNT(*) FROM seen_messages", [], |r| r.get(0))
                    .map_err(|e| CoreError::Storage(StorageErrorKind::Other(e.to_string())))
            })
            .unwrap();
        assert_eq!(n, 1, "empty residue must not replace saved history");
        assert_eq!(std::fs::read(&age_path).unwrap(), good_age);
        assert!(!dir_has_plaintext_quarantine(tmp.path()));
        assert!(dir_has_sealed_quarantine(tmp.path()));
        assert!(matches!(pool.recovery, Recovery::FromOlderCopy { .. }));
        pool.close().unwrap();
    }

    #[test]
    fn failed_age_decrypt_keeps_quarantined_plaintext() {
        let tmp = tempfile::tempdir().unwrap();
        let seed = Seed::generate().unwrap();
        let pool = Pool::open(tmp.path(), &seed).unwrap();
        pool.with_mut(|c| {
            c.execute(
                "INSERT INTO seen_messages (sender, message_id, seen_at) VALUES (?1, ?2, ?3)",
                rusqlite::params![&[0xAFu8; 32][..], &[0x07u8; 16][..], 101i64],
            )
            .map_err(|e| CoreError::Storage(StorageErrorKind::Other(e.to_string())))?;
            c.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
                .map_err(|e| CoreError::Storage(StorageErrorKind::Other(e.to_string())))?;
            Ok(())
        })
        .unwrap();
        let mut live = std::fs::read(tmp.path().join("skattr.sqlite")).unwrap();
        pool.close().unwrap();

        let age_path = tmp.path().join("skattr.sqlite.age");
        let mut age = std::fs::read(&age_path).unwrap();
        age.truncate(age.len().saturating_sub(32));
        std::fs::write(&age_path, &age).unwrap();
        live.truncate(live.len() / 2);
        std::fs::write(tmp.path().join("skattr.sqlite"), &live).unwrap();

        assert!(Pool::open(tmp.path(), &seed).is_err());
        let kept = quarantine_files(tmp.path());
        assert!(
            !kept.is_empty(),
            "failed restore must keep the damaged database"
        );
        let before: Vec<_> = kept.iter().map(|p| std::fs::read(p).unwrap()).collect();

        assert!(Pool::open(tmp.path(), &seed).is_err());
        let after = quarantine_files(tmp.path());
        assert_eq!(kept, after, "a later open must not delete the damaged copy");
        for (path, bytes) in kept.iter().zip(before) {
            assert_eq!(std::fs::read(path).unwrap(), bytes);
        }
    }

    #[test]
    fn open_removes_abandoned_plaintext_temp() {
        let tmp = tempfile::tempdir().unwrap();
        let seed = Seed::generate().unwrap();
        let pool = Pool::open(tmp.path(), &seed).unwrap();
        pool.with_mut(|c| {
            c.execute(
                "INSERT INTO seen_messages (sender, message_id, seen_at) VALUES (?1, ?2, ?3)",
                rusqlite::params![&[0xAEu8; 32][..], &[0x06u8; 16][..], 100i64],
            )
            .map_err(|e| CoreError::Storage(StorageErrorKind::Other(e.to_string())))?;
            Ok(())
        })
        .unwrap();
        pool.close().unwrap();

        let abandoned = tmp.path().join(".skattr.sqlite.tmp-9-0123456789abcdef");
        std::fs::write(&abandoned, b"secret-plaintext").unwrap();
        let pool = Pool::open(tmp.path(), &seed).unwrap();
        assert!(
            !abandoned.exists(),
            "abandoned plaintext temp must be removed"
        );
        let n: i64 = pool
            .with(|c| {
                c.query_row("SELECT COUNT(*) FROM seen_messages", [], |r| r.get(0))
                    .map_err(|e| CoreError::Storage(StorageErrorKind::Other(e.to_string())))
            })
            .unwrap();
        assert_eq!(n, 1);
        pool.close().unwrap();
    }

    struct ClearSealFail;
    impl Drop for ClearSealFail {
        fn drop(&mut self) {
            FAIL_NEXT_SEAL.with(|flag| flag.set(false));
        }
    }

    fn seen_count(pool: &Pool) -> i64 {
        pool.with(|c| {
            c.query_row("SELECT COUNT(*) FROM seen_messages", [], |r| r.get(0))
                .map_err(|e| CoreError::Storage(StorageErrorKind::Other(e.to_string())))
        })
        .unwrap()
    }

    #[test]
    fn seal_failure_keeps_plaintext_and_reports_rollback() {
        let tmp = tempfile::tempdir().unwrap();
        let seed = Seed::generate().unwrap();
        let pool = Pool::open(tmp.path(), &seed).unwrap();
        pool.with_mut(|c| {
            c.execute(
                "INSERT INTO seen_messages (sender, message_id, seen_at) VALUES (?1, ?2, ?3)",
                rusqlite::params![&[0xB1u8; 32][..], &[0x11u8; 16][..], 111i64],
            )
            .map_err(|e| CoreError::Storage(StorageErrorKind::Other(e.to_string())))?;
            c.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
                .map_err(|e| CoreError::Storage(StorageErrorKind::Other(e.to_string())))?;
            Ok(())
        })
        .unwrap();
        let mut live = std::fs::read(tmp.path().join("skattr.sqlite")).unwrap();
        pool.close().unwrap();
        let age_path = tmp.path().join("skattr.sqlite.age");
        let good_age = std::fs::read(&age_path).unwrap();
        live.truncate(live.len() / 2);
        std::fs::write(tmp.path().join("skattr.sqlite"), &live).unwrap();

        let _clear = ClearSealFail;
        fail_next_seal();
        let pool = Pool::open(tmp.path(), &seed).expect("seal failure must not refuse boot");
        assert!(
            matches!(pool.recovery, Recovery::FromOlderCopy { .. }),
            "seal failure must still report the rollback"
        );
        let Recovery::FromOlderCopy { quarantine } = &pool.recovery else {
            return;
        };
        assert!(quarantine.exists(), "reported quarantine path must exist");
        assert!(
            !quarantine
                .file_name()
                .unwrap()
                .to_string_lossy()
                .ends_with(".age"),
            "failed seal must report the plaintext quarantine"
        );
        assert!(dir_has_plaintext_quarantine(tmp.path()));
        assert!(!dir_has_sealed_quarantine(tmp.path()));
        assert_eq!(std::fs::read(&age_path).unwrap(), good_age);
        assert_eq!(seen_count(&pool), 1);
        pool.close().unwrap();

        let pool = Pool::open(tmp.path(), &seed).unwrap();
        assert!(
            matches!(pool.recovery, Recovery::FromOlderCopy { .. }),
            "the next open must report the still-unsealed quarantine"
        );
        assert!(!dir_has_plaintext_quarantine(tmp.path()));
        assert!(dir_has_sealed_quarantine(tmp.path()));
        assert_eq!(seen_count(&pool), 1);
        pool.close().unwrap();

        let pool = Pool::open(tmp.path(), &seed).unwrap();
        assert!(matches!(pool.recovery, Recovery::None));
        assert!(dir_has_sealed_quarantine(tmp.path()));
        pool.close().unwrap();
    }

    #[test]
    fn unsealed_quarantine_beside_good_age_reports_rollback() {
        let tmp = tempfile::tempdir().unwrap();
        let seed = Seed::generate().unwrap();
        let pool = Pool::open(tmp.path(), &seed).unwrap();
        pool.with_mut(|c| {
            c.execute(
                "INSERT INTO seen_messages (sender, message_id, seen_at) VALUES (?1, ?2, ?3)",
                rusqlite::params![&[0xB2u8; 32][..], &[0x12u8; 16][..], 112i64],
            )
            .map_err(|e| CoreError::Storage(StorageErrorKind::Other(e.to_string())))?;
            Ok(())
        })
        .unwrap();
        pool.close().unwrap();

        let damaged = tmp.path().join("skattr.sqlite.corrupt-1");
        std::fs::write(&damaged, b"not a database").unwrap();
        assert!(!tmp.path().join("skattr.sqlite").exists());

        let pool = Pool::open(tmp.path(), &seed).unwrap();
        assert!(
            matches!(pool.recovery, Recovery::FromOlderCopy { .. }),
            "an unsealed .corrupt-* file must report the rollback"
        );
        let Recovery::FromOlderCopy { quarantine } = &pool.recovery else {
            return;
        };
        let sealed = tmp.path().join("skattr.sqlite.corrupt-1.age");
        assert_eq!(quarantine, &sealed);
        assert!(sealed.exists());
        assert!(!damaged.exists());
        assert_eq!(seen_count(&pool), 1);
        pool.close().unwrap();

        let pool = Pool::open(tmp.path(), &seed).unwrap();
        assert!(matches!(pool.recovery, Recovery::None));
        assert!(sealed.exists(), "sealed quarantines are not deleted");
        pool.close().unwrap();
    }

    #[test]
    fn good_residue_with_unsealed_quarantine_reports_rollback() {
        let tmp = tempfile::tempdir().unwrap();
        let seed = Seed::generate().unwrap();
        let pool = Pool::open(tmp.path(), &seed).unwrap();
        pool.with_mut(|c| {
            c.execute(
                "INSERT INTO seen_messages (sender, message_id, seen_at) VALUES (?1, ?2, ?3)",
                rusqlite::params![&[0xB3u8; 32][..], &[0x13u8; 16][..], 113i64],
            )
            .map_err(|e| CoreError::Storage(StorageErrorKind::Other(e.to_string())))?;
            c.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
                .map_err(|e| CoreError::Storage(StorageErrorKind::Other(e.to_string())))?;
            Ok(())
        })
        .unwrap();
        let live = std::fs::read(tmp.path().join("skattr.sqlite")).unwrap();
        pool.close().unwrap();

        std::fs::write(tmp.path().join("skattr.sqlite"), &live).unwrap();
        let damaged = tmp.path().join("skattr.sqlite.corrupt-2");
        std::fs::write(&damaged, b"damaged session").unwrap();

        let pool = Pool::open(tmp.path(), &seed).unwrap();
        assert!(
            matches!(pool.recovery, Recovery::FromOlderCopy { .. }),
            "residue that passes quick_check must still report an unsealed quarantine"
        );
        let Recovery::FromOlderCopy { quarantine } = &pool.recovery else {
            return;
        };
        assert_eq!(quarantine, &tmp.path().join("skattr.sqlite.corrupt-2.age"));
        assert!(quarantine.exists());
        assert!(!damaged.exists());
        assert_eq!(seen_count(&pool), 1);
        pool.close().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn open_sets_data_dir_0700() {
        use std::os::unix::fs::PermissionsExt;
        let parent = tempfile::tempdir().unwrap();
        let data_dir = parent.path().join("skattr-data");
        let seed = crate::identity::Seed::generate().unwrap();
        let _pool = Pool::open(&data_dir, &seed).unwrap();
        let mode = std::fs::metadata(&data_dir).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700, "data_dir must be private (0700)");
    }
}

#[cfg(test)]
mod schema_version_tests {
    use super::*;

    #[test]
    fn schema_version_returns_latest_after_open() {
        let tmp = tempfile::tempdir().unwrap();
        let seed = Seed::generate().unwrap();
        let pool = Pool::open(tmp.path(), &seed).unwrap();
        let v = pool.schema_version().unwrap();
        assert!(v >= 9, "expected schema_version >= 9, got {v}");
    }
}
