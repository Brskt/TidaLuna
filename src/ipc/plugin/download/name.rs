/// Characters no filename may carry on Windows, plus the separators that would silently
/// turn a track title into a directory.
const ILLEGAL_NAME_CHARS: &[char] = &['/', '\\', ':', '*', '?', '"', '<', '>', '|'];

/// Longest filename component ext4, APFS and NTFS accept. A byte bound also satisfies NTFS'
/// limit of 255 UTF-16 units, since no UTF-8 byte expands to more than one unit.
const MAX_NAME_BYTES: usize = 255;

/// The extensions `MediaItem.fileExtension` gives a download. Shells, file managers and browsers
/// pick a file's handler by its extension: this decides which program opens what lands here.
const AUDIO_EXTENSIONS: [&str; 2] = ["flac", "m4a"];

pub(in crate::ipc::plugin) fn audio_named(dest: &std::path::Path) -> bool {
    dest.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| AUDIO_EXTENSIONS.iter().any(|a| ext.eq_ignore_ascii_case(a)))
}

/// Sanitize the file name only, leaving the directory as the caller gave it, as upstream
/// does. The name is what carries a track title: an unsanitized `/` turns one into a
/// directory, and a `:` on Windows addresses an NTFS alternate data stream.
///
/// Both the dialog handler and the download derive their ledger key through this; the two must keep
/// agreeing, and a change here that alters the output shifts every key with it.
pub(in crate::ipc::plugin) fn sanitized_destination(
    path: &str,
) -> anyhow::Result<std::path::PathBuf> {
    let raw = std::path::Path::new(path);
    let dir = raw
        .parent()
        .ok_or_else(|| anyhow::anyhow!("destination has no directory: {path}"))?;
    let name = raw
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| anyhow::anyhow!("destination has no file name: {path}"))?;

    let mut clean: String = name
        .chars()
        .map(|c| {
            if ILLEGAL_NAME_CHARS.contains(&c) || c.is_control() {
                '_'
            } else {
                c
            }
        })
        .collect();
    // Judged on the bounded name: the cut can itself leave a device stem behind.
    clean = bounded(&clean);
    if crate::util::device_name::is_dos_device(&clean) {
        clean = bounded(&format!("_{clean}"));
    }
    if clean.is_empty() {
        anyhow::bail!("destination file name is empty after sanitizing: {path}");
    }
    Ok(dir.join(clean))
}

/// `name` within the byte bound and without the trailing dot or space Windows strips, which would
/// leave the written file under another name than the caller was told.
fn bounded(name: &str) -> String {
    let mut out = bound_name(name.trim_end_matches(['.', ' ']));
    // Cutting the stem can expose a trailing dot or space again.
    out.truncate(out.trim_end_matches(['.', ' ']).len());
    out
}

/// Cut the stem, keep the extension. Bounded before anything is fetched: length is the same
/// class of refusal as an illegal character, and a late rename failure wastes a whole track.
fn bound_name(name: &str) -> String {
    if name.len() <= MAX_NAME_BYTES {
        return name.to_string();
    }
    // A leading dot names the file, it does not introduce an extension.
    let (stem, ext) = match name.rfind('.') {
        Some(at) if at > 0 => name.split_at(at),
        _ => (name, ""),
    };
    match MAX_NAME_BYTES
        .checked_sub(ext.len())
        .filter(|budget| *budget > 0)
    {
        Some(budget) => format!("{}{ext}", crate::util::truncate_str(stem, budget)),
        // An extension that fills the budget on its own leaves no stem to keep.
        None => crate::util::truncate_str(name, MAX_NAME_BYTES).to_string(),
    }
}

#[cfg(test)]
#[path = "../../../../tests/unit/ipc/plugin/download/name.rs"]
mod tests;
