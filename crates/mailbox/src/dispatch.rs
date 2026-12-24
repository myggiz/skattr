// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Myggiz B.V.

//! Pure per-frame request handlers.
//!
//! Each `handle_*` returns a [`MailboxFrame`] for the server to send
//! back. Errors are projected to [`ErrorBody`] frames via
//! [`MailboxError::to_wire_code`] in the caller; handlers themselves
//! don't decide whether to close the connection (the FSM in
//! `server.rs` always keeps the stream open after a typed error).
//!
//! Mutex poisoning on the shared `Challenges` / `ConnRateLimiter` is
//! propagated as a typed error ([`AuthErrorKind::Poisoned`] /
//! [`PolicyErrorKind::Poisoned`]) which the wire boundary folds to
//! [`ErrorCode::Internal`]. This mirrors the pattern from
//! `crates/core/src/storage/pool.rs`.

use std::sync::Mutex;

use sha2::Digest as _;
use skattr_core::mailbox::protocol::{
    Challenge, ChallengeNonce, Delete, DeleteOk, Deposit, DepositOk, ErrorBody, Fetch,
    FetchResponse, PendingDeposit, PROTOCOL_VERSION,
};

use crate::auth::{payload_digest, Challenges, OP_BYTE_DELETE, OP_BYTE_FETCH};
use crate::codec::MailboxFrame;
use crate::error::{AuthErrorKind, MailboxError, PolicyErrorKind, TransportErrorKind};
use crate::policy::{ConnRateLimiter, GlobalRateLimiter, Policy};
use crate::store::Store;

/// Cluster of references the handlers need. Keeping this as one
/// struct shortens the per-handler signatures.
pub struct DispatchCtx<'a> {
    /// Backing deposit store.
    pub store: &'a Store,
    /// Operator policy (size, TTL, caps).
    pub policy: &'a Policy,
    /// Shared challenge-nonce table (issued + verified here).
    pub challenges: &'a Mutex<Challenges>,
    /// Per-connection token-bucket pair (deposit + fetch).
    pub conn_rl: &'a Mutex<ConnRateLimiter>,
    /// Server-wide deposit token bucket.
    pub global_rl: &'a GlobalRateLimiter,
}

fn check_version(version: u16) -> Result<(), MailboxError> {
    if version != PROTOCOL_VERSION {
        return Err(MailboxError::Transport(
            TransportErrorKind::UnsupportedVersion,
        ));
    }
    Ok(())
}

/// Build the wire `ErrorBody` for any `MailboxError`. Used by the
/// dispatcher when it needs to convert an internal error into the
/// frame to write back.
#[must_use]
pub fn error_frame(err: &MailboxError) -> MailboxFrame {
    let code = err.to_wire_code();
    // Never include payload-derived strings in `message`; only stable
    // human prose. Drives the redaction unit test in Task 24.
    let message = match err {
        MailboxError::Auth(_) => "auth failed".to_string(),
        MailboxError::Policy(PolicyErrorKind::TooLarge) => "too large".to_string(),
        MailboxError::Policy(PolicyErrorKind::TtlTooLong) => "ttl too long".to_string(),
        MailboxError::Policy(PolicyErrorKind::TtlTooShort) => "ttl too short".to_string(),
        MailboxError::Policy(PolicyErrorKind::RateLimited) => "rate limited".to_string(),
        MailboxError::Policy(PolicyErrorKind::RecipientFull) => "recipient full".to_string(),
        MailboxError::Policy(PolicyErrorKind::ServerFull) => "server full".to_string(),
        MailboxError::Policy(PolicyErrorKind::RecipientLimit) => "recipient limit".to_string(),
        MailboxError::Policy(PolicyErrorKind::TooManyDeleteIds) => {
            "too many delete ids".to_string()
        }
        MailboxError::Transport(TransportErrorKind::UnsupportedVersion) => {
            "unsupported version".to_string()
        }
        MailboxError::Transport(TransportErrorKind::DecodeFailed(_)) => {
            "malformed request".to_string()
        }
        _ => "internal error".to_string(),
    };
    MailboxFrame::Error(ErrorBody { code, message })
}

