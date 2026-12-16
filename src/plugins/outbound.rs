//! A plugin's outbound request, admitted once: every route (`plugin.fetch`, `tidal.fetch`, a native
//! plugin's `net.fetch`) builds the same [`OutboundRequest`] from what the plugin sent, or refuses.
//!
//! Nothing is guessed. A verb outside the seven, a header value that is not a string, a body on a
//! GET or HEAD: each is a refusal, never a fallback to GET or a dropped field.

use base64::Engine;
use reqwest::header::{HeaderName, HeaderValue};
use serde_json::Value;

use crate::state::ReadFault;
use crate::ui::hosts::{EgressRefusal, PermittedUrl};
use crate::util::byte_cap::OverCap;

mod options;

use options::{Headers, Options, Slot};

/// The verbs a plugin may send, matched without regard to ASCII case and without trimming.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FetchMethod {
    Delete,
    Get,
    Head,
    Options,
    Patch,
    Post,
    Put,
}

impl FetchMethod {
    const ALL: [Self; 7] = [
        Self::Delete,
        Self::Get,
        Self::Head,
        Self::Options,
        Self::Patch,
        Self::Post,
        Self::Put,
    ];

    fn parse(raw: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|method| method.as_str().eq_ignore_ascii_case(raw))
    }

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Delete => "DELETE",
            Self::Get => "GET",
            Self::Head => "HEAD",
            Self::Options => "OPTIONS",
            Self::Patch => "PATCH",
            Self::Post => "POST",
            Self::Put => "PUT",
        }
    }

    fn to_reqwest(self) -> reqwest::Method {
        match self {
            Self::Delete => reqwest::Method::DELETE,
            Self::Get => reqwest::Method::GET,
            Self::Head => reqwest::Method::HEAD,
            Self::Options => reqwest::Method::OPTIONS,
            Self::Patch => reqwest::Method::PATCH,
            Self::Post => reqwest::Method::POST,
            Self::Put => reqwest::Method::PUT,
        }
    }
}

/// An empty string is a body: `fetch(url, { body: '' })` sends one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FetchBody {
    Absent,
    Present(Vec<u8>),
}

/// What makes a request's shape unsendable, past its URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ShapeError {
    /// The options are not an object, or a field has the wrong type.
    Options(&'static str),
    /// Outside the seven verbs, kept escaped and cut to 16 characters.
    Method(String),
    BodyOnGetOrHead,
    HeaderName,
    HeaderValue,
    /// `Content-Length` or `Transfer-Encoding`: the framing is reqwest's to write.
    FramingHeader,
    /// Over the cap, or not base64.
    Body(&'static str),
}

/// Why a plugin request was refused before anything was sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Refusal {
    Url(EgressRefusal),
    Shape(ShapeError),
}

impl Refusal {
    pub(crate) fn status(&self) -> u16 {
        match self {
            Self::Url(_) => 403,
            Self::Shape(_) => 400,
        }
    }
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Url(refusal) => refusal.fmt(f),
            Self::Shape(ShapeError::Options(what)) => {
                write!(f, "the request options are malformed: {what}")
            }
            Self::Shape(ShapeError::Method(method)) => {
                write!(f, "the method {method} is not allowed")
            }
            Self::Shape(ShapeError::BodyOnGetOrHead) => {
                f.write_str("a GET or HEAD request carries no body")
            }
            Self::Shape(ShapeError::HeaderName) => f.write_str("a header name is not valid"),
            Self::Shape(ShapeError::HeaderValue) => {
                f.write_str("a header value is not a valid string")
            }
            Self::Shape(ShapeError::FramingHeader) => {
                f.write_str("Content-Length and Transfer-Encoding are not the plugin's to set")
            }
            Self::Shape(ShapeError::Body(what)) => write!(f, "the request body {what}"),
        }
    }
}

/// Max request body a plugin may send: a `plugin.fetch` string by its length before the copy, a
/// native plugin's base64 by its decoded length.
pub(crate) const MAX_BODY_BYTES: usize = 25 * 1024 * 1024;

/// A base64 body longer than this is refused before the decode allocates.
const MAX_BODY_B64: usize = MAX_BODY_BYTES.div_ceil(3) * 4;

/// The longest message read from a page or a plugin's process: a body at its cap in base64, as a
/// native fetch carries it, plus 1 MiB for the rest. A longer message is refused unparsed, even a
/// page fetch whose body is only long once escaped; its JSON tree would cost many times its text.
pub(crate) const MAX_MESSAGE_BYTES: usize = MAX_BODY_B64 + (1 << 20);

