//! HTTP layer for the queue subsystem.
//!
//! Functions here are stateless: they take the `ConnectHttp` client and the relevant `ServerInfo`
//! and return a `Result`, never touching `QueueState`, which the façade (`QueueManager`) owns.
//! No token is refreshed here: a 401 waits for the controller's next server info.

use crate::connect::consts;
use crate::connect::types::ServerInfo;
use crate::ui::hosts::HostShape;

use super::QueueError;

/// Build an `Authorization` header value from a `ServerInfo`. Prefers an
/// already-formatted `header_auth`; otherwise falls back to
/// `"Bearer {oauth_parameters.access_token}"`. Handles both the top-level
/// `auth_info` and the nested `oauth_server_info.auth_info`.
pub(super) fn resolve_auth_header(server: &ServerInfo) -> String {
    if let Some(ref ai) = server.auth_info {
        if let Some(ref ha) = ai.header_auth {
            return ha.clone();
        }
        if let Some(ref params) = ai.oauth_parameters {
            return format!("Bearer {}", params.access_token);
        }
        if let Some(ref oauth_server) = ai.oauth_server_info {
            if let Some(ref ha) = oauth_server.auth_info.header_auth {
                return ha.clone();
            }
            if let Some(ref params) = oauth_server.auth_info.oauth_parameters {
                return format!("Bearer {}", params.access_token);
            }
        }
    }
    String::new()
}

/// What the receiver sends to a phone-supplied server: a refresh to the token root, every queue and
/// content request to a service root. Each kind has its own client and its own hosts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RootKind {
    Token,
    Service,
}

/// A server URL a phone handed the receiver, admitted for one [`RootKind`]: https, no userinfo,
/// query or fragment, on a host of that kind. A port is admitted. The receiver attaches its token
/// to whatever it sends here: a host it does not trust never becomes a root.
#[derive(Debug, Clone)]
pub(crate) struct ConnectRoot {
    url: url::Url,
    kind: RootKind,
}

/// Why a phone's server URL is no root, logged beside the host: that pair is what adding a real
/// phone's host to the lists takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RootFault {
    Unparseable,
    NotHttps,
    Userinfo,
    Query,
    Fragment,
    /// No host of the root's kind.
    Host,
}

impl From<RootFault> for QueueError {
    fn from(_: RootFault) -> Self {
        Self::UntrustedServer
    }
}

impl ConnectRoot {
    pub(crate) fn admit(raw: &str, kind: RootKind) -> Result<Self, RootFault> {
        let url = url::Url::parse(raw).map_err(|_| RootFault::Unparseable)?;
        let host_of_kind = match kind {
            RootKind::Token => crate::state::is_token_host,
            RootKind::Service => crate::state::is_service_host,
        };
        let fault = if url.scheme() != "https" {
            Some(RootFault::NotHttps)
        } else if !url.username().is_empty() || url.password().is_some() {
            Some(RootFault::Userinfo)
        } else if url.query().is_some() {
            Some(RootFault::Query)
        } else if url.fragment().is_some() {
            Some(RootFault::Fragment)
        } else if !matches!(HostShape::of(&url), HostShape::Name(name) if host_of_kind(name)) {
            Some(RootFault::Host)
        } else {
            None
        };
        match fault {
            Some(fault) => Err(fault),
            None => Ok(Self { url, kind }),
        }
    }

    /// [`Self::admit`] at a call site: a refusal is logged ungated with the host alone, never the
    /// URL, whose query or userinfo a phone could fill. The phone hears a fixed refusal.
    pub(super) fn admit_logged(raw: &str, kind: RootKind) -> Result<Self, QueueError> {
        Self::admit(raw, kind).map_err(|fault| {
            crate::verr!(
                "[connect::queue] {kind:?} server refused ({fault:?}), host {}",
                crate::util::refused_host(raw)
            );
            QueueError::from(fault)
        })
    }

    /// The root with `segments` appended, each its own path segment whatever it holds, and `query`
    /// set. An id names one resource: a segment that is empty, blank, `.` or `..` is refused, and
    /// the built path must hold exactly the root's segments plus these, each reading back as given.
    pub(super) fn url(
        &self,
        segments: &[&str],
        query: &[(&str, &str)],
    ) -> Result<RootedUrl, QueueError> {
        if let Some(index) = segments.iter().position(|s| {
            let core = s.trim_matches(|c: char| c.is_ascii_whitespace() || c.is_ascii_control());
            matches!(core, "" | "." | "..")
        }) {
            return Err(QueueError::RefusedSegment(index));
        }
        let root: Vec<String> = self
            .url
            .path_segments()
            .into_iter()
            .flatten()
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect();
        let mut url = self.url.clone();
        url.path_segments_mut()
            .map_err(|()| QueueError::UntrustedServer)?
            .clear()
            .extend(&root)
            .extend(segments);
        if !query.is_empty() {
            url.query_pairs_mut().extend_pairs(query);
        }

        let built: Vec<&str> = url.path_segments().into_iter().flatten().collect();
        if built.len() != root.len() + segments.len() {
            return Err(QueueError::RefusedSegment(0));
        }
        for (index, (got, given)) in built[root.len()..].iter().zip(segments).enumerate() {
            if percent_encoding::percent_decode_str(got)
                .decode_utf8()
                .ok()
                .as_deref()
                != Some(given)
            {
                return Err(QueueError::RefusedSegment(index));
            }
        }
        Ok(RootedUrl {
            url,
            kind: self.kind,
        })
    }
}

