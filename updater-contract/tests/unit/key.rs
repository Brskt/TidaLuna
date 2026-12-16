//! Tests for `updater-contract/src/key.rs`, attached to it by `#[path]`.

use super::{SignatureError, UPDATE_PUBLIC_KEY, verify_manifest_with};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use ed25519_dalek::{Signer, SigningKey, VerifyingKey};

fn sign(seed: [u8; 32], msg: &[u8]) -> ([u8; 32], String) {
    let sk = SigningKey::from_bytes(&seed);
    let sig = sk.sign(msg);
    (sk.verifying_key().to_bytes(), BASE64.encode(sig.to_bytes()))
}

#[test]
fn only_the_manifest_signed_by_the_key_verifies() {
    let (key, signature) = sign([7u8; 32], b"manifest");
    let (_, by_another_key) = sign([9u8; 32], b"manifest");
    let verify = |manifest: &[u8], sig_b64: &str| verify_manifest_with(&key, manifest, sig_b64);

    let mismatch = Err(SignatureError::Mismatch);
    assert_eq!(verify(b"manifest", &signature), Ok(()));
    assert_eq!(verify(b"manifest-TAMPERED", &signature), mismatch);
    assert_eq!(verify(b"manifest", &by_another_key), mismatch);
    let malformed = verify(b"manifest", "!!notb64!!");
    assert_eq!(malformed, Err(SignatureError::Encoding));
}

/// A rotated key pasted wrong would only show on users' machines, as every update refused.
#[test]
fn the_embedded_key_is_a_point_on_the_curve() {
    assert!(VerifyingKey::from_bytes(&UPDATE_PUBLIC_KEY).is_ok());
}