/// The most header lines a request may carry, a repeated name counted once per line: the default of
/// hyper (`DEFAULT_MAX_HEADERS`) and Apache (`LimitRequestFields`). Past 24,576 names, reqwest's
/// `HeaderMap` panics, and the plugin's promise never settles.
const MAX_HEADER_LINES: usize = 100;

/// A string field as the plugin sent it.
#[derive(Debug, Clone, Copy)]
enum Text<'a> {
    Missing,
    Str(&'a str),
    /// `null` or any other JSON value.
    NotStr,
}

/// A request a plugin may send: its URL judged, its shape whole.
#[derive(Debug)]
pub(crate) struct OutboundRequest {
    url: PermittedUrl,
    method: FetchMethod,
    headers: Vec<(HeaderName, HeaderValue)>,
    body: FetchBody,
}

impl OutboundRequest {
    /// From `plugin.fetch`, `tidal.fetch` and `auth_fetch`: options as `{method, headers, body}`,
    /// headers as an object. A missing method is a GET; a `null` one is refused.
    pub(crate) fn from_object(url: &str, opts_json: &str) -> Result<Self, Refusal> {
        let Some(Options {
            method,
            headers,
            body,
        }) = Options::parse(opts_json)
        else {
            return admit(url, &[], || Err(ShapeError::Options("not a JSON object")));
        };
        let named: Vec<(&str, Option<&str>)> = match &headers {
            Headers::Object(map) => map
                .iter()
                .map(|(name, value)| (name.as_str(), value.as_deref()))
                .collect(),
            _ => Vec::new(),
        };
        admit(url, &named, || {
            match headers {
                Headers::Absent | Headers::Object(_) => {}
                Headers::NotObject => return Err(ShapeError::Options("headers is not an object")),
                Headers::OverCap => return Err(ShapeError::Options("headers exceed the limit")),
            }
            let body = match body {
                Slot::Absent | Slot::Null => FetchBody::Absent,
                Slot::Text(text) => {
                    if text.len() > MAX_BODY_BYTES {
                        return Err(ShapeError::Body("exceeds the limit"));
                    }
                    FetchBody::Present(text.into_bytes())
                }
                Slot::Other => return Err(ShapeError::Options("body is not a string")),
            };
            let method = match &method {
                Slot::Absent => Text::Missing,
                Slot::Text(raw) => Text::Str(raw),
                Slot::Null | Slot::Other => Text::NotStr,
            };
            Ok((method, body))
        })
    }

    /// From a native plugin's `net.fetch` line: headers as `[name, value]` pairs, the body base64.
    pub(crate) fn from_pairs(req: &Value) -> Result<Self, Refusal> {
        let url = match req.get("url") {
            Some(Value::String(url)) => url.as_str(),
            _ => "",
        };
        let pairs: Vec<(&str, Option<&str>)> = match req.get("headers") {
            Some(Value::Array(pairs)) => pairs
                .iter()
                .filter_map(|pair| match pair.as_array()?.as_slice() {
                    [Value::String(name), value] => Some((name.as_str(), value.as_str())),
                    _ => None,
                })
                .collect(),
            _ => Vec::new(),
        };
        admit(url, &pairs, || {
            let well_formed = match req.get("headers") {
                None | Some(Value::Null) => true,
                Some(Value::Array(all)) => all.len() == pairs.len(),
                Some(_) => false,
            };
            if !well_formed {
                return Err(ShapeError::Options("headers are not [name, value] pairs"));
            }
            let body = match req.get("body") {
                None | Some(Value::Null) => FetchBody::Absent,
                Some(Value::String(b64)) => {
                    // The encoded length lets through two bytes past the cap, which the
                    // decoded length then refuses.
                    if b64.len() > MAX_BODY_B64 {
                        return Err(ShapeError::Body("exceeds the limit"));
                    }
                    let bytes = base64::engine::general_purpose::STANDARD
                        .decode(b64)
                        .map_err(|_| ShapeError::Body("is not base64"))?;
                    if bytes.len() > MAX_BODY_BYTES {
                        return Err(ShapeError::Body("exceeds the limit"));
                    }
                    FetchBody::Present(bytes)
                }
                Some(_) => return Err(ShapeError::Options("body is not a string")),
            };
            let method = match req.get("method") {
                None => Text::Missing,
                Some(Value::String(raw)) => Text::Str(raw),
                Some(_) => Text::NotStr,
            };
            Ok((method, body))
        })
    }

    pub(crate) fn url(&self) -> &url::Url {
        self.url.as_url()
    }

    pub(crate) fn method(&self) -> FetchMethod {
        self.method
    }

    pub(crate) fn has_header(&self, name: &str) -> bool {
        self.headers
            .iter()
            .any(|(n, _)| n.as_str().eq_ignore_ascii_case(name))
    }

