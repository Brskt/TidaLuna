use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::fsutil::same_path;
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

/// A signed manifest that names another version than the release it was fetched for.
#[derive(Debug)]
pub struct ReleaseMismatch {
    pub signed: String,
    pub release: String,
}

impl fmt::Display for ReleaseMismatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "the manifest names v{}, the release is v{}",
            self.signed, self.release
        )
    }
}

impl std::error::Error for ReleaseMismatch {}

impl Manifest {
    /// The manifest at `path`. `None` only when there is none: a file that cannot be read or
    /// parsed is an error, and a passing antivirus must not read as a first install.
    pub fn load(path: &Path) -> io::Result<Option<Self>> {
        let data = match fs::read(path) {
            Ok(data) => data,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        Ok(Some(serde_json::from_slice(&data)?))
    }

    /// Whether this release installs `path`; such a file is live, whatever calls it obsolete.
    pub fn ships(&self, path: &str) -> bool {
        self.files.keys().any(|listed| same_path(listed, path))
    }

    /// The same release: CI's stamps on the published copy (`delta_from`) do not count.
    pub fn same_release(&self, other: &Self) -> bool {
        self.version == other.version && self.target == other.target && self.files == other.files
    }

    /// The signature covers the manifest, not the release tag it came under: an older signed
    /// manifest put up under a newer tag would install the older build.
    pub fn verify_release(&self, release: &str) -> Result<(), ReleaseMismatch> {
        if self.version == release {
            Ok(())
        } else {
            Err(ReleaseMismatch {
                signed: self.version.clone(),
                release: release.to_owned(),
            })
        }
    }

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
