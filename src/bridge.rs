use serde::Serialize;

#[derive(Serialize, Debug)]
pub(crate) struct PlayerBridgeEvent {
    pub t: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub seq: Option<u32>,
    pub v: serde_json::Value,
    /// Set on a state event while a TIDAL Connect controller owns the player. Such a state
    /// belongs to a track the renderer's queue never chose, and the queue must not act on it.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub cast: bool,
    /// Set on a duration event: the track the length was measured on. The renderer holds a stream per
    /// media element and answers an element only with the length of the track it holds. A time or a
    /// state event carries the load generation instead, and follows the duration that opened its load.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub product: Option<String>,
}

impl PlayerBridgeEvent {
    pub fn time(value: f64, seq: u32) -> Self {
        Self {
            t: "time",
            seq: Some(seq),
            v: serde_json::json!(value),
            cast: false,
            product: None,
        }
    }

    /// Where a load opens: the renderer shows it and keeps it from the SDK (`StartPosition`).
    pub fn start_time(value: f64, seq: u32) -> Self {
        Self {
            t: "starttime",
            seq: Some(seq),
            v: serde_json::json!(value),
            cast: false,
            product: None,
        }
    }

    /// `product` is the track the length was measured on, `None` when the load carried no id.
    pub fn duration(value: f64, seq: u32, product: Option<String>) -> Self {
        Self {
            t: "duration",
            seq: Some(seq),
            v: serde_json::json!(value),
            cast: false,
            product,
        }
    }

    /// The length of the track Rust still holds, which the renderer keeps from the SDK
    /// (`HeldDuration`).
    pub fn held_duration(value: f64, seq: u32, product: Option<String>) -> Self {
        Self {
            t: "heldduration",
            ..Self::duration(value, seq, product)
        }
    }

    /// `owner` is whoever held the player when the player thread emitted the state, which is
    /// what the renderer's queue has to know before acting on it.
    pub fn state(value: &'static str, seq: u32, owner: crate::player::LoadOrigin) -> Self {
        Self {
            t: "state",
            seq: Some(seq),
            v: serde_json::json!(value),
            cast: owner == crate::player::LoadOrigin::Connect,
            product: None,
        }
    }

    /// The answer to a load refused while a TIDAL Connect controller owns the player. The renderer
    /// settles the SDK's pending load: a listener's pick as a refusal (the undecodable-profile
    /// branch's), a load TIDAL made on its own or the reload behind a listener's Next/Previous,
    /// quietly.
    ///
    /// `load` names the load answered, and the renderer settles only the load an answer names: a
    /// late answer cannot refuse a newer load. `None` for a self-load, which the SDK does not
    /// wait on.
    pub fn cast_owns_player(load: Option<u64>) -> Self {
        Self {
            t: "mediacastowned",
            seq: None,
            v: load.map_or(
                serde_json::Value::Null,
                |id| serde_json::json!({ "load": id }),
            ),
            cast: false,
            product: None,
        }
    }

    /// The answer to a load of the SDK's that the TIDAL Connect controller's queue plays: a
    /// listener's pick it now plays, or the track it was already playing. The renderer settles
    /// the SDK's pending load as one that ran, with no refusal.
    ///
    /// `position` is where the cast stands in that track, in seconds: the SDK's load starts at 0,
    /// and a paused cast sends no tick to correct it. `None` for a pick, which has yet to load.
    pub fn cast_routed(load: u64, position: Option<f64>) -> Self {
        Self {
            t: "mediacastrouted",
            seq: None,
            v: serde_json::json!({ "load": load, "position": position }),
            cast: false,
            product: None,
        }
    }

    /// The page reloads its current track if it loaded that track itself.
    pub fn play_unanswered() -> Self {
        Self {
            t: "playunanswered",
            seq: None,
            cast: false,
            product: None,
            v: serde_json::Value::Null,
        }
    }

    pub fn devices(value: serde_json::Value) -> Self {
        Self {
            t: "devices",
            seq: None,
            cast: false,
            product: None,
            v: value,
        }
    }

    pub fn device_error(event_name: &'static str) -> Self {
        Self {
            t: event_name,
            seq: None,
            cast: false,
            product: None,
            v: serde_json::Value::Null,
        }
    }

    pub fn media_format(
        codec: &'static str,
        sample_rate: u32,
        output_sample_rate: u32,
        bit_depth: Option<u32>,
        channels: u16,
        bytes: u64,
    ) -> Self {
        Self {
            t: "mediaformat",
            seq: None,
            cast: false,
            product: None,
            v: serde_json::json!({
                "codec": codec,
                "sampleRate": sample_rate,
                "outputSampleRate": output_sample_rate,
                "bitDepth": bit_depth,
                "channels": channels,
                "bytes": bytes,
            }),
        }
    }

    pub fn version(v: &str) -> Self {
        Self {
            t: "version",
            seq: None,
            cast: false,
            product: None,
            v: serde_json::json!(v),
        }
    }

    /// `product_id` is the track whose load failed. It rides along only while this host owns the
    /// player: the renderer refuses a track it loaded itself on that name, and a load a
    /// controller made is the receiver's to report. `cause` is the device event name the
    /// failure followed, for the renderer to word its refusal after.
    pub fn media_error(
        error: &str,
        code: &str,
        product_id: Option<&str>,
        cause: Option<&str>,
        owner: crate::player::LoadOrigin,
    ) -> Self {
        let mut v = serde_json::json!({ "error": error, "errorCode": code });
        if let Some(id) = product_id.filter(|_| owner == crate::player::LoadOrigin::Local) {
            v["productId"] = serde_json::json!(id);
        }
        if let Some(cause) = cause {
            v["cause"] = serde_json::json!(cause);
        }
        Self {
            t: "mediaerror",
            seq: None,
            cast: false,
            product: None,
            v,
        }
    }

    /// Not a passthrough event. With `announced` the load's length reached the page and the SDK's
    /// load() resolved: the renderer hands it the loss (`mediamaxconnectionsreached`). A load still
    /// pending, a self-load or a cast's track take the renderer's own refusal instead.
    pub fn network_lost(owner: crate::player::LoadOrigin, announced: bool) -> Self {
        Self {
            t: "medianetworklost",
            seq: None,
            cast: owner == crate::player::LoadOrigin::Connect,
            product: None,
            v: serde_json::json!({ "announced": announced }),
        }
    }

    /// Not a passthrough event: the renderer's grey notice for a lost or recovered connection.
    pub fn network_link(online: bool, notice: bool) -> Self {
        Self {
            t: "medianetworklink",
            seq: None,
            cast: false,
            product: None,
            v: serde_json::json!({ "online": online, "notice": notice }),
        }
    }

    /// The OS mixer moved the level: the whole report, whose count the page's later levels
    /// must carry. `seq` stays the load generation's slot, which this event has none of.
    pub fn volume(report: &crate::player::LevelReport) -> Self {
        Self {
            t: "volume",
            seq: None,
            cast: false,
            product: None,
            v: serde_json::to_value(report).unwrap_or_default(),
        }
    }
}

#[cfg(test)]
#[path = "../tests/unit/bridge.rs"]
mod tests;
