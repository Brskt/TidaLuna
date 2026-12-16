//! What the app, the `updater` helper and xtask must agree on: the update manifest, the public key
//! that verifies it, the apply's journal, and the names an update leaves in the install folder. One
//! definition each; the three crates depend on this one and never the other way round.

mod fsutil;
pub mod journal;
mod key;
mod names;
mod wire;

pub use fsutil::{is_safe_relative_path, same_path, sha256_file};
pub use key::{SignatureError, UPDATE_PUBLIC_KEY, verify_manifest, verify_manifest_with};
pub use names::{
    ASIDE_PREFIX, JOURNAL_FILE, JOURNAL_TMP, MANIFEST_FILE, STAGING_DIR, TARGET,
    manifest_asset_name,
};
pub use wire::{FileEntry, Manifest, ReleaseMismatch, TargetMismatch};
