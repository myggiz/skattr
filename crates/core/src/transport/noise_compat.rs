// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Myggiz B.V.

//! Recorded Noise_XK transcript for the current `snow`.
//!
//! Static keys come from fixed test identity seeds. Ephemeral keys are
//! pinned with snow's test-only builder hook so the handshake bytes stay
//! the same from run to run. Cipher, hash, and DH are snow's defaults.
//! Production handshakes do not pin the ephemeral.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::identity::IdentityKey;

const INIT_TAG: u8 = 0x11;
const RESP_TAG: u8 = 0x12;
const INIT_EPHEMERAL: [u8; 32] = [0x31; 32];
const RESP_EPHEMERAL: [u8; 32] = [0x32; 32];
const MESSAGES_EACH_WAY: usize = 20;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Transcript {
    msg1: Vec<u8>,
    msg2: Vec<u8>,
    msg3: Vec<u8>,
    init_to_resp: Vec<Vec<u8>>,
    resp_to_init: Vec<Vec<u8>>,
}

fn fixture_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/compat/noise/transcript.cbor")
}

fn identity(tag: u8) -> IdentityKey {
    let mut raw = zeroize::Zeroizing::new([0u8; 32]);
    raw[0] = tag;
    let marker = b"skattr-compat-test-seed!";
    raw[1..1 + marker.len()].copy_from_slice(marker);
    raw[31] = tag;
    IdentityKey::from_bytes(raw)
}

fn build_state(
    identity: &IdentityKey,
    remote: Option<&[u8; 32]>,
    ephemeral: &'static [u8; 32],
    initiator: bool,
) -> snow::HandshakeState {
    let pattern = super::pattern_for(None);
    let params: snow::params::NoiseParams = pattern.parse().unwrap();
    let secret = identity.noise_static_secret();
    let mut builder = snow::Builder::new(params)
        .local_private_key(secret.as_ref())
        .unwrap()
        .fixed_ephemeral_key_for_testing_only(ephemeral);
    if let Some(pk) = remote {
        builder = builder.remote_public_key(pk).unwrap();
    }
    if initiator {
        builder.build_initiator().unwrap()
    } else {
        builder.build_responder().unwrap()
    }
}

fn run_session() -> Transcript {
    let init_id = identity(INIT_TAG);
    let resp_id = identity(RESP_TAG);
    let resp_pub = resp_id.noise_static_public();
    let mut init = build_state(&init_id, Some(&resp_pub), &INIT_EPHEMERAL, true);
    let mut resp = build_state(&resp_id, None, &RESP_EPHEMERAL, false);

    let mut buf = vec![0u8; 2048];
    let mut payload = vec![0u8; 2048];

    let n = init.write_message(&[], &mut buf).unwrap();
    let msg1 = buf[..n].to_vec();
    resp.read_message(&msg1, &mut payload).unwrap();

    let n = resp.write_message(&[], &mut buf).unwrap();
    let msg2 = buf[..n].to_vec();
    init.read_message(&msg2, &mut payload).unwrap();

    let n = init.write_message(&[], &mut buf).unwrap();
    let msg3 = buf[..n].to_vec();
    resp.read_message(&msg3, &mut payload).unwrap();

    let mut init_ts = init.into_transport_mode().unwrap();
    let mut resp_ts = resp.into_transport_mode().unwrap();

    let mut init_to_resp = Vec::with_capacity(MESSAGES_EACH_WAY);
    for i in 0..MESSAGES_EACH_WAY {
        let pt = format!("init-{i:02}");
        let n = init_ts.write_message(pt.as_bytes(), &mut buf).unwrap();
        let ct = buf[..n].to_vec();
        let m = resp_ts.read_message(&ct, &mut payload).unwrap();
        assert_eq!(&payload[..m], pt.as_bytes());
        init_to_resp.push(ct);
    }

    let mut resp_to_init = Vec::with_capacity(MESSAGES_EACH_WAY);
    for i in 0..MESSAGES_EACH_WAY {
        let pt = format!("resp-{i:02}");
        let n = resp_ts.write_message(pt.as_bytes(), &mut buf).unwrap();
        let ct = buf[..n].to_vec();
        let m = init_ts.read_message(&ct, &mut payload).unwrap();
        assert_eq!(&payload[..m], pt.as_bytes());
        resp_to_init.push(ct);
    }

    Transcript {
        msg1,
        msg2,
        msg3,
        init_to_resp,
        resp_to_init,
    }
}

fn replay(fix: &Transcript) {
    let init_id = identity(INIT_TAG);
    let resp_id = identity(RESP_TAG);
    let resp_pub = resp_id.noise_static_public();
    let mut init = build_state(&init_id, Some(&resp_pub), &INIT_EPHEMERAL, true);
    let mut resp = build_state(&resp_id, None, &RESP_EPHEMERAL, false);

    let mut buf = vec![0u8; 2048];
    let mut payload = vec![0u8; 2048];

    let n = init.write_message(&[], &mut buf).unwrap();
    assert_eq!(&buf[..n], fix.msg1.as_slice());
    resp.read_message(&fix.msg1, &mut payload).unwrap();

    let n = resp.write_message(&[], &mut buf).unwrap();
    assert_eq!(&buf[..n], fix.msg2.as_slice());
    init.read_message(&fix.msg2, &mut payload).unwrap();

    let n = init.write_message(&[], &mut buf).unwrap();
    assert_eq!(&buf[..n], fix.msg3.as_slice());
    resp.read_message(&fix.msg3, &mut payload).unwrap();

    let mut init_ts = init.into_transport_mode().unwrap();
    let mut resp_ts = resp.into_transport_mode().unwrap();

    assert_eq!(fix.init_to_resp.len(), MESSAGES_EACH_WAY);
    assert_eq!(fix.resp_to_init.len(), MESSAGES_EACH_WAY);
    for (i, ct) in fix.init_to_resp.iter().enumerate() {
        let n = resp_ts.read_message(ct, &mut payload).unwrap();
        let expect = format!("init-{i:02}");
        assert_eq!(&payload[..n], expect.as_bytes());
    }
    for (i, ct) in fix.resp_to_init.iter().enumerate() {
        let n = init_ts.read_message(ct, &mut payload).unwrap();
        let expect = format!("resp-{i:02}");
        assert_eq!(&payload[..n], expect.as_bytes());
    }
}

fn load_transcript() -> Transcript {
    let bytes = std::fs::read(fixture_path()).unwrap();
    ciborium::de::from_reader(bytes.as_slice()).unwrap()
}

#[test]
fn noise_session_with_fixed_ephemerals_is_deterministic() {
    assert_eq!(run_session(), run_session());
}

#[test]
fn recorded_noise_transcript_replays() {
    let recorded = load_transcript();
    assert_eq!(super::NOISE_PATTERN, "Noise_XK_25519_ChaChaPoly_BLAKE2s");
    assert_eq!(run_session(), recorded);
    replay(&recorded);
}

#[test]
#[ignore = "rewrites tests/fixtures/compat/noise/transcript.cbor"]
fn write_noise_compat_fixture() {
    let transcript = run_session();
    let path = fixture_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    let mut bytes = Vec::new();
    ciborium::ser::into_writer(&transcript, &mut bytes).unwrap();
    std::fs::write(path, bytes).unwrap();
}