/// A URL built from a [`ConnectRoot`], carrying the kind that picks its client.
#[derive(Debug, Clone)]
pub(super) struct RootedUrl {
    pub(super) url: url::Url,
    kind: RootKind,
}

/// The receiver's client, built once: a client per request cost a TLS handshake each.
#[derive(Clone)]
pub(crate) struct ConnectHttp {
    service: reqwest::Client,
}

impl ConnectHttp {
    pub(crate) fn production() -> Self {
        Self {
            service: crate::state::SERVICE_CLIENT.clone(),
        }
    }

    #[cfg(test)]
    pub(crate) fn new(service: reqwest::Client) -> Self {
        Self { service }
    }

    pub(super) fn get(&self, target: &RootedUrl) -> reqwest::RequestBuilder {
        self.client(target.kind).get(target.url.clone())
    }

    fn put(&self, target: &RootedUrl) -> reqwest::RequestBuilder {
        self.client(target.kind).put(target.url.clone())
    fn client(&self, kind: RootKind) -> &reqwest::Client {
        match kind {
            RootKind::Token => &self.auth,
            RootKind::Service => &self.service,
        }
    }
}

/// A refused redirect hop is told by the error's chain, never by its text.
pub(super) fn send_error(e: reqwest::Error) -> QueueError {
    let mut source: Option<&(dyn std::error::Error + 'static)> = Some(&e);
    while let Some(cause) = source {
        if cause.is::<crate::util::Refused>() {
            return QueueError::RedirectRefused;
        }
        source = cause.source();
    }
    QueueError::Network(e.to_string())
}

/// GET a JSON resource on the queue server, using the server's auth header.
pub(super) async fn get_with_auth(
    http: &ConnectHttp,
    queue_server: Option<&ServerInfo>,
    target: &RootedUrl,
) -> Result<serde_json::Value, QueueError> {
    let server = queue_server.ok_or(QueueError::NoServer)?;
    let auth_header = resolve_auth_header(server);

    let response = http
        .get(target)
        .header("Authorization", &auth_header)
        .timeout(std::time::Duration::from_secs(consts::HTTP_TIMEOUT_SECS))
        .send()
        .await
        .map_err(send_error)?;

    let status = response.status();
    if status.as_u16() == 401 {
        // TIDAL's receiver hands the controller the 401's body, whose `subStatus` is what makes
        // TIDAL's controller fetch a fresh token and send it back. A body lost in transit leaves
        // the 401 a 401.
        let body = response.text().await.unwrap_or_default();
        return Err(QueueError::TokenExpired { body });
    }
    if !status.is_success() {
        return Err(QueueError::HttpStatus(status.as_u16()));
    }

    response
        .json::<serde_json::Value>()
        .await
        .map_err(|e| QueueError::InvalidResponse(e.to_string()))
}

/// What the queue server made of a PUT, sorted as TIDAL's receiver sorts it
/// (`QueueWindowLoader::onReceived`).
#[derive(Debug, PartialEq, Eq)]
pub(super) enum PutReply {
    /// 200 or 204.
    Applied,
    /// 401: the change waits for the controller's next token.
    TokenExpired { body: String },
    /// 400, 404 or 500: the change is given up and the queue dropped.
    Refused { status: u16, body: String },
    /// Any other status, which TIDAL's receiver leaves unanswered.
    Unhandled { status: u16 },
}

impl PutReply {
    pub(super) fn sort(status: u16, body: String) -> Self {
        match status {
            200 | 204 => Self::Applied,
            401 => Self::TokenExpired { body },
            400 | 404 | 500 => Self::Refused { status, body },
            _ => Self::Unhandled { status },
        }
    }
}

/// PUT a JSON body to the queue server, as TIDAL's receiver changes a queue's
/// shuffle or repeat mode.
pub(super) async fn put_with_auth(
    http: &ConnectHttp,
    queue_server: Option<&ServerInfo>,
    target: &RootedUrl,
    body: &serde_json::Value,
) -> Result<PutReply, QueueError> {
    let server = queue_server.ok_or(QueueError::NoServer)?;
    let auth_header = resolve_auth_header(server);

    let response = http
        .put(target)
        .header("Authorization", &auth_header)
        .json(body)
        .timeout(std::time::Duration::from_secs(consts::HTTP_TIMEOUT_SECS))
        .send()
        .await
        .map_err(send_error)?;
    let status = response.status().as_u16();
    let body = response
        .text()
        .await
        .map_err(|e| QueueError::Network(e.to_string()))?;
    Ok(PutReply::sort(status, body))
}

#[cfg(test)]
#[path = "../../../../tests/unit/connect/receiver/queue/http.rs"]
mod tests;
