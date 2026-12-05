use super::net::fetch_cover;
use crate::audio::flac_tags::Picture;

/// What a body's first bytes say it is. Judged on bytes, never the file name: `fileExtension()`
/// answers `flac` for every BTS manifest including AAC, which arrives as ISO-BMFF.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Flac,
    IsoBmff,
    /// Neither: refused before a byte of it reaches the disk.
    Other,
}

/// The bytes it takes to tell the kinds apart: an ISO-BMFF box type sits at offset 4.
pub(super) const KIND_PREFIX: usize = 8;

/// At most [`KIND_PREFIX`] bytes decide. A magic prefix only picks the judge:
/// `#abcftyp\n[Desktop Entry]` passes here and fails the chain that follows.
pub(super) fn kind_of(prefix: &[u8]) -> Kind {
    if prefix.starts_with(b"fLaC") {
        Kind::Flac
    } else if prefix.get(4..8) == Some(b"ftyp") {
        Kind::IsoBmff
    } else {
        Kind::Other
    }
}

/// An ISO-BMFF box chain opening on `ftyp` and accounting for every byte to the end, judged as the
/// bytes arrive. Text in the first four bytes (a size) yields one that does not land on the end,
/// which rejects a polyglot prefix and appended data. `FlacStream` judges FLAC the same way.
///
/// This only proves the file cannot ALSO be parsed as something else from offset 0. It seals neither
/// the opaque payload (`mdat`, FLAC frames) nor the plugin's tags added after it: an archive reader
/// finds a ZIP in those. What keeps such a reader away is the audio name `run` holds the file to.
pub(super) struct BoxChain {
    header: [u8; 16],
    filled: usize,
    /// 8, or 16 once a header says a 64-bit size follows its type.
    header_len: usize,
    /// Bytes of the current box still to come; `None` while a header is being read.
    left: Option<u64>,
    seen_ftyp: bool,
    broken: bool,
}

impl BoxChain {
    pub(super) fn new() -> Self {
        Self {
            header: [0; 16],
            filled: 0,
            header_len: 8,
            left: None,
            seen_ftyp: false,
            broken: false,
        }
    }

    pub(super) fn feed(&mut self, mut data: &[u8]) {
        while !data.is_empty() && !self.broken {
            match self.left {
                Some(left) => {
                    let take = usize::try_from(left).unwrap_or(usize::MAX).min(data.len());
                    data = &data[take..];
                    let left = left - take as u64;
                    self.left = (left > 0).then_some(left);
                }
                None => {
                    let take = (self.header_len - self.filled).min(data.len());
                    self.header[self.filled..self.filled + take].copy_from_slice(&data[..take]);
                    self.filled += take;
                    data = &data[take..];
                    if self.filled == self.header_len {
                        self.close_header();
                    }
                }
            }
        }
    }

    /// Landed exactly on the end, and saw at least the `ftyp`.
    pub(super) fn is_complete(&self) -> bool {
        !self.broken && self.seen_ftyp && self.left.is_none() && self.filled == 0
    }

    fn close_header(&mut self) {
        if !self.seen_ftyp && &self.header[4..8] != b"ftyp" {
            self.broken = true;
            return;
        }
        self.seen_ftyp = true;
        let size = u32::from_be_bytes([
            self.header[0],
            self.header[1],
            self.header[2],
            self.header[3],
        ]);
        let size = match size {
            // Spec-legal for a final box, meaning "to end of file", which is the escape hatch: `ftyp`
            // then a zero-size box swallows any payload and the walk still terminates happily. TIDAL
            // writes explicit sizes.
            0 => None,
            // 1 means a 64-bit size follows the type. Accepted for real media, whose `mdat` needs
            // it past 4 GiB.
            1 if self.header_len == 8 => {
                self.header_len = 16;
                return;
            }
            1 => Some(u64::from_be_bytes(
                self.header[8..16].try_into().unwrap_or([0; 8]),
            ))
            .filter(|s| *s >= 16),
            // Smaller than its own header.
            s => Some(u64::from(s)).filter(|s| *s >= 8),
        };
        let Some(size) = size else {
            self.broken = true;
            return;
        };
        let header_len = self.header_len as u64;
        self.filled = 0;
        self.header_len = 8;
        let left = size - header_len;
        self.left = (left > 0).then_some(left);
    }
}

/// A Vorbis field name is printable ASCII without `=`. The names arrive as JSON keys: a
/// crafted one could emit an entry parsers split in the wrong place and read as a value.
fn valid_field_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| (0x20..=0x7D).contains(&b) && b != b'=')
}

/// The tag keys are Vorbis field names once upper-cased, with one exception: `genres`
/// would become `GENRES`, and the field every player reads is the singular `GENRE`.
fn vorbis_field(key: &str) -> String {
    if key.eq_ignore_ascii_case("genres") {
        return "GENRE".to_string();
    }
    key.to_uppercase()
}

/// A cover that cannot be fetched is logged and skipped: the track is still worth writing.
pub(super) async fn read_tags(
    meta: Option<&serde_json::Value>,
) -> (Vec<(String, String)>, Option<Picture>) {
    let Some(meta) = meta else {
        return (Vec::new(), None);
    };

    let mut comments = Vec::new();
    if let Some(fields) = meta.get("tags").and_then(|t| t.as_object()) {
        for (key, value) in fields {
            let field = vorbis_field(key);
            if !valid_field_name(&field) {
                crate::vprintln!("[DOWNLOAD] Skipping tag with an unusable field name {key:?}");
                continue;
            }
            match value {
                serde_json::Value::String(text) if !text.is_empty() => {
                    comments.push((field, text.clone()));
                }
                // Vorbis repeats a field for multiple values rather than joining them.
                serde_json::Value::Array(items) => {
                    for item in items.iter().filter_map(|i| i.as_str()) {
                        if !item.is_empty() {
                            comments.push((field.clone(), item.to_string()));
                        }
                    }
                }
                serde_json::Value::Null => {}
                other => {
                    crate::vprintln2!("[DOWNLOAD] Skipping tag {field} of unusable shape: {other}")
                }
            }
        }
    }

    let picture = match meta.get("coverUrl").and_then(|u| u.as_str()) {
        Some(url) if !url.is_empty() => fetch_cover(url).await,
        _ => None,
    };
    (comments, picture)
}

#[cfg(test)]
#[path = "../../../../tests/unit/ipc/plugin/download/content.rs"]
mod tests;
