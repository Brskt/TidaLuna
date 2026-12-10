use super::net::fetch_cover;
use crate::audio::flac_tags::Picture;
use anyhow::Context;
use serde::de::{IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer};
use std::collections::BTreeMap;
use std::fmt;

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

/// One tag value as the renderer sends it. Text and lists of texts are kept, any other shape is
/// named for the log and dropped without a tree behind it.
enum Field {
    Text(String),
    /// Empty and non-text items are already left out.
    List(Vec<String>),
    Null,
    Other(&'static str),
}

struct FieldVisitor;

impl<'de> Visitor<'de> for FieldVisitor {
    type Value = Field;

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("a JSON value")
    }

    fn visit_str<E>(self, text: &str) -> Result<Field, E> {
        Ok(Field::Text(text.to_owned()))
    }

    fn visit_string<E>(self, text: String) -> Result<Field, E> {
        Ok(Field::Text(text))
    }

    fn visit_bool<E>(self, _: bool) -> Result<Field, E> {
        Ok(Field::Other("a boolean"))
    }

    fn visit_i64<E>(self, _: i64) -> Result<Field, E> {
        Ok(Field::Other("a number"))
    }

    fn visit_u64<E>(self, _: u64) -> Result<Field, E> {
        Ok(Field::Other("a number"))
    }

    fn visit_f64<E>(self, _: f64) -> Result<Field, E> {
        Ok(Field::Other("a number"))
    }

    fn visit_unit<E>(self) -> Result<Field, E> {
        Ok(Field::Null)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Field, A::Error> {
        let mut texts = Vec::new();
        while let Some(item) = seq.next_element::<Field>()? {
            if let Field::Text(text) = item
                && !text.is_empty()
            {
                texts.push(text);
            }
        }
        Ok(Field::List(texts))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Field, A::Error> {
        while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
        Ok(Field::Other("an object"))
    }
}

/// Hand-written: an untagged enum would first copy the whole value into a tree to pick a variant.
impl<'de> Deserialize<'de> for Field {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Field, D::Error> {
        deserializer.deserialize_any(FieldVisitor)
    }
}

/// The object holding the fields. Any other shape is drained without a tree.
struct FieldsVisitor;

impl<'de> Visitor<'de> for FieldsVisitor {
    type Value = BTreeMap<String, Field>;

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("a JSON value")
    }

    fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
        Ok(BTreeMap::new())
    }

    fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
        Ok(BTreeMap::new())
    }

    fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
        Ok(BTreeMap::new())
    }

    fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
        Ok(BTreeMap::new())
    }

    fn visit_str<E>(self, _: &str) -> Result<Self::Value, E> {
        Ok(BTreeMap::new())
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E> {
        Ok(BTreeMap::new())
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        while seq.next_element::<IgnoredAny>()?.is_some() {}
        Ok(BTreeMap::new())
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut fields = BTreeMap::new();
        while let Some((key, value)) = map.next_entry::<String, Field>()? {
            fields.insert(key, value);
        }
        Ok(fields)
    }
}

/// A `tags` value that is not an object reads as no fields.
fn fields_only<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<BTreeMap<String, Field>, D::Error> {
    deserializer.deserialize_any(FieldsVisitor)
}

/// A `coverUrl` that is not a string reads as no cover.
fn text_only<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<String>, D::Error> {
    match Field::deserialize(deserializer)? {
        Field::Text(url) => Ok(Some(url)),
        _ => Ok(None),
    }
}

/// What `plugin.download` reads out of the `tags` it is sent: the Vorbis fields and the cover url.
/// A `serde_json::Value` here would let a plugin build a tree many times the size of its text.
#[derive(Deserialize)]
struct TagMeta {
    #[serde(default, deserialize_with = "fields_only")]
    tags: BTreeMap<String, Field>,
    #[serde(rename = "coverUrl", default, deserialize_with = "text_only")]
    cover_url: Option<String>,
}

impl TagMeta {
    fn comments(self) -> Vec<(String, String)> {
        let mut comments = Vec::new();
        for (key, value) in self.tags {
            let field = vorbis_field(&key);
            if !valid_field_name(&field) {
                crate::vprintln!("[DOWNLOAD] Skipping tag with an unusable field name {key:?}");
                continue;
            }
            match value {
                Field::Text(text) if !text.is_empty() => comments.push((field, text)),
                // Vorbis repeats a field for multiple values rather than joining them.
                Field::List(texts) => {
                    comments.extend(texts.into_iter().map(|text| (field.clone(), text)));
                }
                Field::Null => {}
                Field::Text(_) => {
                    crate::vprintln2!("[DOWNLOAD] Skipping tag {field} of unusable shape: \"\"")
                }
                Field::Other(shape) => {
                    crate::vprintln2!("[DOWNLOAD] Skipping tag {field} of unusable shape: {shape}")
                }
            }
        }
        comments
    }
}

/// A cover that cannot be fetched is logged and skipped: the track is still worth writing.
/// A `meta` that is a number or a string fails the download.
pub(super) async fn read_tags(
    meta: &serde_json::value::RawValue,
) -> anyhow::Result<(Vec<(String, String)>, Option<Picture>)> {
    let meta: TagMeta = serde_json::from_str(meta.get()).context("bad download tags")?;
    let picture = match meta.cover_url.as_deref() {
        Some(url) if !url.is_empty() => fetch_cover(url).await,
        _ => None,
    };
    Ok((meta.comments(), picture))
}

#[cfg(test)]
#[path = "../../../../tests/unit/ipc/plugin/download/content.rs"]
mod tests;
