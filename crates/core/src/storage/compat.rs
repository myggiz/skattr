// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Myggiz B.V.

//! Age and SQLite fixtures written by the current crates.
//!
//! The passphrase and the database rows are fixed test values.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::io::{Read, Write};
use std::path::{Path, PathBuf};

const PASSPHRASE: &str = "skattr-compat-test-passphrase";
const PLAINTEXT: &[u8] = b"skattr compatibility fixture. passphrase is a test value.\n";
const AGE_WORK_FACTOR: u8 = 12;
const AGE_MAX_WORK_FACTOR: u8 = 22;

fn compat_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/compat")
}

fn encrypt_age(plaintext: &[u8]) -> Vec<u8> {
    let mut recipient =
        age::scrypt::Recipient::new(age::secrecy::SecretString::from(PASSPHRASE.to_string()));
    recipient.set_work_factor(AGE_WORK_FACTOR);
    let encryptor =
        age::Encryptor::with_recipients(std::iter::once(&recipient as &dyn age::Recipient))
            .unwrap();
    let mut out = Vec::new();
    let mut writer = encryptor.wrap_output(&mut out).unwrap();
    writer.write_all(plaintext).unwrap();
    writer.finish().unwrap();
    out
}

fn decrypt_age(ciphertext: &[u8]) -> Vec<u8> {
    let decryptor = age::Decryptor::new_buffered(ciphertext).unwrap();
    assert!(decryptor.is_scrypt());
    let mut identity =
        age::scrypt::Identity::new(age::secrecy::SecretString::from(PASSPHRASE.to_string()));
    identity.set_max_work_factor(AGE_MAX_WORK_FACTOR);
    let mut reader = decryptor
        .decrypt(std::iter::once(&identity as &dyn age::Identity))
        .unwrap();
    let mut plain = Vec::new();
    reader.read_to_end(&mut plain).unwrap();
    plain
}

fn write_sqlite(dir: &Path) {
    std::fs::create_dir_all(dir).unwrap();
    let db_path = dir.join("compat.sqlite");
    let conn = rusqlite::Connection::open(&db_path).unwrap();
    conn.pragma_update(None, "journal_mode", "WAL").unwrap();
    conn.pragma_update(None, "wal_autocheckpoint", 0).unwrap();
    conn.execute_batch(
        "CREATE TABLE compat_marker (
            k TEXT PRIMARY KEY NOT NULL,
            v TEXT NOT NULL
        );
        INSERT INTO compat_marker (k, v) VALUES ('fixture', 'skattr-compat-v1');",
    )
    .unwrap();

    // The last connection to close checkpoints the WAL and deletes it.
    // Copy both files while this connection still holds them.
    let wal = dir.join("compat.sqlite-wal");
    let wal_len = std::fs::metadata(&wal)
        .unwrap_or_else(|e| panic!("wal file while the connection is open: {e}"))
        .len();
    assert!(wal_len > 32, "wal should hold the rows, len={wal_len}");
    let db_bytes = std::fs::read(dir.join("compat.sqlite")).unwrap();
    let wal_bytes = std::fs::read(&wal).unwrap();
    drop(conn);
    std::fs::write(dir.join("compat.sqlite"), db_bytes).unwrap();
    std::fs::write(wal, wal_bytes).unwrap();
}

fn read_sqlite(dir: &Path) {
    let db_path = dir.join("compat.sqlite");
    let conn = rusqlite::Connection::open(&db_path).unwrap();
    let mode: String = conn
        .query_row("PRAGMA journal_mode", [], |row| row.get(0))
        .unwrap();
    assert_eq!(mode.to_ascii_lowercase(), "wal");
    let value: String = conn
        .query_row(
            "SELECT v FROM compat_marker WHERE k = 'fixture'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(value, "skattr-compat-v1");
}

#[test]
fn age_fixture_decrypts_and_sqlite_fixture_opens() {
    let root = compat_root();
    let age_bytes = std::fs::read(root.join("age/sample.age")).unwrap();
    assert_eq!(decrypt_age(&age_bytes), PLAINTEXT);

    let tmp = tempfile::tempdir().unwrap();
    for name in ["compat.sqlite", "compat.sqlite-wal"] {
        std::fs::copy(root.join("sqlite").join(name), tmp.path().join(name)).unwrap();
    }
    read_sqlite(tmp.path());
}

#[test]
#[ignore = "rewrites tests/fixtures/compat/age and sqlite"]
fn write_age_and_sqlite_fixtures() {
    let root = compat_root();
    let age_dir = root.join("age");
    std::fs::create_dir_all(&age_dir).unwrap();
    let ciphertext = encrypt_age(PLAINTEXT);
    assert_eq!(decrypt_age(&ciphertext), PLAINTEXT);
    std::fs::write(age_dir.join("sample.age"), ciphertext).unwrap();

    let sqlite_dir = root.join("sqlite");
    if sqlite_dir.exists() {
        std::fs::remove_dir_all(&sqlite_dir).unwrap();
    }
    write_sqlite(&sqlite_dir);
    // Open a copy. Closing the fixture itself would checkpoint and delete its WAL.
    let tmp = tempfile::tempdir().unwrap();
    for name in ["compat.sqlite", "compat.sqlite-wal"] {
        std::fs::copy(sqlite_dir.join(name), tmp.path().join(name)).unwrap();
    }
    read_sqlite(tmp.path());
}
