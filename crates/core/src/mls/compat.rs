// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Myggiz B.V.

//! Compatibility fixtures for MLS state written by the current OpenMLS.
//!
//! Identity seeds and the two external PSK bytes are fixed test patterns.
//! OpenMLS also generates leaf and init keys when a fixture is written, so
//! the committed blobs are one capture of this tree's output.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::{Path, PathBuf};

use super::group::{Group, GroupId};
use super::key_package::{key_package_ref, KeyPackage};
use super::provider::MlsProvider;
use crate::envelope::{Envelope, Kind, MessageId};
use crate::identity::IdentityKey;
use crate::storage::{KeyPackageRepo, MlsGroupRepo, Pool};

const ALICE_TAG: u8 = 0xA1;
const BOB_TAG: u8 = 0xB2;
const CAROL_TAG: u8 = 0xC3;
const DAVE_TAG: u8 = 0xD4;

const INVITE_PSK: [u8; 32] = [0x11; 32];
const H_TRANSPORT: [u8; 32] = [0x22; 32];

const ALICE_BODY: &str = "compat-alice-to-bob";
const BOB_BODY: &str = "compat-bob-to-alice";
const FRESH_BODY: &str = "compat-after-load";

struct MlsFixtures {
    group_id: Vec<u8>,
    kp_ref: Vec<u8>,
    alice_state: Vec<u8>,
    bob_state: Vec<u8>,
    ct_alice_to_bob: Vec<u8>,
    ct_bob_to_alice: Vec<u8>,
    commit_after: Vec<u8>,
    welcome: Vec<u8>,
    genesis_commit: Vec<u8>,
    commit_2: Vec<u8>,
    commit_3: Vec<u8>,
    commit_4: Vec<u8>,
    bob_pre_provider: Vec<u8>,
    spare_key_package: Vec<u8>,
    spare_provider: Vec<u8>,
}

fn compat_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/compat/mls")
}

fn identity(tag: u8) -> IdentityKey {
    let mut raw = zeroize::Zeroizing::new([0u8; 32]);
    raw[0] = tag;
    let marker = b"skattr-compat-test-seed!";
    raw[1..1 + marker.len()].copy_from_slice(marker);
    raw[31] = tag;
    IdentityKey::from_bytes(raw)
}

fn text_envelope(id_byte: u8, body: &str) -> Envelope {
    Envelope {
        v: 1,
        id: MessageId([id_byte; 16]),
        ts: 1_700_000_000_000,
        reply_to: None,
        kind: Kind::Text {
            body: body.to_string(),
        },
    }
}

fn text_body(env: &Envelope) -> &str {
    match &env.kind {
        Kind::Text { body } => body,
        other => panic!("expected a text envelope, got {other:?}"),
    }
}

fn group_blob(group: &Group) -> Vec<u8> {
    let pool = Pool::in_memory();
    let repo = MlsGroupRepo::new(&pool);
    group.save(&repo).unwrap();
    repo.get(&group.id().0).unwrap().expect("saved group")
}

fn load_group(group_id: &[u8], blob: &[u8]) -> Group {
    let pool = Pool::in_memory();
    let repo = MlsGroupRepo::new(&pool);
    repo.put(group_id, blob, 0).unwrap();
    Group::load(&GroupId(group_id.to_vec()), &repo)
        .expect("mls state blob must load")
        .expect("mls state blob must contain the group")
}

fn arr32(bytes: &[u8]) -> [u8; 32] {
    bytes.try_into().expect("32-byte value")
}