    /// The request on `client`, every field as admitted.
    pub(crate) fn build(self, client: &reqwest::Client) -> reqwest::RequestBuilder {
        let mut builder = client.request(self.method.to_reqwest(), self.url.into_url());
        for (name, value) in self.headers {
            builder = builder.header(name, value);
        }
        match self.body {
            FetchBody::Present(bytes) => builder.body(bytes),
            FetchBody::Absent => builder,
        }
    }
}

/// The one admission. The URL is judged first, with a forged `Host` counted as a URL refusal: it
/// names a destination. The shape follows; `rest` reads the method field and the body.
/// A header value that is not a string arrives as `None`.
fn admit<'t>(
    url: &str,
    headers: &[(&str, Option<&str>)],
    rest: impl FnOnce() -> Result<(Text<'t>, FetchBody), ShapeError>,
) -> Result<OutboundRequest, Refusal> {
    let parsed = url::Url::parse(url).map_err(|_| Refusal::Url(EgressRefusal::Unparseable))?;
    if !matches!(parsed.scheme(), "https" | "http") {
        return Err(Refusal::Url(EgressRefusal::NotHttp));
    }
    let url = PermittedUrl::new(parsed).map_err(Refusal::Url)?;
    if headers
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case("host"))
    {
        return Err(Refusal::Url(EgressRefusal::ForgedHostHeader));
    }
    if headers.len() > MAX_HEADER_LINES {
        return Err(Refusal::Shape(ShapeError::Options("too many headers")));
    }

    let (method, body) = rest().map_err(Refusal::Shape)?;
    let method = match method {
        Text::Missing => FetchMethod::Get,
        Text::Str(raw) => FetchMethod::parse(raw).ok_or_else(|| {
            Refusal::Shape(ShapeError::Method(raw.escape_default().take(16).collect()))
        })?,
        Text::NotStr => {
            return Err(Refusal::Shape(ShapeError::Options(
                "method is not a string",
            )));
        }
    };

    let mut admitted = Vec::with_capacity(headers.len());
    for (name, value) in headers {
        let name = HeaderName::from_bytes(name.as_bytes())
            .map_err(|_| Refusal::Shape(ShapeError::HeaderName))?;
        if name == reqwest::header::CONTENT_LENGTH || name == reqwest::header::TRANSFER_ENCODING {
            return Err(Refusal::Shape(ShapeError::FramingHeader));
        }
        let value = value
            .and_then(|text| HeaderValue::from_str(text).ok())
            .ok_or(Refusal::Shape(ShapeError::HeaderValue))?;
        admitted.push((name, value));
    }

    if matches!(method, FetchMethod::Get | FetchMethod::Head) && body != FetchBody::Absent {
        return Err(Refusal::Shape(ShapeError::BodyOnGetOrHead));
    }
    Ok(OutboundRequest {
        url,
        method,
        headers: admitted,
        body,
    })
}

/// Why a plugin request that was sent did not come back.
#[derive(Debug)]
pub(crate) enum PluginFetchError {
    /// A redirect reached a host no plugin request may reach.
    Refused(EgressRefusal),
    /// The response passed its cap.
    TooLarge(OverCap),
    /// The request outlived its time, the body's read included.
    TimedOut,
    Transport(String),
    Body(String),
}

impl PluginFetchError {
    /// A refused redirect is told by the error's chain, never by its text.
    pub(crate) fn of_send(e: reqwest::Error) -> Self {
        let mut source: Option<&(dyn std::error::Error + 'static)> = Some(&e);
        while let Some(cause) = source {
            if cause.is::<crate::util::Refused>() {
                return Self::Refused(EgressRefusal::RedirectedToRefused);
            }
            source = cause.source();
        }
        if e.is_timeout() {
            return Self::TimedOut;
        }
        Self::Transport(crate::util::network_error_text(e))
    }

    pub(crate) fn of_read(fault: ReadFault) -> Self {
        match fault {
            ReadFault::Over(cap) => Self::TooLarge(cap),
            ReadFault::Transport(e) if e.is_timeout() => Self::TimedOut,
            ReadFault::Transport(e) => Self::Body(crate::util::network_error_text(e)),
        }
    }
}

impl std::fmt::Display for PluginFetchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Refused(refusal) => write!(f, "refused: {refusal}"),
            Self::TooLarge(cap) => write!(f, "refused: the response {cap}"),
            Self::TimedOut => f.write_str("failed: the source did not finish in time"),
            Self::Transport(text) => write!(f, "failed: {text}"),
            Self::Body(text) => write!(f, "body read failed: {text}"),
        }
    }
}

#[cfg(test)]
#[path = "../../tests/unit/plugins/outbound.rs"]
mod tests;
