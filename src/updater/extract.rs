//! Unpacks a downloaded update archive into its attempt folder. No hash covers the archive's bytes
//! before this runs; the signed manifest alone limits the writes to the files it lists, at the
//! size it records, once. A file it does not list is read past.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use anyhow::bail;
use updater_contract::Manifest;

/// Room each listed file may take for its header records: the header, a long-name record and that
/// record's data block.
#[cfg(target_os = "linux")]
const HEADER_ROOM: u64 = 3 * 512;

/// What an archive may hold beside the listed files: their folder entries, the readme and bundle
/// manifest a full archive carries, the end-of-archive blocks and padding.
#[cfg(target_os = "linux")]
const UNLISTED_BYTES_MAX: u64 = 1024 * 1024;

/// The files a manifest allows out of the archive, each by its signed size.
#[cfg_attr(
    not(any(target_os = "windows", target_os = "linux")),
    expect(dead_code, reason = "no update archive is extracted on macOS")
)]
pub(super) struct ExpectedFiles {
    sizes: HashMap<String, u64>,
    written: HashSet<String>,
}

/// What to do with one archive entry.
#[derive(Debug, PartialEq, Eq)]
#[cfg_attr(
    not(any(target_os = "windows", target_os = "linux")),
    expect(dead_code, reason = "no update archive is extracted on macOS")
)]
enum Admission {
    Write(u64),
    /// Not a file the manifest lists: read past.
    Skip,
}

impl ExpectedFiles {
    pub(super) fn of(manifest: &Manifest) -> Self {
        Self {
            sizes: manifest
                .files
                .iter()
                .map(|(path, entry)| (path.clone(), entry.size))
                .collect(),
            written: HashSet::new(),
        }
    }

    /// Judged on the size the archive declares, before any of its bytes are read. A delta may
    /// leave listed files out; a listed file must match its manifest size and appear once.
    #[cfg_attr(
        not(any(target_os = "windows", target_os = "linux")),
        expect(dead_code, reason = "no update archive is extracted on macOS")
    )]
    fn admit(&mut self, rel: &str, declared: u64) -> anyhow::Result<Admission> {
        let Some(&size) = self.sizes.get(rel) else {
            return Ok(Admission::Skip);
        };
        if !self.written.insert(rel.to_owned()) {
            bail!("{rel} appears twice in the archive");
        }
        if declared != size {
            bail!("{rel} is {declared} bytes in the archive, {size} in the manifest");
        }
        Ok(Admission::Write(size))
    }

    /// The most the decompressed archive may hold. Tar reads long-name and extended-header
    /// records into memory before an entry is handed over: only a bound on the stream reaches them.
    #[cfg(target_os = "linux")]
    fn stream_budget(&self) -> u64 {
        self.sizes.values().fold(UNLISTED_BYTES_MAX, |total, size| {
            total
                .saturating_add(HEADER_ROOM)
                .saturating_add(size.next_multiple_of(512))
        })
    }
}

pub(super) fn extract_archive(
    archive: &Path,
    dest: &Path,
    expected: ExpectedFiles,
) -> anyhow::Result<()> {
    #[cfg(target_os = "windows")]
    return extract_zip(archive, dest, expected);
    #[cfg(target_os = "linux")]
    return extract_tar_gz(archive, dest, expected);
    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    {
        let _ = (archive, dest, expected);
        bail!("update extraction unsupported on this platform");
    }
}

/// Copy exactly `size` bytes: one byte more is an archive that lied about its entry.
#[cfg(any(target_os = "windows", target_os = "linux"))]
fn copy_exact(
    reader: &mut impl std::io::Read,
    out: &mut std::fs::File,
    rel: &str,
    size: u64,
) -> anyhow::Result<()> {
    use anyhow::Context;
    use std::io::Read;

    let copied = std::io::copy(&mut reader.take(size.saturating_add(1)), out)
        .with_context(|| format!("extract {rel}"))?;
    if copied != size {
        bail!("{rel} holds {copied} bytes, the manifest says {size}");
    }
    Ok(())
}

/// A new file for an admitted entry, its parent folders made first. Never one already there.
#[cfg(any(target_os = "windows", target_os = "linux"))]
fn create_entry(dest: &Path, rel: &str) -> anyhow::Result<std::fs::File> {
    use anyhow::Context;

    let out_path = dest.join(rel);
    if let Some(parent) = out_path.parent() {
        std::fs::create_dir_all(parent).with_context(|| format!("create the folder of {rel}"))?;
    }
    std::fs::File::options()
        .write(true)
        .create_new(true)
        .open(&out_path)
        .with_context(|| format!("create {}", out_path.display()))
}

