# Compatibility fixtures

Throwaway data for the tests that later dependency bumps must keep passing.
Every value comes from a fixed test pattern in the compat tests under
`crates/core/src`. Nothing here is a user key, a user database, or a
production onion address.

Ignored tests rewrite the files. The other tests only read them.

- `write_mls_compat_fixtures`
- `write_noise_compat_fixture`
- `write_age_and_sqlite_fixtures`
- `write_identity_derive_fixture`
- `write_onion_address_fixture`
- `write_onion_keystore_fixture`

| Path | Contents |
| --- | --- |
| `mls/` | Two-member group a few epochs in, both external PSKs, one ciphertext each way, a later commit, a Welcome, and a spare key package. OpenMLS fills leaf and init keys from its own RNG at write time, so this directory is one capture from the current OpenMLS. The identity seeds and PSK bytes are the fixed test patterns. |
| `noise/transcript.cbor` | Noise_XK handshake and 20 transport messages each way. Static keys and ephemerals are fixed test values. |
| `onion/address.txt` | `.onion` for the fixed test secret. |
| `onion/keystore/` | Arti keystore holding that same secret, written by the current Arti. |
| `age/sample.age` | scrypt file. Passphrase: `skattr-compat-test-passphrase`. Work factor 2^12. |
| `sqlite/` | WAL-mode database with one marker row, `fixture` = `skattr-compat-v1`. |
| `identity/derive_kat.txt` | Public key and signature from `IdentityKey::from_seed` on seed byte `0x42` repeated 32 times, over the message `skattr-compat-ed25519-v1`. |

These files were produced by the versions pinned in this commit: OpenMLS 0.8.1, snow 0.9.7, age 0.11.2, rusqlite 0.38.0, ed25519-dalek 2.2.0.