/// `Deposit` handler.
pub fn handle_deposit(
    ctx: &DispatchCtx<'_>,
    body: Deposit,
    now: i64,
    now_secs_f: f64,
) -> Result<MailboxFrame, MailboxError> {
    check_version(body.version)?;
    if u64::try_from(body.ciphertext.len()).unwrap_or(u64::MAX) > ctx.policy.max_deposit_size {
        return Err(MailboxError::Policy(PolicyErrorKind::TooLarge));
    }

    {
        let mut rl = ctx
            .conn_rl
            .lock()
            .map_err(|_| MailboxError::Policy(PolicyErrorKind::Poisoned))?;
        rl.deposits.try_acquire(now_secs_f)?;
    }
    ctx.global_rl.try_acquire(now_secs_f)?;

    let ttl = ctx.policy.resolve_ttl(body.ttl_request)?;
    let expires_at = now.saturating_add(i64::from(ttl));

    let id = ctx.store.insert(
        body.recipient_hash,
        body.ciphertext,
        now,
        expires_at,
        ctx.policy.recipient_cap_bytes,
        ctx.policy.global_storage_cap_bytes,
        ctx.policy.max_recipients,
        now,
    )?;

    Ok(MailboxFrame::DepositOk(DepositOk {
        deposit_id: id,
        expires_at,
    }))
}

/// `Challenge` handler.
pub fn handle_challenge(
    ctx: &DispatchCtx<'_>,
    body: Challenge,
    now: i64,
) -> Result<MailboxFrame, MailboxError> {
    check_version(body.version)?;
    let mut c = ctx
        .challenges
        .lock()
        .map_err(|_| MailboxError::Auth(AuthErrorKind::Poisoned))?;
    let nonce = c.issue(body.identity_hash, now);
    Ok(MailboxFrame::ChallengeNonce(ChallengeNonce {
        nonce,
        issued_at: now,
    }))
}

/// `Fetch` handler.
pub fn handle_fetch(
    ctx: &DispatchCtx<'_>,
    body: Fetch,
    now: i64,
    now_secs_f: f64,
) -> Result<MailboxFrame, MailboxError> {
    check_version(body.version)?;

    {
        let mut rl = ctx
            .conn_rl
            .lock()
            .map_err(|_| MailboxError::Policy(PolicyErrorKind::Poisoned))?;
        rl.fetches.try_acquire(now_secs_f)?;
    }

    // Auth digest input is a positional tuple (CBOR definite-length
    // array) so the encoding has no field-order ambiguity. Order is
    // frozen here as part of the v1 wire surface; reordering breaks
    // signature compatibility and requires MAILBOX_PROTOCOL_VERSION = 2.
    let digest = payload_digest(&(body.version, body.identity_pubkey, body.nonce))?;

    {
        let mut c = ctx
            .challenges
            .lock()
            .map_err(|_| MailboxError::Auth(AuthErrorKind::Poisoned))?;
        c.verify(
            body.nonce,
            body.identity_pubkey,
            &body.signature,
            OP_BYTE_FETCH,
            digest,
            now,
        )?;
    }

    let recipient_hash: [u8; 32] = sha2::Sha256::digest(body.identity_pubkey).into();
    let stored = ctx.store.fetch(recipient_hash, now)?;
    let deposits = stored
        .into_iter()
        .map(|s| PendingDeposit {
            deposit_id: s.deposit_id,
            ciphertext: s.ciphertext,
            received_at: s.received_at,
        })
        .collect();
    Ok(MailboxFrame::FetchResponse(FetchResponse { deposits }))
}

