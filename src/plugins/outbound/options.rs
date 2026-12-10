//! The options of `plugin.fetch` and `tidal.fetch`, decoded into the three fields the admission
//! reads. Any other key is skipped without building it: a JSON tree costs many times its text, and
//! the text comes from a plugin.

use std::collections::BTreeMap;
use std::fmt;

use serde::de::{Deserialize, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};

/// Headers past this are refused: Go's `net/http` reads 1 MiB by default (`DefaultMaxHeaderBytes`).
const MAX_HEADER_BYTES: usize = 1 << 20;

/// What a header costs beyond its text: the per-entry overhead HPACK counts (RFC 7541, section
/// 4.1). It makes a flood of empty headers count toward the cap.
const HEADER_ENTRY_OVERHEAD: usize = 32;

/// A field of the options, with an absent one told apart from `null`: a missing method is a GET, a
/// `null` one is refused.
#[derive(Debug, Default)]
pub(super) enum Slot {
    #[default]
    Absent,
    Null,
    Text(String),
    /// A number, a boolean, an array or an object.
    Other,
}

#[derive(Debug, Default)]
pub(super) enum Headers {
    #[default]
    Absent,
    /// A header whose value is not a string keeps `None`, refused when admitted. A repeated name
    /// keeps its last value, as a JSON object does.
    Object(BTreeMap<String, Option<String>>),
    NotObject,
    OverCap,
}

#[derive(Debug, Default)]
pub(super) struct Options {
    pub(super) method: Slot,
    pub(super) headers: Headers,
    pub(super) body: Slot,
}

impl Options {
    /// `None` for anything but a JSON object: an array is refused, though serde would read one into
    /// a struct.
    pub(super) fn parse(json: &str) -> Option<Self> {
        serde_json::from_str(json).ok()
    }
}

/// The visits that skip a bool, a number or a sequence, answering `answer`.
macro_rules! skipping_visits {
    ($answer:expr) => {
        fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
            Ok($answer)
        }
        fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
            Ok($answer)
        }
        fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
            Ok($answer)
        }
        fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
            Ok($answer)
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            while seq.next_element::<IgnoredAny>()?.is_some() {}
            Ok($answer)
        }
    };
}

struct SlotVisitor;

impl<'de> Visitor<'de> for SlotVisitor {
    type Value = Slot;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("any JSON value")
    }

    fn visit_str<E>(self, text: &str) -> Result<Slot, E> {
        Ok(Slot::Text(text.to_owned()))
    }

    fn visit_string<E>(self, text: String) -> Result<Slot, E> {
        Ok(Slot::Text(text))
    }

    fn visit_unit<E>(self) -> Result<Slot, E> {
        Ok(Slot::Null)
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Slot, A::Error> {
        while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
        Ok(Slot::Other)
    }

    skipping_visits!(Slot::Other);
}

impl<'de> Deserialize<'de> for Slot {
    fn deserialize<D: Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        de.deserialize_any(SlotVisitor)
    }
}

/// `Some` for a string, `None` for any other value.
struct HeaderValueVisitor;

impl<'de> Visitor<'de> for HeaderValueVisitor {
    type Value = Option<String>;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("any JSON value")
    }

    fn visit_str<E>(self, text: &str) -> Result<Self::Value, E> {
        Ok(Some(text.to_owned()))
    }

    fn visit_string<E>(self, text: String) -> Result<Self::Value, E> {
        Ok(Some(text))
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
        Ok(None)
    }

    skipping_visits!(None);
}

struct HeaderValue(Option<String>);

impl<'de> Deserialize<'de> for HeaderValue {
    fn deserialize<D: Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        de.deserialize_any(HeaderValueVisitor).map(HeaderValue)
    }
}

struct HeadersVisitor;

impl<'de> Visitor<'de> for HeadersVisitor {
    type Value = Headers;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("any JSON value")
    }

    fn visit_str<E>(self, _: &str) -> Result<Headers, E> {
        Ok(Headers::NotObject)
    }

    fn visit_unit<E>(self) -> Result<Headers, E> {
        Ok(Headers::NotObject)
    }

    /// Past the cap the rest is drained, not refused here: an error would read as options that are
    /// not an object.
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Headers, A::Error> {
        let mut headers = BTreeMap::new();
        let mut spent = 0usize;
        while let Some((name, HeaderValue(value))) = map.next_entry::<String, HeaderValue>()? {
            spent += HEADER_ENTRY_OVERHEAD + name.len() + value.as_ref().map_or(0, String::len);
            if spent > MAX_HEADER_BYTES {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                return Ok(Headers::OverCap);
            }
            headers.insert(name, value);
        }
        Ok(Headers::Object(headers))
    }

    skipping_visits!(Headers::NotObject);
}

impl<'de> Deserialize<'de> for Headers {
    fn deserialize<D: Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        de.deserialize_any(HeadersVisitor)
    }
}

struct OptionsVisitor;

impl<'de> Visitor<'de> for OptionsVisitor {
    type Value = Options;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("an object")
    }

    /// A repeated key keeps its last value, as a JSON object does.
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Options, A::Error> {
        let mut options = Options::default();
        while let Some(key) = map.next_key::<String>()? {
            match key.as_str() {
                "method" => options.method = map.next_value()?,
                "headers" => options.headers = map.next_value()?,
                "body" => options.body = map.next_value()?,
                _ => {
                    map.next_value::<IgnoredAny>()?;
                }
            }
        }
        Ok(options)
    }
}

impl<'de> Deserialize<'de> for Options {
    fn deserialize<D: Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        de.deserialize_map(OptionsVisitor)
    }
}
