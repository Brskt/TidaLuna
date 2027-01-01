//! A request of the page to Rust, and the callback that answers it.

use serde::Deserialize;
use std::sync::{Arc, Mutex};

pub(crate) type IpcCallback = Arc<Mutex<dyn cef::wrapper::message_router::BrowserSideCallback>>;

/// A query whose work runs off the UI thread: its answer, and the token the page's cancel
/// fires. A read stops at once; a request that may write stops only while it waits for a permit.
pub(crate) struct PendingQuery {
    pub(crate) callback: IpcCallback,
    pub(crate) cancel: tokio_util::sync::CancellationToken,
}

#[derive(Deserialize, Debug)]
pub(crate) struct IpcMessage {
    pub(crate) channel: String,
    #[serde(default)]
    pub(crate) args: Vec<serde_json::Value>,
    #[serde(default)]
    pub(crate) id: Option<String>,
    /// Caller capability, resolved to a `Caller` at ingress. A reserved envelope field, not a
    /// positional argument: `arg(i)` indices stay correct; absent rather than a parse failure for
    /// unattributed callers. Omitted from `Display` below on purpose. It must not reach the log.
    #[serde(default)]
    pub(crate) cap: Option<String>,
    /// Bytes of the request as it arrived: what a queue holding the message is charged.
    #[serde(skip)]
    pub(crate) raw_len: usize,
}

impl std::fmt::Display for IpcMessage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "IpcMessage {{ channel: {:?}, args: [", self.channel)?;
        for (i, arg) in self.args.iter().enumerate() {
            if i > 0 {
                write!(f, ", ")?;
            }
            let s = arg.to_string();
            if s.len() > 200 {
                write!(
                    f,
                    "{}...({} chars)",
                    crate::util::truncate_str(&s, 200),
                    s.len()
                )?;
            } else {
                write!(f, "{s}")?;
            }
        }
        write!(f, "]")?;
        if let Some(id) = &self.id {
            write!(f, ", id: {id:?}")?;
        }
        write!(f, " }}")
    }
}

impl IpcMessage {
    /// Parses a renderer `cefQuery` request, recording its length in `raw_len`.
    pub(crate) fn parse(raw: &str) -> serde_json::Result<Self> {
        let mut msg: Self = serde_json::from_str(raw)?;
        msg.raw_len = raw.len();
        Ok(msg)
    }

    pub(crate) fn arg(&self, index: usize) -> &str {
        self.args.get(index).and_then(|v| v.as_str()).unwrap_or("")
    }

    /// A screen coordinate, rounded: the page measures in CSS pixels, which can be fractional.
    /// `None` for an absent or non-numeric argument, or one outside `i32`.
    pub(crate) fn pixel_arg(&self, index: usize) -> Option<i32> {
        let px = self.args.get(index)?.as_f64()?.round();
        // `as` would saturate an out-of-range value into a point nobody asked for.
        (f64::from(i32::MIN)..=f64::from(i32::MAX))
            .contains(&px)
            .then_some(px as i32)
    }
}