fn build_fixtures() -> MlsFixtures {
    let pool = Pool::in_memory();
    let kp_repo = KeyPackageRepo::new(&pool);

    let alice_id = identity(ALICE_TAG);
    let bob_id = identity(BOB_TAG);
    let carol_id = identity(CAROL_TAG);

    let bob_provider = MlsProvider::new();
    let bob_kp = KeyPackage::generate(&bob_id, &bob_provider, &kp_repo).unwrap();
    let kp_ref = key_package_ref(&bob_kp).unwrap();
    let bob_pre_provider = bob_provider.snapshot().unwrap();

    let carol_provider = MlsProvider::new();
    let carol_kp = KeyPackage::generate(&carol_id, &carol_provider, &kp_repo).unwrap();
    let spare_provider = carol_provider.snapshot().unwrap();
    let spare_key_package = carol_kp.to_bytes().unwrap();

    let mut alice = Group::create_solo(
        &alice_id,
        Some((&kp_ref, &INVITE_PSK)),
        Some((&kp_ref, &H_TRANSPORT)),
        MlsProvider::new(),
    )
    .unwrap();
    let (welcome, genesis_commit) = alice
        .add_member(
            &bob_kp,
            Some((&kp_ref, &INVITE_PSK)),
            Some((&kp_ref, &H_TRANSPORT)),
        )
        .unwrap();
    alice.set_active();

    let mut bob = Group::join_from_welcome(
        &bob_id,
        &welcome,
        Some((&kp_ref, &INVITE_PSK)),
        Some((&kp_ref, &H_TRANSPORT)),
        bob_provider,
    )
    .unwrap();
    assert_eq!(alice.id(), bob.id());
    assert_eq!(alice.id().0.len(), 32);

    let commit_2 = alice.advance_epoch().unwrap();
    bob.process_incoming_commit(&commit_2).unwrap();
    let commit_3 = alice.advance_epoch().unwrap();
    bob.process_incoming_commit(&commit_3).unwrap();
    let commit_4 = alice.advance_epoch().unwrap();
    bob.process_incoming_commit(&commit_4).unwrap();
    assert_eq!(alice.epoch(), 4);
    assert_eq!(bob.epoch(), 4);

    let ct_alice_to_bob = alice.encrypt(&text_envelope(0xA1, ALICE_BODY)).unwrap();
    let ct_bob_to_alice = bob.encrypt(&text_envelope(0xB2, BOB_BODY)).unwrap();

    let alice_state = group_blob(&alice);
    let bob_state = group_blob(&bob);
    let group_id = alice.id().0.clone();

    let commit_after = bob.advance_epoch().unwrap();
    assert_eq!(bob.epoch(), 5);

    MlsFixtures {
        group_id,
        kp_ref: kp_ref.to_vec(),
        alice_state,
        bob_state,
        ct_alice_to_bob,
        ct_bob_to_alice,
        commit_after,
        welcome,
        genesis_commit,
        commit_2,
        commit_3,
        commit_4,
        bob_pre_provider,
        spare_key_package,
        spare_provider,
    }
}

fn check_loaded_state(fix: &MlsFixtures) {
    let mut alice = load_group(&fix.group_id, &fix.alice_state);
    let mut bob = load_group(&fix.group_id, &fix.bob_state);
    assert_eq!(alice.epoch(), 4);
    assert_eq!(bob.epoch(), 4);
    assert_eq!(alice.id().0, fix.group_id);
    assert_eq!(bob.id().0, fix.group_id);

    let from_alice = bob
        .decrypt(&fix.ct_alice_to_bob)
        .expect("stored alice ciphertext must decrypt")
        .expect("application message");
    assert_eq!(text_body(&from_alice), ALICE_BODY);

    let from_bob = alice
        .decrypt(&fix.ct_bob_to_alice)
        .expect("stored bob ciphertext must decrypt")
        .expect("application message");
    assert_eq!(text_body(&from_bob), BOB_BODY);

    let fresh = alice.encrypt(&text_envelope(0xA3, FRESH_BODY)).unwrap();
    let got = bob
        .decrypt(&fresh)
        .expect("message encrypted after load must decrypt")
        .expect("application message");
    assert_eq!(text_body(&got), FRESH_BODY);

    alice
        .process_incoming_commit(&fix.commit_after)
        .expect("stored commit must process");
    assert_eq!(alice.epoch(), 5);
    assert_eq!(bob.epoch(), 4);
}