#[cfg(target_os = "windows")]
fn extract_zip(zip_path: &Path, dest: &Path, mut expected: ExpectedFiles) -> anyhow::Result<()> {
    use anyhow::Context;
    use updater_contract::is_safe_relative_path;

    let file = std::fs::File::open(zip_path).context("open zip")?;
    let mut archive = zip::ZipArchive::new(file).context("parse zip")?;

    for i in 0..archive.len() {
        let mut entry = archive.by_index(i).context("zip entry")?;
        let name = entry.name().context("zip entry name")?.into_owned();

        if !is_safe_relative_path(&name, dest) {
            bail!("zip entry has unsafe path: {name}");
        }
        // Folders come from the files' own paths.
        if entry.is_dir() {
            continue;
        }
        let Admission::Write(size) = expected.admit(&name, entry.size())? else {
            continue;
        };
        let mut out = create_entry(dest, &name)?;
        copy_exact(&mut entry, &mut out, &name, size)?;
    }
    Ok(())
}

/// Extract a `.tar.gz` whose entries are wrapped in a single top-level directory (the portable
/// tarball layout), stripping it to match the manifest's relative paths.
#[cfg(target_os = "linux")]
fn extract_tar_gz(
    archive_path: &Path,
    dest: &Path,
    mut expected: ExpectedFiles,
) -> anyhow::Result<()> {
    use anyhow::Context;
    use std::os::unix::fs::PermissionsExt;
    use updater_contract::is_safe_relative_path;

    let file = std::fs::File::open(archive_path).context("open tar.gz")?;
    let decoder = Capped {
        inner: flate2::read::GzDecoder::new(file),
        read: 0,
        max: expected.stream_budget(),
    };
    let mut archive = tar::Archive::new(decoder);

    for entry in archive.entries().context("read tar entries")? {
        let mut entry = entry.context("tar entry")?;
        let path = entry.path().context("tar entry path")?.into_owned();

        // Drop the single leading component (tidalunar_{version}_linux_{arch}/).
        let mut comps = path.components();
        comps.next();
        let rel = comps
            .map(|c| c.as_os_str().to_string_lossy())
            .collect::<Vec<_>>()
            .join("/");
        if rel.is_empty() {
            continue;
        }
        if !is_safe_relative_path(&rel, dest) {
            bail!("tar entry has unsafe path: {}", path.display());
        }

        let etype = entry.header().entry_type();
        // Folders come from the files' own paths.
        if etype.is_dir() {
            continue;
        }
        if !etype.is_file() {
            // The payload is plain files only. Reject symlinks/hardlinks/devices: in an archive
            // that isn't hash-bound before extraction, they are a traversal vector.
            bail!("tar entry {rel} has disallowed type {etype:?}");
        }
        let Admission::Write(size) = expected.admit(&rel, entry.size())? else {
            continue;
        };
        let mode = normalized_mode(entry.header().mode().context("tar entry mode")?);
        let mut out = create_entry(dest, &rel)?;
        copy_exact(&mut entry, &mut out, &rel, size)?;
        // Not masked by the umask, unlike a mode given at creation.
        out.set_permissions(std::fs::Permissions::from_mode(mode))
            .with_context(|| format!("set the mode of {rel}"))?;
    }
    Ok(())
}

/// Executable for everyone when the archive marks it executable, else readable: an archive's own
/// bits (group- or world-writable, none at all) never reach the install.
#[cfg(target_os = "linux")]
fn normalized_mode(header_mode: u32) -> u32 {
    if header_mode & 0o111 != 0 {
        0o755
    } else {
        0o644
    }
}

/// A reader that fails once more than `max` bytes went through it.
#[cfg(target_os = "linux")]
struct Capped<R> {
    inner: R,
    read: u64,
    max: u64,
}

#[cfg(target_os = "linux")]
impl<R: std::io::Read> std::io::Read for Capped<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.read = crate::util::byte_cap::bump_capped(self.read, n, self.max)
            .map_err(std::io::Error::other)?;
        Ok(n)
    }
}

#[cfg(test)]
#[path = "../../tests/unit/updater/extract.rs"]
mod tests;
