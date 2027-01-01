//! Tests for `src/video/codec/supervisor/io.rs`, attached by `#[path]`.

use super::*;
use crate::video::codec::sha256_bytes;

/// An absolute `file_name` replaces the codec directory in the `join` of `installed_path`: the
/// test hashes its own temp file and never reads the real data directory.
#[tokio::test]
async fn the_supervisors_verify_hashes_the_file_at_the_installed_path() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("installed-bytes.so");
    let bytes = b"the bytes the digest was taken over";
    std::fs::write(&path, bytes).unwrap();
    let target: &'static CodecTarget = Box::leak(Box::new(CodecTarget {
        os: "test",
        arch: "test",
        sha256: Box::leak(sha256_bytes(bytes).into_boxed_str()),
        file_name: Box::leak(path.to_str().unwrap().to_owned().into_boxed_str()),
    }));

    let on_disk = OnDisk {
        target: Some(target),
    };

    assert!(matches!(on_disk.verify().await, Some(Verified::Installed(p)) if p == path));
    assert!(OnDisk { target: None }.verify().await.is_none());
}
