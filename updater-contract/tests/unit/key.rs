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
    let (_other, wrong) = sign([9u8; 32], b"manifest");
    let cases = [
        ("valid", b"manifest".as_slice(), signature.as_str(), Ok(())),
        (
            "tampered manifest",
            b"manifest-TAMPERED".as_slice(),
            signature.as_str(),
            Err(SignatureError::Mismatch),
        ),
        (
            "signed by another key",
            b"manifest".as_slice(),
            wrong.as_str(),
            Err(SignatureError::Mismatch),
        ),
        (
            "malformed base64",
            b"manifest".as_slice(),
            "!!notb64!!",
            Err(SignatureError::Encoding),
        ),
    ];
    for (what, manifest, sig_b64, expected) in cases {
        assert_eq!(
            verify_manifest_with(&key, manifest, sig_b64),
            expected,
            "{what}"
        );
    }
}

/// A rotated key pasted wrong would only show on users' machines, as every update refused.
#[test]
fn the_embedded_key_is_a_point_on_the_curve() {
    assert!(VerifyingKey::from_bytes(&UPDATE_PUBLIC_KEY).is_ok());
}
