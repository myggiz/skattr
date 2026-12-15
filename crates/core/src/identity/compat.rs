// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Myggiz B.V.

//! Ed25519 known answers: RFC 8032, plus the identity HKDF path.
//!
//! The derive-path seed is the fixed test pattern `[0x42; 32]`.
//! The RFC vectors are the published test secrets from RFC 8032 section 7.1.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::PathBuf;

use ed25519_dalek::{Signer, SigningKey};

use super::{IdentityKey, PublicKey, Seed, Signature};

const DERIVE_MSG: &[u8] = b"skattr-compat-ed25519-v1";

fn kat_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/compat/identity/derive_kat.txt")
}

fn hex_32(s: &str) -> [u8; 32] {
    let mut out = [0u8; 32];
    hex::decode_to_slice(s, &mut out).unwrap();
    out
}

fn hex_64(s: &str) -> [u8; 64] {
    let mut out = [0u8; 64];
    hex::decode_to_slice(s, &mut out).unwrap();
    out
}

fn rfc_case(secret_hex: &str, public_hex: &str, message: &[u8], sig_hex: &str) {
    let secret = hex_32(secret_hex);
    let public = hex_32(public_hex);
    let signature = hex_64(sig_hex);

    let key = IdentityKey::from_bytes(zeroize::Zeroizing::new(secret));
    assert_eq!(key.public().0, public);
    assert_eq!(key.sign(message).0, signature);
    IdentityKey::verify(&PublicKey(public), message, &Signature(signature)).unwrap();

    let signing = SigningKey::from_bytes(&secret);
    assert_eq!(signing.verifying_key().to_bytes(), public);
    assert_eq!(signing.sign(message).to_bytes(), signature);
    signing
        .verifying_key()
        .verify_strict(message, &ed25519_dalek::Signature::from_bytes(&signature))
        .unwrap();
}

fn derive_public_and_signature() -> (String, String) {
    let seed = Seed::from_bytes([0x42; 32]);
    let key = IdentityKey::from_seed(&seed).unwrap();
    let signature = key.sign(DERIVE_MSG);
    IdentityKey::verify(&key.public(), DERIVE_MSG, &signature).unwrap();
    (hex::encode(key.public().0), hex::encode(signature.0))
}

fn parse_kat(text: &str) -> (String, String) {
    let mut public = None;
    let mut signature = None;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("public=") {
            public = Some(rest.trim().to_string());
        } else if let Some(rest) = line.strip_prefix("signature=") {
            signature = Some(rest.trim().to_string());
        }
    }
    (public.expect("public="), signature.expect("signature="))
}

#[test]
fn rfc8032_ed25519_vectors_sign_and_verify() {
    // RFC 8032 section 7.1, TEST 1 (empty message) and TEST 2.
    rfc_case(
        "9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60",
        "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a",
        &[],
        "e5564300c360ac729086e2cc806e828a84877f1eb8e5d974d873e065224901555fb8821590a33bacc61e39701cf9b46bd25bf5f0595bbe24655141438e7a100b",
    );
    rfc_case(
        "4ccd089b28ff96da9db6c346ec114e0f5b8a319f35aba624da8cf6ed4fb8a6fb",
        "3d4017c3e843895a92b70aa74d1b7ebc9c982ccf2ec4968cc0cd55f12af4660c",
        &[0x72],
        "92a009a9f0d4cab8720e820b5f642540a2b27b5416503f8fb3762223ebdb69da085ac1e43e15996e458f3613d0f11d8c387b2eaeb4302aeeb00d291612bb0c00",
    );
}

#[test]
fn identity_derive_matches_recorded_key() {
    let text = std::fs::read_to_string(kat_path()).unwrap();
    let (public, signature) = parse_kat(&text);
    let (got_public, got_signature) = derive_public_and_signature();
    assert_eq!(got_public, public);
    assert_eq!(got_signature, signature);
}

#[test]
#[ignore = "rewrites tests/fixtures/compat/identity/derive_kat.txt"]
fn write_identity_derive_fixture() {
    let (public, signature) = derive_public_and_signature();
    let path = kat_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    let text = format!("public={public}\nsignature={signature}\n");
    std::fs::write(path, text).unwrap();
}
