use std::fmt;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use ed25519_dalek::{Signature, Verifier, VerifyingKey};

/// The Ed25519 public key update manifests are verified against. CI signs with the matching
/// `UPDATE_SIGNING_KEY` secret; `cargo xtask generate-keypair` makes a new pair.
pub const UPDATE_PUBLIC_KEY: [u8; 32] = [
    104, 175, 158, 150, 215, 73, 36, 25, 193, 27, 127, 255, 238, 170, 136, 130, 171, 47, 180, 243,
    2, 222, 95, 197, 57, 244, 218, 25, 117, 200, 42, 57,
];

/// Why a manifest's signature was refused.
#[derive(Debug, PartialEq, Eq)]
pub enum SignatureError {
    /// The signature is not base64.
    Encoding,
    /// The decoded bytes are not an Ed25519 signature.
    Format,
    /// The key is not a point on the curve.
    Key,
    /// The signature does not cover these bytes with this key.
    Mismatch,
}

impl fmt::Display for SignatureError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Encoding => "invalid base64 in signature",
            Self::Format => "invalid Ed25519 signature format",
            Self::Key => "invalid public key",
            Self::Mismatch => "manifest signature verification failed",
        })
    }
}

impl std::error::Error for SignatureError {}

/// Check `sig_b64` (base64, surrounding whitespace ignored) over the manifest's exact bytes.
pub fn verify_manifest(manifest: &[u8], sig_b64: &str) -> Result<(), SignatureError> {
    verify_manifest_with(&UPDATE_PUBLIC_KEY, manifest, sig_b64)
}

pub fn verify_manifest_with(
    key: &[u8; 32],
    manifest: &[u8],
    sig_b64: &str,
) -> Result<(), SignatureError> {
    let raw = BASE64
        .decode(sig_b64.trim())
        .map_err(|_| SignatureError::Encoding)?;
    let signature = Signature::from_slice(&raw).map_err(|_| SignatureError::Format)?;
    let key = VerifyingKey::from_bytes(key).map_err(|_| SignatureError::Key)?;
    key.verify(manifest, &signature)
        .map_err(|_| SignatureError::Mismatch)
}

#[cfg(test)]
#[path = "../tests/unit/key.rs"]
mod tests;