fn check_welcome_and_spare_key_package(fix: &MlsFixtures) {
    use openmls::prelude::MlsMessageIn;
    use tls_codec::Deserialize as _;

    MlsMessageIn::tls_deserialize_exact(fix.genesis_commit.as_slice())
        .expect("stored genesis commit must deserialize");

    let kp_ref = arr32(&fix.kp_ref);
    let provider = MlsProvider::load(&fix.bob_pre_provider).expect("bob provider must load");
    let mut bob = Group::join_from_welcome(
        &identity(BOB_TAG),
        &fix.welcome,
        Some((&kp_ref, &INVITE_PSK)),
        Some((&kp_ref, &H_TRANSPORT)),
        provider,
    )
    .expect("stored Welcome must join");
    assert_eq!(bob.id().0, fix.group_id);
    assert_eq!(bob.epoch(), 1);

    bob.process_incoming_commit(&fix.commit_2)
        .expect("commit 2");
    bob.process_incoming_commit(&fix.commit_3)
        .expect("commit 3");
    bob.process_incoming_commit(&fix.commit_4)
        .expect("commit 4");
    assert_eq!(bob.epoch(), 4);

    let got = bob
        .decrypt(&fix.ct_alice_to_bob)
        .expect("message after replaying commits must decrypt")
        .expect("application message");
    assert_eq!(text_body(&got), ALICE_BODY);

    let spare = KeyPackage::from_bytes(&fix.spare_key_package).expect("stored key package");
    let dave_id = identity(DAVE_TAG);
    let mut dave = Group::create_solo(&dave_id, None, None, MlsProvider::new()).unwrap();
    let (welcome, _commit) = dave
        .add_member(&spare, None, None)
        .expect("add stored key package");
    dave.set_active();

    let carol_provider = MlsProvider::load(&fix.spare_provider).expect("spare provider must load");
    let mut carol =
        Group::join_from_welcome(&identity(CAROL_TAG), &welcome, None, None, carol_provider)
            .expect("owner of the stored key package must join");
    let ct = dave.encrypt(&text_envelope(0xD4, "compat-spare")).unwrap();
    let joined = carol.decrypt(&ct).unwrap().expect("application message");
    assert_eq!(text_body(&joined), "compat-spare");
}

fn write_bytes(path: &Path, bytes: &[u8]) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, bytes).unwrap();
}

fn read_bytes(path: &Path) -> Vec<u8> {
    std::fs::read(path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
}

fn write_fixtures(fix: &MlsFixtures) {
    let root = compat_root();
    write_bytes(&root.join("group_id.bin"), &fix.group_id);
    write_bytes(&root.join("kp_ref.bin"), &fix.kp_ref);
    write_bytes(&root.join("alice_state.cbor"), &fix.alice_state);
    write_bytes(&root.join("bob_state.cbor"), &fix.bob_state);
    write_bytes(&root.join("ct_alice_to_bob.bin"), &fix.ct_alice_to_bob);
    write_bytes(&root.join("ct_bob_to_alice.bin"), &fix.ct_bob_to_alice);
    write_bytes(&root.join("commit_after.bin"), &fix.commit_after);
    write_bytes(&root.join("welcome.bin"), &fix.welcome);
    write_bytes(&root.join("genesis_commit.bin"), &fix.genesis_commit);
    write_bytes(&root.join("commit_2.bin"), &fix.commit_2);
    write_bytes(&root.join("commit_3.bin"), &fix.commit_3);
    write_bytes(&root.join("commit_4.bin"), &fix.commit_4);
    write_bytes(&root.join("bob_pre_provider.cbor"), &fix.bob_pre_provider);
    write_bytes(&root.join("spare_key_package.bin"), &fix.spare_key_package);
    write_bytes(&root.join("spare_provider.cbor"), &fix.spare_provider);
}

fn read_fixtures() -> MlsFixtures {
    let root = compat_root();
    MlsFixtures {
        group_id: read_bytes(&root.join("group_id.bin")),
        kp_ref: read_bytes(&root.join("kp_ref.bin")),
        alice_state: read_bytes(&root.join("alice_state.cbor")),
        bob_state: read_bytes(&root.join("bob_state.cbor")),
        ct_alice_to_bob: read_bytes(&root.join("ct_alice_to_bob.bin")),
        ct_bob_to_alice: read_bytes(&root.join("ct_bob_to_alice.bin")),
        commit_after: read_bytes(&root.join("commit_after.bin")),
        welcome: read_bytes(&root.join("welcome.bin")),
        genesis_commit: read_bytes(&root.join("genesis_commit.bin")),
        commit_2: read_bytes(&root.join("commit_2.bin")),
        commit_3: read_bytes(&root.join("commit_3.bin")),
        commit_4: read_bytes(&root.join("commit_4.bin")),
        bob_pre_provider: read_bytes(&root.join("bob_pre_provider.cbor")),
        spare_key_package: read_bytes(&root.join("spare_key_package.bin")),
        spare_provider: read_bytes(&root.join("spare_provider.cbor")),
    }
}

#[test]
fn mls_state_written_by_current_openmls_round_trips() {
    let fix = read_fixtures();
    check_loaded_state(&fix);
    check_welcome_and_spare_key_package(&fix);
}

#[test]
#[ignore = "rewrites tests/fixtures/compat/mls from the current OpenMLS"]
fn write_mls_compat_fixtures() {
    let fix = build_fixtures();
    check_loaded_state(&fix);
    check_welcome_and_spare_key_package(&fix);
    write_fixtures(&fix);
}