/// `Delete` handler.
pub fn handle_delete(
    ctx: &DispatchCtx<'_>,
    body: Delete,
    now: i64,
) -> Result<MailboxFrame, MailboxError> {
    check_version(body.version)?;

    if body.deposit_ids.len() > ctx.policy.max_delete_ids as usize {
        return Err(MailboxError::Policy(PolicyErrorKind::TooManyDeleteIds));
    }

    let digest = payload_digest(&(
        body.version,
        body.identity_pubkey,
        body.nonce,
        body.deposit_ids.as_slice(),
    ))?;

    {
        let mut c = ctx
            .challenges
            .lock()
            .map_err(|_| MailboxError::Auth(AuthErrorKind::Poisoned))?;
        c.verify(
            body.nonce,
            body.identity_pubkey,
            &body.signature,
            OP_BYTE_DELETE,
            digest,
            now,
        )?;
    }

    let recipient_hash: [u8; 32] = sha2::Sha256::digest(body.identity_pubkey).into();
    let (deleted, not_found) = ctx.store.delete(recipient_hash, &body.deposit_ids)?;
    Ok(MailboxFrame::DeleteOk(DeleteOk { deleted, not_found }))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};
    use rand::rngs::OsRng;
    use rand::RngCore;
    use sha2::Digest;
    use skattr_core::mailbox::protocol::ErrorCode;
    use zeroize::Zeroizing;

    use crate::auth::Challenges;
    use crate::codec::MailboxFrame;
    use crate::policy::{ConnRateLimiter, GlobalRateLimiter, Policy};
    use crate::store::Store;

    fn fixture() -> (
        Store,
        Policy,
        Mutex<Challenges>,
        Mutex<ConnRateLimiter>,
        GlobalRateLimiter,
    ) {
        let store = Store::in_memory().unwrap();
        let policy = Policy::recommended();
        let chal = Mutex::new(Challenges::default());
        let conn = Mutex::new(ConnRateLimiter::from_policy(&policy, 0.0));
        let global = GlobalRateLimiter::from_policy(&policy, 0.0);
        (store, policy, chal, conn, global)
    }

    #[test]
    fn deposit_happy_path() {
        let (store, policy, chal, conn, global) = fixture();
        let ctx = DispatchCtx {
            store: &store,
            policy: &policy,
            challenges: &chal,
            conn_rl: &conn,
            global_rl: &global,
        };
        let resp = handle_deposit(
            &ctx,
            Deposit {
                version: PROTOCOL_VERSION,
                recipient_hash: [0xAA; 32],
                ciphertext: vec![1, 2, 3, 4],
                ttl_request: 86_400,
            },
            100,
            0.0,
        )
        .unwrap();
        assert!(matches!(resp, MailboxFrame::DepositOk(_)));
    }

    #[test]
    fn deposit_too_large() {
        let (store, policy, chal, conn, global) = fixture();
        let ctx = DispatchCtx {
            store: &store,
            policy: &policy,
            challenges: &chal,
            conn_rl: &conn,
            global_rl: &global,
        };
        let err = handle_deposit(
            &ctx,
            Deposit {
                version: PROTOCOL_VERSION,
                recipient_hash: [0; 32],
                ciphertext: vec![0; (policy.max_deposit_size + 1) as usize],
                ttl_request: 86_400,
            },
            100,
            0.0,
        )
        .expect_err("must reject");
        assert_eq!(err.to_wire_code(), ErrorCode::TooLarge);
    }

    #[test]
    fn deposit_unsupported_version() {
        let (store, policy, chal, conn, global) = fixture();
        let ctx = DispatchCtx {
            store: &store,
            policy: &policy,
            challenges: &chal,
            conn_rl: &conn,
            global_rl: &global,
        };
        let err = handle_deposit(
            &ctx,
            Deposit {
                version: 99,
                recipient_hash: [0; 32],
                ciphertext: vec![],
                ttl_request: 0,
            },
            100,
            0.0,
        )
        .expect_err("must reject");
        assert_eq!(err.to_wire_code(), ErrorCode::UnsupportedVersion);
    }

    #[test]
    fn challenge_returns_nonce() {
        let (store, policy, chal, conn, global) = fixture();
        let ctx = DispatchCtx {
            store: &store,
            policy: &policy,
            challenges: &chal,
            conn_rl: &conn,
            global_rl: &global,
        };
        let resp = handle_challenge(
            &ctx,
            Challenge {
                version: PROTOCOL_VERSION,
                identity_hash: [0xCD; 32],
            },
            100,
        )
        .unwrap();
        assert!(matches!(resp, MailboxFrame::ChallengeNonce(_)));
    }

    fn signing_key() -> SigningKey {
        let mut bytes = Zeroizing::new([0u8; 32]);
        OsRng.fill_bytes(bytes.as_mut());
        SigningKey::from_bytes(&bytes)
    }

    fn build_signed_fetch(sk: &SigningKey, nonce: [u8; 32]) -> Fetch {
        let pk: [u8; 32] = sk.verifying_key().to_bytes();
        // Compute digest the same way handle_fetch does — positional
        // tuple (CBOR definite-length array).
        let digest = payload_digest(&(PROTOCOL_VERSION, pk, nonce)).unwrap();
        let input = crate::auth::signing_input(&nonce, OP_BYTE_FETCH, &digest);
        let sig = sk.sign(&input).to_bytes();
        Fetch {
            version: PROTOCOL_VERSION,
            identity_pubkey: pk,
            nonce,
            signature: sig,
        }
    }

    #[test]
    fn fetch_happy_path_returns_pending_deposits() {
        let (store, policy, chal, conn, global) = fixture();
        let sk = signing_key();
        let pk: [u8; 32] = sk.verifying_key().to_bytes();
        let id_hash: [u8; 32] = sha2::Sha256::digest(pk).into();
        // Pre-deposit something for the recipient.
        store
            .insert(
                id_hash,
                vec![9, 9, 9],
                100,
                999_999,
                policy.recipient_cap_bytes,
                policy.global_storage_cap_bytes,
                policy.max_recipients,
                100,
            )
            .unwrap();
        // Issue a nonce.
        let nonce = chal.lock().unwrap().issue(id_hash, 200);
        let fetch = build_signed_fetch(&sk, nonce);
        let ctx = DispatchCtx {
            store: &store,
            policy: &policy,
            challenges: &chal,
            conn_rl: &conn,
            global_rl: &global,
        };
        let resp = handle_fetch(&ctx, fetch, 210, 0.0).unwrap();
        if let MailboxFrame::FetchResponse(r) = resp {
            assert_eq!(r.deposits.len(), 1);
        } else {
            panic!("expected FetchResponse");
        }
    }

    #[test]
    fn fetch_invalid_signature_rejected() {
        let (store, policy, chal, conn, global) = fixture();
        let sk = signing_key();
        let pk: [u8; 32] = sk.verifying_key().to_bytes();
        let id_hash: [u8; 32] = sha2::Sha256::digest(pk).into();
        let nonce = chal.lock().unwrap().issue(id_hash, 200);
        let mut fetch = build_signed_fetch(&sk, nonce);
        fetch.signature[0] ^= 0xFF;
        let ctx = DispatchCtx {
            store: &store,
            policy: &policy,
            challenges: &chal,
            conn_rl: &conn,
            global_rl: &global,
        };
        let err = handle_fetch(&ctx, fetch, 210, 0.0).expect_err("must reject");
        assert_eq!(err.to_wire_code(), ErrorCode::InvalidSignature);
    }

    #[test]
    fn delete_rejects_oversize_id_list() {
        let (store, mut policy, chal, conn, global) = fixture();
        policy.max_delete_ids = 2;
        let sk = signing_key();
        let pk: [u8; 32] = sk.verifying_key().to_bytes();
        let id_hash: [u8; 32] = sha2::Sha256::digest(pk).into();
        let nonce = chal.lock().unwrap().issue(id_hash, 200);
        // 3 ids > cap of 2. Signature need not be valid: the length check
        // must reject BEFORE auth.
        let body = Delete {
            version: PROTOCOL_VERSION,
            identity_pubkey: pk,
            nonce,
            signature: [0u8; 64],
            deposit_ids: vec![[1u8; 16], [2u8; 16], [3u8; 16]],
        };
        let ctx = DispatchCtx {
            store: &store,
            policy: &policy,
            challenges: &chal,
            conn_rl: &conn,
            global_rl: &global,
        };
        let err = handle_delete(&ctx, body, 210).expect_err("must reject oversize");
        assert!(matches!(
            err,
            MailboxError::Policy(PolicyErrorKind::TooManyDeleteIds)
        ));
    }
}
