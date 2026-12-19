use crate::errors::client_request_id;
use crate::usage::Tracker;
use axum::response::Response;
use ciallopa_upstream::WsMessage;

/// Both legs are tungstenite streams; raw frames are never relayed.
pub(super) type Message = WsMessage;

pub(super) fn to_up(m: Message) -> Option<WsMessage> {
    match m {
        WsMessage::Frame(_) => None,
        m => Some(m),
    }
}

/// Refuse the message with retryable 503; keep WS open without starting a turn.
pub(super) fn busy_frame() -> Message {
    let secs = crate::admission::BUSY_RETRY_AFTER_SECS;
    Message::text(
        serde_json::json!({
            "type": "error",
            "status": 503,
            "error": {"type": ciallopa_core::catalog::ErrorCode::GatewayBusy.as_str(), "message": "Gateway is busy; retry shortly."},
            "headers": {
                "retry-after": secs.to_string(),
                "retry-after-ms": (secs.saturating_mul(1000)).to_string(),
            },
        })
        .to_string(),
    )
}

/// A local error response (e.g. every account cooling down for the turn's model) as the
/// upstream-style wrapped error event, same shape as [`busy_frame`]. Records it on `turn`.
pub(super) async fn error_event(resp: Response, turn: Option<Tracker>) -> Message {
    let (parts, body) = resp.into_parts();
    let b = axum::body::to_bytes(body, 1 << 20)
        .await
        .unwrap_or_default();
    let record_id = turn.as_ref().map(Tracker::record_id);
    if let Some(mut t) = turn {
        t.record_response(&parts, &b);
    }
    let error = serde_json::from_slice::<serde_json::Value>(&b)
        .ok()
        .and_then(|v| v.get("error").cloned())
        .unwrap_or_else(
            || serde_json::json!({"type": "unavailable", "message": "Service unavailable."}),
        );
    let mut headers = serde_json::Map::new();
    if let Some(id) = &record_id {
        headers.insert("x-request-id".into(), client_request_id(id).into());
    }
    for k in ["retry-after", "retry-after-ms"] {
        if let Some(v) = parts.headers.get(k).and_then(|v| v.to_str().ok()) {
            headers.insert(k.to_string(), v.into());
        }
    }
    let mut ev =
        serde_json::json!({"type": "error", "status": parts.status.as_u16(), "error": error});
    if !headers.is_empty() {
        ev["headers"] = serde_json::Value::Object(headers);
    }
    Message::text(ev.to_string())
}

/// Put the turn's gateway ID in the top-level `headers` of a `type:error` frame, where Codex
/// reads it like an HTTP header; other headers stay, an upstream `x-request-id` is renamed.
/// `None` when the frame is not a JSON object error frame (forward it unchanged).
pub(super) fn stamp_error_frame(text: &str, record_id: &str) -> Option<String> {
    let mut frame = serde_json::from_str::<serde_json::Value>(text).ok()?;
    let object = frame.as_object_mut()?;
    if object.get("type")?.as_str()? != "error" {
        return None;
    }
    let headers = object
        .entry("headers")
        .or_insert_with(|| serde_json::json!({}))
        .as_object_mut()?;
    if let Some(upstream) = headers.remove("x-request-id") {
        headers.insert("x-upstream-request-id".into(), upstream);
    }
    headers.insert("x-request-id".into(), client_request_id(record_id).into());
    Some(frame.to_string())
}

/// Read replay/usage fields without materializing large input/tool payloads.
#[derive(serde::Deserialize)]
pub(super) struct Head {
    #[serde(rename = "type")]
    ty: Option<serde_json::Value>,
    previous_response_id: Option<serde_json::Value>,
    generate: Option<serde_json::Value>,
    service_tier: Option<serde_json::Value>,
    client_metadata: Option<serde_json::Value>,
    model: Option<serde_json::Value>,
    reasoning: Option<serde_json::Value>,
}

impl Head {
    pub(super) fn parse(text: &str) -> Option<Head> {
        serde_json::from_str(text).ok()
    }

    pub(super) fn starts_turn(&self) -> bool {
        matches!(
            self.ty.as_ref().and_then(|t| t.as_str()),
            Some("response.create" | "response.append")
        )
    }

    pub(super) fn replayable(&self) -> bool {
        self.ty.as_ref().and_then(|t| t.as_str()) == Some("response.create")
            && self
                .previous_response_id
                .as_ref()
                .and_then(|p| p.as_str())
                .is_none_or(|p| p.trim().is_empty())
    }

