// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Myggiz B.V.

//! Durable, same-directory file replacement.
//!
//! Callers write a unique temp file next to the destination, `sync_all` it,
//! then replace the destination. A crash leaves either the previous file or
//! a complete new one. The temp file is removed if the write fails.

#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
#[cfg(windows)]
use std::time::Duration;

use rand::RngCore;

/// Write `bytes` to `path` durably, replacing any existing file.
///
/// Same replace-then-sync rule as [`atomic_write_with`]: an error after the
/// rename means `path` already holds the new bytes.
pub(crate) fn atomic_write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    atomic_write_with(path, |w| w.write_all(bytes))
}

/// Stream bytes into `path` durably. `fill` must leave a complete payload;
/// this function flushes, `sync_all`s, and replaces `path`.
///
/// On failure before the replace, the temp file is removed and `path` is
/// unchanged. If the replace succeeds and the parent-directory sync then
/// fails, this still returns `Err`, but `path` already holds the new file.
pub(crate) fn atomic_write_with<F>(path: &Path, fill: F) -> io::Result<()>
where
    F: FnOnce(&mut BufWriter<&mut File>) -> io::Result<()>,
{
    let parent = parent_dir(path);
    fs::create_dir_all(parent)?;
    let file_name = path.file_name().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "atomic write target has no file name",
        )
    })?;
    let (tmp, mut file) = create_temp(parent, file_name)?;
    let result = (|| -> io::Result<()> {
        {
            let mut writer = BufWriter::new(&mut file);
            fill(&mut writer)?;
            writer.flush()?;
        }
        file.sync_all()?;
        // Windows cannot replace a file while this process holds it open.
        drop(file);
        replace_file(&tmp, path)?;
        sync_dir(parent)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

fn parent_dir(path: &Path) -> &Path {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    }
}

/// A path `cleanup_abandoned_temps` will recognise. Does not create the file.
pub(crate) fn fresh_temp_path(dir: &Path, file_name: &std::ffi::OsStr) -> PathBuf {
    let mut nonce = [0u8; 8];
    rand::rngs::OsRng.fill_bytes(&mut nonce);
    dir.join(format!(
        ".{}.tmp-{}-{}",
        file_name.to_string_lossy(),
        std::process::id(),
        hex::encode(nonce)
    ))
}

fn create_temp(dir: &Path, file_name: &std::ffi::OsStr) -> io::Result<(PathBuf, File)> {
    for _ in 0..8 {
        let tmp = fresh_temp_path(dir, file_name);
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        match opts.open(&tmp) {
            Ok(file) => {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    if let Err(e) = file.set_permissions(fs::Permissions::from_mode(0o600)) {
                        drop(file);
                        let _ = fs::remove_file(&tmp);
                        return Err(e);
                    }
                }
                return Ok((tmp, file));
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not allocate a unique temp file",
    ))
}

#[cfg(unix)]
fn replace_file(tmp: &Path, dst: &Path) -> io::Result<()> {
    fs::rename(tmp, dst)
}

#[cfg(windows)]
fn replace_file(tmp: &Path, dst: &Path) -> io::Result<()> {
    // Durability comes from MOVEFILE_WRITE_THROUGH. Retry sharing violations:
    // Defender, Search, and backup agents briefly hold files without delete share.
    const RETRY_MS: [u64; 5] = [20, 40, 80, 160, 320];
    let mut attempt = 0;
    loop {
        match move_file_replace(tmp, dst) {
            Ok(()) => return Ok(()),
            Err(e) if is_transient_sharing(&e) && attempt < RETRY_MS.len() => {
                std::thread::sleep(Duration::from_millis(RETRY_MS[attempt]));
                attempt += 1;
            }
            Err(e) => return Err(e),
        }
    }
}

#[cfg(windows)]
#[allow(unsafe_code)] // FFI `MoveFileExW`; justified by the SAFETY comment below.
fn move_file_replace(tmp: &Path, dst: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{
        MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
    };

    fn wide(path: &Path) -> Vec<u16> {
        path.as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }
    let tmp_w = wide(tmp);
    let dst_w = wide(dst);
    // SAFETY: both pointers are NUL-terminated wide paths and live for the call.
    let rc = unsafe {
        MoveFileExW(
            tmp_w.as_ptr(),
            dst_w.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if rc != 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// `ERROR_ACCESS_DENIED`, `ERROR_SHARING_VIOLATION`, or `ERROR_LOCK_VIOLATION`.
#[cfg(windows)]
pub(crate) fn is_transient_sharing(err: &io::Error) -> bool {
    use windows_sys::Win32::Foundation::{
        ERROR_ACCESS_DENIED, ERROR_LOCK_VIOLATION, ERROR_SHARING_VIOLATION,
    };
    matches!(
        err.raw_os_error(),
        Some(code)
            if code == ERROR_ACCESS_DENIED as i32
                || code == ERROR_SHARING_VIOLATION as i32
                || code == ERROR_LOCK_VIOLATION as i32
    )
}

/// Remove abandoned `.{name}.tmp-{pid}-{hex}` files in `dir`.
///
/// A killed process cannot run the error-path cleanup. Call this at startup,
/// after the single-daemon lock is held, before any new atomic write in `dir`.
pub(crate) fn cleanup_abandoned_temps(dir: &Path) {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(_) => return,
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if !is_atomic_temp_name(name) {
            continue;
        }
        if let Err(e) = fs::remove_file(entry.path()) {
            if e.kind() != io::ErrorKind::NotFound {
                tracing::warn!(error_kind = ?e.kind(), "failed to remove abandoned temp file");
            }
        }
    }
}

fn is_atomic_temp_name(name: &str) -> bool {
    let Some(rest) = name.strip_prefix('.') else {
        return false;
    };
    let Some((stem, suffix)) = rest.rsplit_once(".tmp-") else {
        return false;
    };
    if stem.is_empty() {
        return false;
    }
    let Some((pid, hex)) = suffix.split_once('-') else {
        return false;
    };
    !pid.is_empty()
        && pid.chars().all(|c| c.is_ascii_digit())
        && hex.len() == 16
        && hex.chars().all(|c| c.is_ascii_hexdigit())
}

fn sync_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        match File::open(dir).and_then(|file| file.sync_all()) {
            Ok(()) => Ok(()),
            Err(e) if dir_sync_unsupported(&e) => Ok(()),
            Err(e) => Err(e),
        }
    }
    #[cfg(not(unix))]
    {
        // Directory handles cannot be fsynced via `File::open`. `replace_file`
        // already requests write-through on Windows.
        let _ = dir;
        Ok(())
    }
}

#[cfg(unix)]
fn dir_sync_unsupported(err: &io::Error) -> bool {
    matches!(
        err.raw_os_error(),
        Some(code) if code == libc::EINVAL || code == libc::ENOTSUP || code == libc::EOPNOTSUPP
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_names(dir: &Path) -> Vec<String> {
        fs::read_dir(dir)
            .unwrap()
            .map(|ent| ent.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains(".tmp-"))
            .collect()
    }

    #[test]
    fn writes_exact_bytes_and_replaces_existing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("file.bin");
        atomic_write(&path, b"one").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"one");
        atomic_write(&path, b"two").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"two");
        assert!(temp_names(dir.path()).is_empty());
        assert!(temp_names(&dir.path().join("nested")).is_empty());
    }

    #[test]
    fn fill_error_removes_temp_and_keeps_original() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file.bin");
        atomic_write(&path, b"original").unwrap();
        let err = atomic_write_with(&path, |_| Err(io::Error::other("boom"))).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Other);
        assert_eq!(fs::read(&path).unwrap(), b"original");
        assert!(temp_names(dir.path()).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn final_file_is_mode_0600() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secret.bin");
        atomic_write(&path, b"secret").unwrap();
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn concurrent_writers_leave_a_complete_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("target.bin");
        let mut handles = Vec::new();
        for id in 0..4u8 {
            let path = path.clone();
            handles.push(std::thread::spawn(move || {
                for n in 0..5u8 {
                    let body = vec![id, n];
                    let mut bytes = (body.len() as u32).to_le_bytes().to_vec();
                    bytes.extend_from_slice(&body);
                    atomic_write(&path, &bytes).unwrap();
                }
            }));
        }
        for handle in handles {
            handle.join().unwrap();
        }
        let got = fs::read(&path).unwrap();
        assert!(got.len() >= 4, "file is shorter than its length prefix");
        let len = u32::from_le_bytes(got[..4].try_into().unwrap()) as usize;
        assert_eq!(got.len(), 4 + len, "concurrent replace left a torn file");
        assert!(temp_names(dir.path()).is_empty());
    }

    #[test]
    fn cleanup_removes_only_abandoned_atomic_temps() {
        let dir = tempfile::tempdir().unwrap();
        let abandoned = dir.path().join(".skattr.sqlite.tmp-1-0123456789abcdef");
        fs::write(&abandoned, b"plaintext").unwrap();
        fs::write(dir.path().join("skattr.sqlite"), b"keep").unwrap();
        fs::write(dir.path().join(".notes"), b"keep").unwrap();
        cleanup_abandoned_temps(dir.path());
        assert!(!abandoned.exists());
        assert_eq!(fs::read(dir.path().join("skattr.sqlite")).unwrap(), b"keep");
        assert_eq!(fs::read(dir.path().join(".notes")).unwrap(), b"keep");
    }
}
