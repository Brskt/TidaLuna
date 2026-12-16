//! Names on disk and on the release page. The installer takes three of them (the journal, its
//! temporary file, the staging folder) from xtask as `-D` defines: a rename here reaches the next
//! installer, never an install already out there.

/// The folder the app stages a verified update in, for the helper to apply.
pub const STAGING_DIR: &str = ".update-staging";

/// The update journal: an apply under way, or a finished one's leftovers still to delete.
pub const JOURNAL_FILE: &str = ".update-journal.json";

/// The next journal while it is written, renamed over [`JOURNAL_FILE`] once whole.
pub const JOURNAL_TMP: &str = ".update-journal.json.tmp";

/// Prefix of the names a rollback moves held images to, at the top of the install folder; the
/// app deletes them at boot.
pub const ASIDE_PREFIX: &str = ".update-aside.";

/// The manifest of the build in the install folder.
pub const MANIFEST_FILE: &str = "manifest.json";

/// The platform name a manifest's `target` carries. xtask computes its own (it also names the
/// macOS builds this one calls unsupported).
pub const TARGET: &str = {
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    {
        "windows-amd64"
    }
    #[cfg(all(target_os = "windows", target_arch = "aarch64"))]
    {
        "windows-arm64"
    }
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        "linux-amd64"
    }
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    {
        "linux-arm64"
    }
    #[cfg(not(any(
        all(target_os = "windows", target_arch = "x86_64"),
        all(target_os = "windows", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64"),
        all(target_os = "linux", target_arch = "aarch64"),
    )))]
    {
        "unsupported"
    }
};

/// The release asset holding this platform's signed manifest; its signature sits beside it under
/// the same name plus `.sig`.
pub fn manifest_asset_name() -> String {
    format!("manifest-{TARGET}.json")
}