    /// Scope the original full create independently for each send, including redials.
    pub(super) fn scope_turn_state(
        &self,
        text: &mut tungstenite::Utf8Bytes,
        account: &str,
        switched: bool,
    ) -> Result<(), ()> {
        let Some(state) = self
            .client_metadata
            .as_ref()
            .and_then(|m| m.get(crate::turn_state::HEADER))
        else {
            return Ok(());
        };
        if self.replayable()
            && !crate::turn_state::keep(state.as_str().unwrap_or_default(), account, switched)
        {
            *text = crate::turn_state::without_body_state(text)
                .ok_or(())?
                .into();
        }
        Ok(())
    }

    pub(super) fn is_prewarm(&self) -> bool {
        self.generate.as_ref().and_then(|v| v.as_bool()) == Some(false)
    }

    pub(super) fn model(&self) -> Option<&str> {
        self.model.as_ref()?.as_str()
    }

    pub(super) fn tier(&self) -> Option<&str> {
        self.service_tier.as_ref()?.as_str()
    }

    pub(super) fn record(&self, tracker: &mut Tracker) {
        tracker.meta_fields(
            self.model(),
            self.reasoning
                .as_ref()
                .and_then(|r| r.get("effort")?.as_str()),
            self.tier(),
            self.client_metadata.as_ref(),
        );
    }
}

#[cfg(test)]
pub(crate) fn replayable(text: &str) -> bool {
    Head::parse(text).is_some_and(|h| h.replayable())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn create_replay_depends_on_nonblank_string_history_only() {
        for (previous, replay) in [
            ("null", true),
            (r#"" \t""#, true),
            ("false", true),
            (r#"{"id":"nested"}"#, true),
            (r#"" r-\u0031 ""#, false),
        ] {
            let text = format!(
                r#"{{"input":[{{"type":"response.append"}}],"previous_response_id":{previous},"type":"response.cre\u0061te"}}"#
            );
            let head = Head::parse(&text).unwrap();
            assert!(head.starts_turn());
            assert_eq!(head.replayable(), replay, "{text}");
        }
        // A duplicate recognized request field invalidates the whole head.
        assert!(Head::parse(r#"{"type":"response.create","model":"a","model":"b"}"#).is_none());
    }

    #[test]
    fn append_starts_a_turn_but_cannot_be_replayed() {
        let append = Head::parse(r#"{"type":"response.append"}"#).unwrap();
        assert!(append.starts_turn());
        assert!(!append.replayable());
        let control = Head::parse(r#"{"type":"session.update","note":"response.create"}"#).unwrap();
        assert!(!control.starts_turn());
    }

    #[test]
    fn metadata_owner_applies_on_first_send_and_same_account_redial() {
        let frame =
            r#"{"type":"response.metadata","headers":{"X-Codex-Turn-State":"ts-ws-in-band"}}"#;
        let event = crate::classify::classify(None, frame).ws_view(frame);
        assert!(!event.ends_ws_turn());
        crate::turn_state::learn_metadata(event.value().expect("WS metadata headers"), "owner");
        let original = r#"{"type":"response.create","client_metadata":{"x-codex-turn-state":"ts-ws-in-band"},"input":[]}"#;
        let head = Head::parse(original).unwrap();
        let mut text = tungstenite::Utf8Bytes::from_static(original);
        head.scope_turn_state(&mut text, "owner", true).unwrap();
        assert_eq!(text.as_ptr(), original.as_ptr());
        head.scope_turn_state(&mut text, "other", false).unwrap();
        assert_eq!(
            text.as_str(),
            r#"{"type":"response.create","client_metadata":{},"input":[]}"#
        );
    }

    #[test]
    fn error_frame_keeps_headers_and_renames_the_upstream_id() {
        let text = r#"{"type":"error","status":500,"error":{"code":"x"},"headers":{"retry-after":"5","x-request-id":"up"}}"#;
        let out: serde_json::Value =
            serde_json::from_str(&stamp_error_frame(text, "00ff").unwrap()).unwrap();
        assert_eq!(out["headers"]["x-request-id"], "cp-00ff");
        assert_eq!(out["headers"]["x-upstream-request-id"], "up");
        assert_eq!(out["headers"]["retry-after"], "5");
        assert_eq!(out["error"]["code"], "x");
        let bare = stamp_error_frame(r#"{"type":"error","status":400}"#, "00ff").unwrap();
        assert!(
            bare.contains(r#""headers":{"x-request-id":"cp-00ff"}"#),
            "{bare}"
        );
    }

    #[test]
    fn other_frames_are_left_alone() {
        for text in [
            r#"{"type":"response.completed"}"#,
            "not json",
            r#"[1]"#,
            r#"{"type":"error","headers":"x"}"#,
        ] {
            assert!(stamp_error_frame(text, "00ff").is_none(), "{text}");
        }
    }
}
