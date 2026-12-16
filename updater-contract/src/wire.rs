use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::names::TARGET;

/// A release's manifest, as xtask writes it and CI signs it. A field added later takes
/// `#[serde(default)]`: an install reads the manifest of the build it came from.
#[derive(Serialize, Deserialize)]
pub struct Manifest {
    pub version: String,
    pub min_version: String,
    pub target: String,
    pub files: BTreeMap<String, FileEntry>,
    /// Linux only: the lowest `/usr/lib/tidalunar/SANDBOX_PROTOCOL_VERSION` the system bootstrap
    /// must have for this update to be safe to apply.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox_protocol_required: Option<u32>,
    /// The release this one's delta archive diffs against; stamped by CI, not by xtask.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delta_from: Option<String>,
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
pub struct FileEntry {
    pub sha256: String,
    pub size: u64,
}

/// A manifest built for another platform than the running one.
#[derive(Debug)]
pub struct TargetMismatch {
    pub found: String,
}

impl fmt::Display for TargetMismatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "manifest target mismatch: expected {TARGET}, got {}",
            self.found
        )
    }
}

impl std::error::Error for TargetMismatch {}

impl Manifest {
    pub fn verify_target(&self) -> Result<(), TargetMismatch> {
        if self.target == TARGET {
            Ok(())
        } else {
            Err(TargetMismatch {
                found: self.target.clone(),
            })
        }
    }
}
