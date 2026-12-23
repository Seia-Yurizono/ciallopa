//! Per-request/turn usage: Drop submits without waiting for persistence.
pub(crate) mod event;
use self::event::{Response, Tokens};
use crate::AppState;
use ciallopa_core::catalog::{lookup, ErrorCode};
use ciallopa_core::{AccountId, RouteRequest, Router};
use ciallopa_usage::{credits, prices::Usage, ImageUsage, Tier};
use ciallopa_usage::{
    detail::keep_header, observation::clean_id, ErrorDetail, Observation, QuotaObs, Record,
    Recorder, Transport,
};
use http::HeaderMap;
use serde_json::Value;
use std::borrow::Cow;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

pub(crate) fn request_tier(body: Option<&Value>) -> Tier {
    Tier::from_service_tier(body.and_then(|v| v.get("service_tier")?.as_str()))
}

pub(crate) fn unix_ms(at: SystemTime) -> i64 {
    at.duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

pub(crate) fn start_attempt(
    route: &mut RouteRequest,
    tracker: Option<&mut Tracker>,
    billable: bool,
) {
    // Recorder IDs are positive. Unrecorded attempts still need distinct
    // identities when they are sent in the same millisecond.
    static NEXT_LOCAL_ID: AtomicI64 = AtomicI64::new(-1);
    let at = SystemTime::now();
    route.attempt_at = Some(at);
    route.usage_request_id = billable.then(|| {
        tracker.as_ref().map_or_else(
            || NEXT_LOCAL_ID.fetch_sub(1, Ordering::Relaxed),
            |t| t.rec.id,
        )
    });
    if let Some(t) = tracker {
        t.rec.attempt_at_ms = Some(unix_ms(at));
    }
}

/// Own the pending quota increase until this attempt settles or is dropped.
/// A completion with usage has already consumed its increase by then.
pub(crate) struct QuotaAttempt {
    pub router: Arc<dyn Router>,
    pub account: AccountId,
    id: Option<i64>,
}

impl QuotaAttempt {
    pub fn new(st: &AppState, account: AccountId, route: &RouteRequest) -> Self {
        Self {
            router: st.router.clone(),
            account,
            id: route.usage_request_id,
        }
    }
}

impl Drop for QuotaAttempt {
    fn drop(&mut self) {
        if let Some(id) = self.id {
            self.router.abandon_quota_attempt(&self.account, id);
        }
    }
}

/// Keep the first response.created pricing hints even without a recorder.
pub(crate) struct Created {
    model: Option<String>,
    tier: Option<String>,
}

/// Attempt-local attribution also runs without a database recorder.
pub(crate) struct Attribution<'a> {
    pub router: &'a dyn Router,
    pub account: &'a AccountId,
    pub route: &'a RouteRequest,
    pub tier: Tier,
}

impl Attribution<'_> {
    pub fn quota(&self, headers: &HeaderMap) {
        if let (Some(at), Some(quota)) = (
            self.route.attempt_at,
            ciallopa_routing::parse_quota(headers),
        ) {
            self.router.observe_quota_for_attempt(
                self.account,
                &quota,
                at,
                self.route.usage_request_id,
            );
        }
    }

    fn attribute(&self, model: &str, tier: Tier, usage: Usage, image: Option<ImageUsage>) {
        let (Some(label), Some(at)) = (&self.route.client_key_label, self.route.attempt_at) else {
            return;
        };
        let (weight, priced) = credits::attribution(Some(model), tier, usage, image);
        self.router.record_key_usage_priced(
            self.account,
            label,
            weight,
            at,
            self.route.usage_request_id,
            priced,
        );
    }

    fn record(&self, tokens: &Tokens, model: Option<&str>, tier: Option<&str>) {
        if tokens.input.is_none() && tokens.output.is_none() {
            return;
        }
        let usage = Usage {
            input: tokens.input.unwrap_or_default(),
            cached: tokens.cached.unwrap_or_default(),
            cache_write: tokens.write.unwrap_or_default(),
            output: tokens.output.unwrap_or_default(),
        };
        let model = model.filter(|m| !m.is_empty()).unwrap_or(&self.route.model);
        let tier = tier
            .filter(|s| !s.eq_ignore_ascii_case("auto"))
            .map_or(self.tier, |s| Tier::from_service_tier(Some(s)));
        self.attribute(model, tier, usage, None);
    }

    /// Called only after EOF and downstream consumption, with or without a recorder.
    pub fn image(
        &self,
        pending: crate::image_events::PendingImageUsage,
        tracker: Option<&mut Tracker>,
    ) {
        let u = pending.usage;
        let image = Some(pending.image);
        let model = pending.model.as_deref().unwrap_or(&self.route.model);
        let tier = pending
            .tier
            .as_deref()
            .map_or(self.tier, |s| Tier::from_service_tier(Some(s)));
        self.attribute(model, tier, u, image);
        if let Some(t) = tracker {
            t.rec.input_tokens = Some(u.input);
            t.rec.output_tokens = Some(u.output);
            t.rec.cached_tokens = Some(u.cached);
            t.rec.cache_write_tokens = Some(u.cache_write);
            t.rec.image_usage = image;
            t.rec.resp_model = pending.model;
            if pending.tier.is_some() {
                t.rec.service_tier = pending.tier;
            }
        }
    }

    /// Ignore large output/image fields when observing unwrapped JSON responses.
    pub fn json(&self, bytes: &[u8], tracker: Option<&mut Tracker>) {
        #[derive(serde::Deserialize)]
        struct Response {
            usage: Value,
            model: Option<String>,
            service_tier: Option<String>,
        }
        if let Ok(r) = serde_json::from_slice::<Response>(bytes) {
            let tokens = Tokens::from_value(&r.usage);
            self.record(&tokens, r.model.as_deref(), r.service_tier.as_deref());
            if let Some(t) = tracker {
                t.tokens(&tokens);
                if let Some(model) = r.model.as_deref().and_then(short) {
                    t.rec.resp_model = Some(model);
                }
                if let Some(tier) = r
                    .service_tier
                    .as_deref()
                    .and_then(short)
                    .filter(|s| !s.eq_ignore_ascii_case("auto"))
                {
                    t.rec.service_tier = Some(tier);
                }
            }
        }
    }
}

pub(crate) struct Tracker {
    pub(crate) rec: Record,
    sink: Arc<Recorder>,
    pub(crate) start: Instant,
    outcome: Outcome,
    drain: Arc<ciallopa_upstream::drain::Drain>,
    emit: Emit,
    /// WS turn replays (switch / wait+retry); allocated on the first replay only, so a turn
    /// without one stores no attempt chain.
    replays: Option<crate::errors::Attempts>,
    /// Silence at cancellation distinguishes client idle timeout from user cancellation.
    last_upstream: Option<Instant>,
    obs: Observation,
    credentials: Option<Duration>,
    waits: Option<Duration>,
    /// Freeze before the terminal WS send to exclude downstream wait.
    frozen_ms: Option<u32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Outcome {
    Open,
    Completed,
    Settled,
}

enum Emit {
    OnDrop,
    OnTerminal,
    ViaBody(Arc<crate::downstream::DownLink>),
    Never,
}

#[derive(Clone)]
pub(crate) enum End {
    Completed,
    ClientGone,
    Forced,
    Failed {
        code: Cow<'static, str>,
        source: &'static str,
        message: Option<String>,
    },
    ObservationIncomplete,
}

#[derive(Clone, Copy)]
pub(crate) struct Started {
    id: i64,
    at: Instant,
}

#[derive(Clone, Copy)]
pub(crate) struct WsEnd {
    pub connected_at: Instant,
    pub close_code: Option<u16>,
    pub turn_phase: &'static str,
    pub output_seen: bool,
}

/// SSE comments and WS ping/pong are activity; only complete envelopes are events.
#[derive(Clone, Copy)]
pub(crate) struct StreamObservation {
    started: Instant,
    last_activity: Option<Instant>,
    last_event_at: Option<Instant>,
    last_event: Option<&'static str>,
    pub(crate) events: u64,
    terminal: bool,
    observation_limited: bool,
}

impl StreamObservation {
    pub(crate) fn new() -> Self {
        Self {
            started: Instant::now(),
            last_activity: None,
            last_event_at: None,
            last_event: None,
            events: 0,
            terminal: false,
            observation_limited: false,
        }
    }

    pub(crate) fn activity(&mut self) {
        self.last_activity = Some(Instant::now());
    }

    pub(crate) fn limit_reached(&mut self) {
        self.observation_limited = true;
    }

    pub(crate) fn event(&mut self, ty: &str) {
        self.observe_event(ty, is_terminal_type(ty));
    }

    pub(crate) fn observe_event(&mut self, ty: &str, terminal: bool) {
        self.events = self.events.saturating_add(1);
        self.last_event_at = Some(Instant::now());
        self.terminal |= terminal;
        // Never reflect an arbitrary upstream type string into process logs.
        self.last_event = Some(match ty {
            "response.created" => "response.created",
            "response.in_progress" => "response.in_progress",
            "response.queued" => "response.queued",
            "response.metadata" => "response.metadata",
            "response.output_item.added" => "response.output_item.added",
            "response.output_item.done" => "response.output_item.done",
            "response.content_part.added" => "response.content_part.added",
            "response.content_part.done" => "response.content_part.done",
            "response.output_text.delta" => "response.output_text.delta",
            "response.output_text.done" => "response.output_text.done",
            "response.reasoning_text.delta" => "response.reasoning_text.delta",
            "response.reasoning_summary_part.added" => "response.reasoning_summary_part.added",
            "response.reasoning_summary_part.done" => "response.reasoning_summary_part.done",
            "response.reasoning_summary_text.delta" => "response.reasoning_summary_text.delta",
            "response.reasoning_summary_text.done" => "response.reasoning_summary_text.done",
            "response.function_call_arguments.delta" => "response.function_call_arguments.delta",
            "response.function_call_arguments.done" => "response.function_call_arguments.done",
            "response.custom_tool_call_input.delta" => "response.custom_tool_call_input.delta",
            "response.custom_tool_call_input.done" => "response.custom_tool_call_input.done",
            "response.interrupt.accepted" => "response.interrupt.accepted",
            "response.interrupt.failed" => "response.interrupt.failed",
            "response.completed" => "response.completed",
            "response.done" => "response.done",
            "response.failed" => "response.failed",
            "response.incomplete" => "response.incomplete",
            "error" => "error",
            "service_unavailable_error" => "service_unavailable_error",
            "codex.rate_limits" => "codex.rate_limits",
            "codex.response.metadata" => "codex.response.metadata",
            "responsesapi.websocket_timing" => "responsesapi.websocket_timing",
            "keepalive" => "keepalive",
            _ => "unknown",
        });
    }

    /// Warn with static metadata only; never log upstream payloads or close reasons.
    pub(crate) fn warn(
        &self,
        ws: Option<WsEnd>,
        error_class: &'static str,
        account: &str,
        upstream_request_id: Option<&str>,
        tracker: Option<&Tracker>,
    ) {
        if self.terminal {
            return;
        }
        tracing::warn!(
            transport = if ws.is_some() { "ws" } else { "sse" },
            error_class,
            upstream_age_ms = ws.map(|w| elapsed_ms(w.connected_at)),
            close_code = ws.and_then(|w| w.close_code),
            close_frame_has_code = ws.map(|w| w.close_code.is_some()),
            turn_phase = ws.map(|w| w.turn_phase),
            output_seen = ws.map(|w| w.output_seen),
            account,
            upstream_request_id,
            record_id = tracker.map(Tracker::record_id),
            thread_id = tracker.and_then(|t| t.rec.thread_id.as_deref()),
            turn_id = tracker.and_then(|t| t.rec.turn_id.as_deref()),
            terminal_received = self.terminal,
            observation_limited = self.observation_limited,
            event_count = self.events,
            last_event = self.last_event,
            activity_received = self.last_activity.is_some(),
            activity_idle_ms = elapsed_ms(self.last_activity.unwrap_or(self.started)),
            event_idle_ms = elapsed_ms(self.last_event_at.unwrap_or(self.started)),
            "upstream stream ended without an observed terminal event"
        );
    }
}

impl Started {
    pub(crate) fn capture(st: &AppState) -> Option<Self> {
        Some(Self {
            id: st.usage.as_ref()?.ids.next(),
            at: Instant::now(),
        })
    }
}

pub(crate) fn endpoint_of(path: &str) -> Option<&'static str> {
    let p = path.split('?').next().unwrap_or(path);
    Some(match p {
        "/codex/responses" => "responses",
        "/codex/responses/compact" => "compact",
        _ => return None,
    })
}

impl Tracker {
    pub(crate) fn record_id(&self) -> String {
        format!("{:016x}", self.rec.id)
    }

    pub(crate) fn start_at(
        st: &AppState,
        transport: Transport,
        endpoint: &'static str,
        key: Option<&str>,
        started: Started,
    ) -> Option<Self> {
        let sink = st.usage.clone()?;
        let mut rec = Record::new(started.id, transport, endpoint);
        rec.key = key.map(str::to_string);
        Some(Self {
            rec,
            sink,
            start: started.at,
            outcome: Outcome::Open,
            drain: st.upstream.drain.clone(),
            emit: Emit::OnDrop,
            replays: None,
            last_upstream: None,
            obs: Observation::default(),
            credentials: None,
            waits: None,
            frozen_ms: None,
        })
    }

    pub(crate) fn prep(&mut self, at: Instant) {
        self.obs
            .prep_ms
            .get_or_insert_with(|| crate::downstream::ms_since(self.start, at));
    }

    pub(crate) fn reset_headers(&mut self) {
        self.obs.headers_at_ms = None;
        self.obs.send_to_headers_ms = None;
    }

    pub(crate) fn received_headers(&mut self, sent: Instant) {
        let now = Instant::now();
        self.obs.headers_at_ms = Some(crate::downstream::ms_since(self.start, now));
        self.obs.send_to_headers_ms = Some(crate::downstream::ms_since(sent, now));
    }

    pub(crate) async fn credential_time<T>(
        tracker: Option<&mut Self>,
        future: impl std::future::Future<Output = T>,
    ) -> T {
        crate::timing::accumulate(tracker.map(|t| &mut t.credentials), future).await
    }

    pub(crate) async fn wait(tracker: Option<&mut Self>, delay: Duration) {
        crate::timing::accumulate(tracker.map(|t| &mut t.waits), tokio::time::sleep(delay)).await;
    }

    /// An unrecognized WS message may be a silent control frame.
    pub(crate) fn require_terminal(&mut self) {
        self.emit = Emit::OnTerminal;
    }

    /// Discard successful handshakes: turns own usage, but preparation cancellation remains observable.
    pub(crate) fn discard(mut self) {
        self.emit = Emit::Never;
    }

    /// Codex `thread-id` header and `x-codex-turn-metadata` (JSON: `thread_id`, `turn_id`).
    pub(crate) fn headers(&mut self, h: &HeaderMap) {
        let get = |k: &str| h.get(k).and_then(|v| v.to_str().ok());
        if let Some(t) = get("thread-id").and_then(short) {
            self.rec.thread_id = Some(t);
        }
        if let Some(m) = get("x-codex-turn-metadata") {
            self.turn_metadata(m);
        }
    }

    fn turn_metadata(&mut self, json: &str) {
        let Ok(v) = serde_json::from_str::<Value>(json) else {
            return;
        };
        let s = |k: &str| v.get(k).and_then(|x| x.as_str()).and_then(short);
        if let Some(t) = s("thread_id") {
            self.rec.thread_id = Some(t);
        }
        if let Some(t) = s("turn_id") {
            self.rec.turn_id = Some(t);
        }
    }

    /// `model` / `reasoning.effort` / `service_tier` / `client_metadata` ids from a Responses
    /// request body or WS `response.create` (body values win over handshake headers).
    pub(crate) fn meta(&mut self, body: Option<&Value>) {
        let Some(b) = body else { return };
        self.meta_fields(
            b.get("model").and_then(Value::as_str),
            b.pointer("/reasoning/effort").and_then(Value::as_str),
            b.get("service_tier").and_then(Value::as_str),
            b.get("client_metadata"),
        );
    }

    pub(crate) fn meta_fields(
        &mut self,
        model: Option<&str>,
        effort: Option<&str>,
        tier: Option<&str>,
        client_metadata: Option<&Value>,
    ) {
        if let Some(t) = tier.and_then(short) {
            let t = if t.eq_ignore_ascii_case("fast") {
                "priority".to_string()
            } else {
                t
            };
            self.rec.req_tier = Some(t.clone());
            self.rec.service_tier = Some(t);
        }
        if let Some(cm) = client_metadata {
            if let Some(t) = cm.get("thread_id").and_then(|v| v.as_str()).and_then(short) {
                self.rec.thread_id = Some(t);
            }
            if let Some(t) = cm.get("turn_id").and_then(Value::as_str).and_then(short) {
                self.rec.turn_id = Some(t);
            }
            if let Some(m) = cm.get("x-codex-turn-metadata").and_then(|v| v.as_str()) {
                self.turn_metadata(m);
            }
        }
        if let Some(m) = model {
            self.rec.model = Some(m.to_string());
        }
        if let Some(e) = effort.and_then(normalize_effort) {
            self.rec.effort = Some(e);
        }
    }

    pub(crate) fn accounts(&mut self, tried: &[AccountId], fin: Option<&AccountId>) {
        self.rec.switches = tried.len() as u32;
        let first = tried.first().or(fin);
        let account = fin.or_else(|| tried.last());
        if self.rec.account.as_ref() != account {
            self.reset_attempt();
        }
        self.rec.account = account.cloned();
        if first != self.rec.account.as_ref() {
            self.rec.first_account = first.cloned();
        }
    }

    /// Discard attempt-local observations, retaining the original request metadata.
    pub(crate) fn reset_attempt(&mut self) {
        self.rec.attempt_at_ms = None;
        self.rec.quota = None;
        self.rec.resp_model = None;
        self.rec.resp_effort = None;
        self.rec.service_tier.clone_from(&self.rec.req_tier);
    }

    /// Record pre-output replay; reset observations for the final attempt.
    pub(crate) fn replay(&mut self, account: &AccountId, replacement: &AccountId, code: &str) {
        self.reset_attempt();
        let action = if account == replacement {
            crate::attempt::Next::WaitRetry
        } else {
            self.rec.switches += 1;
            self.rec
                .first_account
                .get_or_insert_with(|| account.clone());
            self.rec.account = Some(replacement.clone());
            crate::attempt::Next::Switch
        };
        let chain = self.replays.get_or_insert_with(|| crate::errors::Attempts {
            start: self.start,
            ..Default::default()
        });
        let mut a = crate::errors::attempt(account, "stream");
        a.upstream_request_id = self.obs.upstream_request_id.take();
        a.code = Some(code.to_string());
        a.action = action.into();
        chain.push(a);
        self.obs.response_id = None;
    }

    /// A local cooldown ended the turn before a replacement could be dialed.
    /// Keep the actual rejection as the last attempt, without inventing a replay.
    pub(crate) fn stream_refusal(&mut self, account: &AccountId, code: &str, frame: &[u8]) {
        let mut chain = self
            .replays
            .take()
            .unwrap_or_else(|| crate::errors::Attempts {
                start: self.start,
                ..Default::default()
            });
        let mut a = crate::errors::attempt(account, "stream");
        a.upstream_request_id
            .clone_from(&self.obs.upstream_request_id);
        a.code = Some(code.to_owned());
        a.body = crate::errors::body_snippet(frame);
        a.action = crate::attempt::Next::Stop.into();
        chain.push(a);
        self.attempts(&chain);
    }

    pub(crate) fn obs_event(&mut self, ty: &str) {
        if self.rec.ttft_ms.is_none() && self.outcome == Outcome::Open && is_output_type(ty) {
            self.rec.ttft_ms = Some(elapsed_ms(self.start));
        }
    }

    pub(crate) fn obs_upstream_request_id(&mut self, id: Option<&str>) {
        self.obs.upstream_request_id = id.and_then(clean_id);
    }

    pub(crate) fn obs_ws_sent(&mut self, ok: bool) {
        self.obs.down_incomplete = Some(!ok || self.obs.down_incomplete == Some(true));
    }

    pub(crate) fn freeze_duration(&mut self) {
        self.frozen_ms.get_or_insert_with(|| elapsed_ms(self.start));
    }

    pub(crate) fn defer_to(&mut self, link: Arc<crate::downstream::DownLink>) {
        self.emit = Emit::ViaBody(link);
    }

    /// Merge partial headers and rate-limit events until the attempt is reset.
    pub(crate) fn quota(&mut self, h: &HeaderMap) {
        if let Some(q) = quota_obs_after(h, self.rec.quota.as_ref()) {
            self.rec.quota = Some(q);
        }
    }

    pub(crate) fn finish(mut self, end: End) {
        self.conclude(end);
    }

    pub(crate) fn conclude(&mut self, end: End) {
        match end {
            End::Completed if self.outcome != Outcome::Settled => {
                self.outcome = Outcome::Completed;
            }
            End::ClientGone if self.outcome == Outcome::Open => {
                if self.drain.phase() == ciallopa_upstream::drain::Phase::Force {
                    self.conclude(End::Forced);
                } else {
                    cancel_record(&mut self.rec, self.start, self.last_upstream, false);
                }
            }
            End::Forced if self.outcome == Outcome::Open => {
                cancel_record(&mut self.rec, self.start, self.last_upstream, true);
            }
            End::Failed {
                code,
                source,
                message,
            } => {
                if let Some(message) = message {
                    self.fail_msg(&code, message);
                } else {
                    self.fail(&code);
                }
                self.source(source);
            }
            End::ObservationIncomplete
                if self.outcome == Outcome::Open
                    && self.rec.error.is_none()
                    && self.rec.status < 400 =>
            {
                self.fail_msg(
                    ErrorCode::ObservationIncomplete.as_str(),
                    "response transfer ended, but an event exceeded the observation limit; final outcome is unknown",
                );
                self.source(crate::errors::SRC_LOCAL);
            }
            _ => {}
        }
    }

    /// Buffered responses are complete; WS handshake/turn errors keep their transport.
    pub(crate) fn record_response(&mut self, parts: &http::response::Parts, body: &[u8]) {
        self.rec.status = parts.status.as_u16();
        if self.rec.transport != Transport::Ws {
            self.rec.transport = Transport::Http;
        }
        self.conclude(End::Completed);
        self.error_headers(&parts.headers);
        if let Some(meta) = parts.extensions.get::<crate::errors::ErrMeta>() {
            self.meta_err(meta);
        }
        self.error_body(body);
    }

    pub(crate) fn upstream_activity(&mut self) {
        self.last_upstream = Some(Instant::now());
    }

    pub(crate) fn ttft(&mut self) {
        if self.rec.ttft_ms.is_none() {
            self.rec.ttft_ms = Some(elapsed_ms(self.start));
        }
    }

    /// First error wins (later ones are usually consequences).
    pub(crate) fn fail(&mut self, kind: &str) {
        if self.outcome == Outcome::Settled {
            return;
        }
        if self.rec.error.is_none() {
            self.rec.error = Some(kind.to_string());
        }
    }

    /// `fail` plus a human-readable message for the error detail (first message wins).
    pub(crate) fn fail_msg(&mut self, kind: &str, msg: impl Into<String>) {
        if self.outcome == Outcome::Settled {
            return;
        }
        self.fail(kind);
        let d = self.detail();
        if d.message.is_none() {
            d.message = Some(msg.into());
        }
    }

    fn detail(&mut self) -> &mut ErrorDetail {
        self.rec.detail.get_or_insert_with(Default::default)
    }

    /// Where the (first) error came from; first one wins.
    pub(crate) fn source(&mut self, src: &'static str) {
        if self.outcome == Outcome::Settled {
            return;
        }
        if self.rec.err_source.is_none() {
            self.rec.err_source = Some(src);
        }
    }

    pub(crate) fn upstream_error(&mut self, status: u16, h: &HeaderMap) {
        self.rec.upstream_status = Some(status);
        self.source(crate::errors::SRC_UPSTREAM);
        if let Some(id) = crate::errors::request_id(h) {
            self.detail().upstream_request_id = Some(id);
        }
    }

    /// Keep the upstream encrypted-history rejection and original event in the log.
    pub(crate) fn encrypted_rejected(&mut self, msg: &str, event: &[u8], h: &HeaderMap) {
        self.fail_msg(crate::encrypted::CODE, msg);
        self.source(crate::errors::SRC_UPSTREAM);
        self.error_text(event);
        if let Some(id) = crate::errors::request_id(h) {
            self.detail().upstream_request_id = Some(id);
        }
    }

    pub(crate) fn meta_err(&mut self, m: &crate::errors::ErrMeta) {
        if self.outcome == Outcome::Settled {
            return;
        }
        self.source(m.source);
        if self.rec.error.is_none() {
            self.rec.error = Some(m.code.clone());
        }
        if m.upstream_status.is_some() {
            self.rec.upstream_status = m.upstream_status;
        }
        if let Some(id) = &m.upstream_request_id {
            self.detail().upstream_request_id = Some(id.clone());
        }
        if let Some(msg) = &m.message {
            self.detail().message = Some(msg.clone());
        }
    }

    /// Attempt chain; stored only when something other than one clean success happened.
    pub(crate) fn attempts(&mut self, a: &crate::errors::Attempts) {
        if a.eventful() {
            self.detail().attempts = Some(a.to_json());
        }
        // Last upstream status seen, for "502←上游 503"-style display.
        if let Some(s) = a.list.iter().rev().find_map(|x| x.status) {
            if s >= 400 {
                self.rec.upstream_status = Some(s);
            }
        }
    }

    /// Selected upstream response headers (only kept if the request ends up failed).
    pub(crate) fn error_headers(&mut self, h: &HeaderMap) {
        let d = self.detail();
        d.headers.clear();
        for (k, v) in h {
            if keep_header(k.as_str()) {
                d.add_header(k.as_str(), &String::from_utf8_lossy(v.as_bytes()));
            }
        }
    }

    pub(crate) fn error_body(&mut self, b: &[u8]) {
        self.detail().push_body(b);
    }

    pub(crate) fn error_text(&mut self, b: &[u8]) {
        self.detail().set_body(b);
    }

    fn tokens(&mut self, tokens: &Tokens) {
        self.rec.input_tokens = tokens.input;
        self.rec.output_tokens = tokens.output;
        self.rec.cached_tokens = tokens.cached;
        self.rec.cache_write_tokens = tokens.write;
        self.rec.reasoning_tokens = tokens.reasoning;
    }

    // WS and SSE share both pricing hints and token extraction. Only the first
    // created event counts. A terminal can override each of its fields independently.
    pub(crate) fn observe_response(
        ty: &str,
        response: Option<&Response<'_>>,
        event: Option<&Value>,
        created: &mut Option<Created>,
        tracker: Option<&mut Self>,
        attribution: Option<&Attribution<'_>>,
    ) {
        let first = ty == "response.created";
        if first && created.is_some() {
            return;
        }
        let fallback;
        let r = match response {
            Some(r) => r,
            None => {
                fallback = event
                    .and_then(|v| v.get("response"))
                    .map(Response::from_value)
                    .unwrap_or_default();
                &fallback
            }
        };
        let model = r.model.as_deref().and_then(short_token);
        let tier = r
            .tier
            .as_deref()
            .and_then(short_token)
            .filter(|s| !s.eq_ignore_ascii_case("auto"));
        if first {
            *created = Some(Created {
                model: model.map(str::to_owned),
                tier: tier.map(str::to_owned),
            });
        } else if matches!(ty, "response.completed" | "response.done")
            || (ty == "response.incomplete"
                && r.reason.as_deref() == Some(ciallopa_usage::problem::INCOMPLETE_INTERRUPTED))
        {
            if let (Some(a), Some(tokens)) = (attribution, &r.usage) {
                a.record(
                    tokens,
                    model.or_else(|| created.as_ref()?.model.as_deref()),
                    tier.or_else(|| created.as_ref()?.tier.as_deref()),
                );
            }
        }
        let Some(t) = tracker.filter(|t| first || t.outcome != Outcome::Settled) else {
            return;
        };
        if let Some(id) = r.id.as_deref().and_then(clean_id) {
            t.obs.response_id = Some(id);
        }
        if let Some(m) = model {
            t.rec.resp_model = Some(m.to_owned());
        }
        if let Some(effort) = r.effort.as_deref().and_then(normalize_effort) {
            t.rec.resp_effort = Some(effort);
        }
        if let Some(tier) = tier {
            t.rec.service_tier = Some(tier.to_owned());
        }
        if first {
            return;
        }
        if let Some(tokens) = &r.usage {
            t.tokens(tokens);
        }
        match ty {
            "response.completed" | "response.done" => {}
            "response.incomplete" => {
                t.rec.incomplete = Some(
                    r.reason
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .unwrap_or("unknown")
                        .chars()
                        .take(64)
                        .collect(),
                );
            }
            _ => {
                if let Some(v) = event {
                    t.terminal_error(ty, v);
                }
            }
        }
        t.outcome = Outcome::Settled;
    }

    fn terminal_error(&mut self, ty: &str, v: &Value) {
        let text = v.to_string();
        // A request-content problem the upstream reports in-stream: upstream source.
        if let Some(msg) = crate::encrypted::rejection(v) {
            self.encrypted_rejected(&msg, text.as_bytes(), &HeaderMap::new());
            return;
        }
        let msg = v
            .pointer("/error/message")
            .or_else(|| v.pointer("/response/error/message"))
            .and_then(|m| m.as_str())
            .map(str::to_string);
        let d = self.detail();
        d.set_body(text.as_bytes());
        if d.message.is_none() {
            d.message = msg.or_else(|| Some(format!("upstream event {ty}")));
        }
        self.source(crate::errors::SRC_STREAM);
        // Same split as the router outcome: quota code or usage-limit text cools
        // the account (`usage_limit`); any other 429 is a rate limit.
        if crate::classify::quota_event(v).is_some()
            && ciallopa_routing::is_usage_limit(text.as_bytes())
        {
            self.fail(ErrorCode::UsageLimit.as_str());
        } else {
            self.fail(&crate::errors::event_code(v));
        }
    }
}

/// Read only the top-level type so quoted/nested strings have no protocol meaning.
pub(crate) fn event_type(text: &str) -> Option<Cow<'_, str>> {
    #[derive(serde::Deserialize)]
    struct Envelope<'a> {
        #[serde(rename = "type", borrow)]
        ty: Cow<'a, str>,
    }
    serde_json::from_str::<Envelope<'_>>(text)
        .ok()
        .map(|v| v.ty)
}

#[cfg(test)]
fn is_output_event(ev: &[u8]) -> bool {
    std::str::from_utf8(ev)
        .ok()
        .and_then(event_type)
        .is_some_and(|ty| is_output_type(&ty))
}

/// TTFT starts on generated deltas or output_item.done, excluding protocol metadata.
fn is_output_type(ty: &str) -> bool {
    !ty.starts_with("codex.")
        && !ty.starts_with("responsesapi.")
        && (ty.ends_with(".delta") || ty == "response.output_item.done")
}

pub(crate) fn is_terminal_type(ty: &str) -> bool {
    matches!(
        ty,
        "response.completed"
            | "response.done"
            | "response.failed"
            | "response.incomplete"
            | "error"
            | "service_unavailable_error"
    )
}

/// `x-codex-*` headers → snapshot. A window without `window-minutes` whose reset is "now"
/// (free plans send `secondary-window-minutes: 0`, `reset-after-seconds: 0`) is treated as absent.
pub(crate) fn quota_obs(h: &HeaderMap) -> Option<QuotaObs> {
    quota_obs_after(h, None)
}

fn quota_obs_after(h: &HeaderMap, previous: Option<&QuotaObs>) -> Option<QuotaObs> {
    let now = SystemTime::now();
    let mut snap = ciallopa_routing::parse_quota_at(h, now)?;
    let secs = |t: std::time::SystemTime| {
        t.duration_since(std::time::UNIX_EPOCH)
            .ok()
            .map(|d| d.as_secs() as i64)
    };
    let real = |w: &ciallopa_core::QuotaWindow| {
        w.window_minutes.is_some()
            || w.resets_at
                .is_some_and(|r| r > now + Duration::from_secs(1))
    };
    snap.primary = snap.primary.filter(real);
    snap.secondary = snap.secondary.filter(real);
    if snap.primary.is_none() && snap.secondary.is_none() && snap.plan.is_none() {
        return None;
    }
    let previous = previous.filter(|old| {
        old.plan
            .as_ref()
            .zip(snap.plan.as_ref())
            .is_none_or(|(a, b)| a == b)
    });
    if let Some(old) = previous {
        let mut merged = old.routing_snapshot();
        merged.merge_same_plan(snap, now);
        snap = merged;
    }
    let (p, s) = (snap.primary, snap.secondary);
    let mut q = QuotaObs {
        plan: snap.plan,
        p_pct: p.as_ref().map(|w| w.used_percent),
        p_reset: p.as_ref().and_then(|w| w.resets_at).and_then(secs),
        p_window_min: p.as_ref().and_then(|w| w.window_minutes).map(|m| m as i64),
        s_pct: s.as_ref().map(|w| w.used_percent),
        s_reset: s.as_ref().and_then(|w| w.resets_at).and_then(secs),
        s_window_min: s.as_ref().and_then(|w| w.window_minutes).map(|m| m as i64),
        cr_flags: previous.and_then(|q| q.cr_flags),
        cr_balance: previous.and_then(|q| q.cr_balance),
        ..Default::default()
    };
    if let Some(c) = ciallopa_routing::parse_credits(h) {
        q.set_credits(
            Some(c.has_credits),
            Some(c.unlimited),
            c.balance,
            None,
            None,
        );
    }
    Some(q)
}

/// Ids / tiers are short tokens; refuse junk so a client can't bloat the label table.
fn short_token(s: &str) -> Option<&str> {
    let s = s.trim();
    (!s.is_empty() && s.len() <= 128).then_some(s)
}

fn short(s: &str) -> Option<String> {
    short_token(s).map(str::to_owned)
}

/// Canonicalize `reasoning.effort` for usage storage and display.
///
/// Codex sends `"disabled"` on the Responses wire for its `persistent` mode (and upstream echoes
/// `"disabled"` in `response.reasoning.effort`), while true disabled reasoning uses `"none"`.
fn normalize_effort(s: &str) -> Option<String> {
    let s = short_token(s)?;
    if s.eq_ignore_ascii_case("disabled") {
        Some("persistent".to_owned())
    } else {
        Some(s.to_owned())
    }
}

fn elapsed_ms(t: Instant) -> u32 {
    t.elapsed().as_millis().min(u128::from(u32::MAX)) as u32
}

/// A cancellation keeps the first error, message and source, just like an explicit failure.
fn cancel_record(rec: &mut Record, start: Instant, last_upstream: Option<Instant>, forced: bool) {
    let (code, source, message) = if forced {
        if rec.status == 0 && rec.transport != Transport::Ws {
            // Admission returns 503 when force interrupts a handler before headers.
            rec.status = 503;
        }
        (ErrorCode::Shutdown.as_str(), crate::errors::SRC_LOCAL, None)
    } else {
        let message = match last_upstream {
            Some(t) => format!(
                "client disconnected before the response completed; upstream silent for {:.1}s",
                t.elapsed().as_secs_f64()
            ),
            None => format!(
                "client disconnected before the response completed; upstream silent for {:.1}s (no upstream data yet)",
                start.elapsed().as_secs_f64()
            ),
        };
        (
            ErrorCode::ClientClosed.as_str(),
            crate::errors::SRC_CLIENT,
            Some(message),
        )
    };
    rec.error.get_or_insert_with(|| code.into());
    rec.err_source.get_or_insert(source);
    if let Some(message) = message {
        rec.detail
            .get_or_insert_with(Default::default)
            .message
            .get_or_insert(message);
    }
}

/// Finalize a row independently of persistence and downstream emission.
fn into_record(
    mut rec: Record,
    outcome: Outcome,
    replays: Option<crate::errors::Attempts>,
    obs: Observation,
    start: Instant,
    last_upstream: Option<Instant>,
    forced: bool,
) -> Record {
    if outcome == Outcome::Open && rec.error.is_none() && rec.status < 400 {
        cancel_record(&mut rec, start, last_upstream, forced);
    }
    if rec.status >= 400 && rec.error.is_none() {
        let code = rec
            .detail
            .as_ref()
            .and_then(|d| crate::errors::body_code(&d.body))
            .unwrap_or_else(|| format!("http_{}", rec.status));
        rec.error = Some(code);
        if outcome != Outcome::Settled {
            let source = if rec.upstream_status.is_some() {
                crate::errors::SRC_UPSTREAM
            } else {
                crate::errors::SRC_LOCAL
            };
            rec.err_source.get_or_insert(source);
        }
    }
    if rec.error.is_some() && rec.err_source.is_none() {
        rec.err_source = Some(crate::errors::SRC_LOCAL);
    }
    if rec.error.is_none() {
        rec.upstream_status = None;
    }
    if let Some(mut chain) = replays {
        let mut a = crate::errors::attempt(rec.account.as_deref().unwrap_or(""), "stream");
        a.upstream_request_id.clone_from(&obs.upstream_request_id);
        a.code = rec.error.clone();
        a.action = if rec.error.is_none() {
            crate::attempt::Next::Ok
        } else {
            crate::attempt::Next::Stop
        }
        .into();
        chain.push(a);
        let d = rec.detail.get_or_insert_with(Default::default);
        if d.attempts.is_none() {
            d.attempts = Some(chain.to_json());
        }
    }
    match rec.error.as_deref() {
        None => {
            // Success keeps only the attempt chain.
            let attempts = rec.detail.take().and_then(|d| d.attempts);
            if let Some(attempts) = attempts {
                rec.detail = Some(Box::new(ErrorDetail {
                    attempts: Some(attempts),
                    ..Default::default()
                }));
            }
        }
        Some(kind) => {
            let detail = rec.detail.get_or_insert_with(Default::default);
            if detail.message.is_none() {
                detail.message = Some(describe(kind, rec.status));
            }
        }
    }
    if !obs.is_empty() {
        rec.obs = Some(Box::new(obs));
    }
    rec
}

impl Drop for Tracker {
    fn drop(&mut self) {
        let emit = std::mem::replace(&mut self.emit, Emit::Never);
        if matches!(emit, Emit::Never)
            || (matches!(emit, Emit::OnTerminal) && self.outcome != Outcome::Settled)
        {
            return;
        }
        self.rec.duration_ms = self.frozen_ms.unwrap_or_else(|| elapsed_ms(self.start));
        let forced = self.drain.phase() == ciallopa_upstream::drain::Phase::Force;
        let millis = |d: Duration| d.as_millis().min(u128::from(u32::MAX)) as u32;
        self.obs.cred_ms = self.credentials.map(millis);
        self.obs.hold_ms = self.waits.map(millis);
        let rec = into_record(
            std::mem::replace(&mut self.rec, Record::new(0, Transport::Http, "")),
            self.outcome,
            self.replays.take(),
            std::mem::take(&mut self.obs),
            self.start,
            self.last_upstream,
            forced,
        );
        match emit {
            Emit::ViaBody(link) => {
                let forced = self.drain.phase() == ciallopa_upstream::drain::Phase::Force;
                link.finish(rec, self.sink.clone(), forced);
            }
            Emit::OnDrop | Emit::OnTerminal => {
                self.sink.record(rec);
            }
            Emit::Never => {}
        }
    }
}

fn describe(kind: &str, status: u16) -> String {
    match lookup(kind).map(|spec| spec.en_desc) {
        Some(description) => description.into(),
        None if status > 0 => format!("HTTP {status} ({kind})"),
        None => kind.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unrecorded_attempts_keep_distinct_owners_and_pricing() {
        let router = ciallopa_routing::CpaRouter::new(Default::default());
        let id = "a".to_owned();
        router.reset_account_quota(&id, SystemTime::now());
        let mut route = RouteRequest {
            client_key_label: Some("first".into()),
            model: "gpt-6.2-sol".into(),
            ..Default::default()
        };
        start_attempt(&mut route, None, true);
        let first = route.clone();
        start_attempt(&mut route, None, false);
        assert!(route.usage_request_id.is_none());
        route.client_key_label = Some("second".into());
        route.model = "no-credits".into();
        start_attempt(&mut route, None, true);
        let first_id = first.usage_request_id.expect("first attempt");
        assert!(first_id < 0 && route.usage_request_id.expect("second attempt") < first_id);

        let second = Attribution {
            router: &router,
            account: &id,
            route: &route,
            tier: Tier::Standard,
        };
        let mut headers = HeaderMap::new();
        headers.insert("x-codex-primary-used-percent", "8".parse().expect("pct"));
        headers.insert(
            "x-codex-primary-window-minutes",
            "10080".parse().expect("week"),
        );
        headers.insert(
            "x-codex-primary-reset-after-seconds",
            "3600".parse().expect("reset"),
        );
        second.quota(&headers);
        let usage = br#"{"usage":{"input_tokens":1000000}}"#;
        Attribution {
            route: &first,
            ..second
        }
        .json(usage, None);
        let b = &router.cycle_share_baselines()[&id];
        assert!(b.iw_all_priced);
        assert_eq!(b.pending_attempt_id, route.usage_request_id);
        assert_eq!(b.settled_pct["first"], 0.);
        second.json(usage, None);
        let b = &router.cycle_share_baselines()[&id];
        assert!(!b.iw_all_priced);
        assert_eq!(b.settled_pct["second"], 8.);
        assert_eq!(b.key_credits["second"], 50.);
    }

    #[test]
    fn descriptions_include_catalog_codes_and_keep_unknown_upstream_codes() {
        use ciallopa_core::catalog::ERROR_CATALOG;

        for code in [ErrorCode::KeyAccountCap, ErrorCode::ImageOutputTooLarge] {
            let spec = &ERROR_CATALOG[code as usize];
            assert_eq!(describe(spec.code, 503), spec.en_desc);
        }
        assert_eq!(
            describe("new_provider_code", 503),
            "HTTP 503 (new_provider_code)"
        );
        assert_eq!(describe("new_provider_code", 0), "new_provider_code");
    }

    #[test]
    fn drop_outcome_and_status_table() {
        for (outcome, status, upstream_status, body, code, source) in [
            (
                Outcome::Open,
                200,
                None,
                "",
                Some("client_closed"),
                Some("client"),
            ),
            (
                Outcome::Open,
                0,
                None,
                "",
                Some("client_closed"),
                Some("client"),
            ),
            (Outcome::Completed, 200, Some(503), "", None, None),
            (Outcome::Settled, 200, Some(503), "", None, None),
            (
                Outcome::Open,
                400,
                None,
                "",
                Some("http_400"),
                Some("local"),
            ),
            (
                Outcome::Completed,
                503,
                Some(503),
                "",
                Some("http_503"),
                Some("upstream"),
            ),
            (
                Outcome::Completed,
                403,
                Some(403),
                r#"{"error":{"code":"denied"}}"#,
                Some("denied"),
                Some("upstream"),
            ),
            (
                Outcome::Completed,
                502,
                None,
                "not JSON",
                Some("http_502"),
                Some("local"),
            ),
            // Even a settled record still gets a status-derived code on drop; source() is frozen.
            (
                Outcome::Settled,
                503,
                Some(503),
                "",
                Some("http_503"),
                Some("local"),
            ),
        ] {
            let mut rec = Record::new(7, Transport::Sse, "responses");
            rec.status = status;
            rec.upstream_status = upstream_status;
            rec.duration_ms = 123;
            rec.detail = Some(Box::new(ErrorDetail::default()));
            rec.detail.as_mut().unwrap().push_body(body.as_bytes());
            let start = Instant::now();
            let rec = into_record(
                rec,
                outcome,
                None,
                Observation::default(),
                start,
                None,
                false,
            );
            assert_eq!(
                (rec.error.as_deref(), rec.err_source),
                (code, source),
                "{outcome:?}, {status}"
            );
            assert_eq!(rec.upstream_status, code.and(upstream_status));
            assert_eq!(rec.duration_ms, 123);
            if code.is_none() {
                assert!(rec.detail.is_none());
            } else {
                let detail = rec.detail.unwrap();
                assert_eq!(detail.body, body.as_bytes());
                assert!(detail.message.is_some());
            }
        }
    }

    #[test]
    fn drop_cancellation_and_force_table() {
        for outcome in [Outcome::Open, Outcome::Completed, Outcome::Settled] {
            for transport in [Transport::Http, Transport::Sse, Transport::Ws] {
                for status in [0, 200] {
                    for forced in [false, true] {
                        for upstream_data in [false, true] {
                            let mut rec = Record::new(7, transport, "responses");
                            rec.status = status;
                            let start = Instant::now();
                            let rec = into_record(
                                rec,
                                outcome,
                                None,
                                Observation::default(),
                                start,
                                upstream_data.then_some(start),
                                forced,
                            );
                            if outcome != Outcome::Open {
                                assert_eq!(rec.error, None);
                                assert_eq!(rec.status, status);
                                assert_eq!(rec.detail, None);
                            } else if forced {
                                assert_eq!(rec.error.as_deref(), Some("shutdown"));
                                assert_eq!(rec.err_source, Some("local"));
                                assert_eq!(
                                    rec.status,
                                    if status == 0 && transport != Transport::Ws {
                                        503
                                    } else {
                                        status
                                    }
                                );
                                assert_eq!(rec.detail.unwrap().message.as_deref(), Some("server shutdown interrupted the response before completion"));
                            } else {
                                assert_eq!(rec.error.as_deref(), Some("client_closed"));
                                assert_eq!(rec.err_source, Some("client"));
                                assert_eq!(rec.status, status);
                                let message = rec.detail.unwrap().message.unwrap();
                                assert!(message.starts_with("client disconnected before the response completed; upstream silent for "));
                                assert_eq!(
                                    message.ends_with("(no upstream data yet)"),
                                    !upstream_data
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn drop_preserves_first_failure_and_success_keeps_only_attempts() {
        let start = Instant::now();
        let mut rec = Record::new(7, Transport::Ws, "responses");
        rec.status = 200;
        rec.upstream_status = Some(503);
        rec.error = Some("idle_timeout".into());
        rec.err_source = Some("network");
        let mut detail = ErrorDetail {
            message: Some("first failure".into()),
            attempts: Some(serde_json::json!([{"action":"retry"}])),
            ..Default::default()
        };
        detail.push_body(b"upstream body");
        rec.detail = Some(Box::new(detail));
        let obs = Observation {
            prep_ms: Some(3),
            ..Default::default()
        };
        let mut expected = rec.clone();
        expected.obs = Some(Box::new(obs.clone()));
        for outcome in [Outcome::Open, Outcome::Completed, Outcome::Settled] {
            let got = into_record(rec.clone(), outcome, None, obs.clone(), start, None, true);
            assert_eq!(got, expected);
        }
        rec.error = None;
        rec.err_source = None;
        expected = rec.clone();
        expected.upstream_status = None;
        expected.detail = Some(Box::new(ErrorDetail {
            attempts: rec.detail.as_ref().unwrap().attempts.clone(),
            ..Default::default()
        }));
        let got = into_record(
            rec,
            Outcome::Completed,
            None,
            Observation::default(),
            start,
            None,
            false,
        );
        assert_eq!(got, expected);
    }

    #[test]
    fn drop_appends_the_final_replay_outcome() {
        for error in [None, Some("usage_limit")] {
            let start = Instant::now();
            let mut rec = Record::new(7, Transport::Ws, "responses");
            rec.status = 200;
            rec.account = Some("last".into());
            rec.error = error.map(str::to_owned);
            let mut chain = crate::errors::Attempts::default();
            let mut first = crate::errors::attempt("first", "stream");
            first.code = Some("overloaded".into());
            first.action = crate::attempt::Next::Switch.into();
            chain.push(first);
            let rec = into_record(
                rec,
                Outcome::Settled,
                Some(chain),
                Observation::default(),
                start,
                None,
                false,
            );
            let attempts = rec.detail.unwrap().attempts.unwrap();
            assert_eq!(attempts[0]["action"], "switch");
            assert_eq!(attempts[1]["account"], "last");
            assert_eq!(attempts[1]["kind"], "stream");
            assert_eq!(
                attempts[1]["action"],
                if error.is_some() { "stop" } else { "ok" }
            );
            assert_eq!(attempts[1].get("code").and_then(Value::as_str), error);
        }
    }

    #[test]
    fn terminal_detection() {
        for ty in ["response.completed", "response.done", "error"] {
            assert!(is_terminal_type(ty));
        }
        let ty =
            event_type(r#"{"type":"response.output_text.delta","delta":"response.completed"}"#)
                .unwrap();
        assert!(!is_terminal_type(&ty));
        assert!(matches!(ty, Cow::Borrowed(_)));
        assert!(!is_output_event(
            br#"{"type":"response.metadata","note":"foo.delta"}"#
        ));
        assert!(is_output_event(br#"{"metadata":{"type":"response.completed"}, "type": "response.output_text.delta", "delta":"ok"}"#));
        assert_eq!(
            event_type(r#"{ "type": "error" }"#).as_deref(),
            Some("error")
        );
        assert_eq!(endpoint_of("/codex/responses/compact?x=1"), Some("compact"));
        assert_eq!(endpoint_of("/wham/usage"), None);
        let mut h = HeaderMap::new();
        for (k, v) in [
            ("x-codex-plan-type", "Free"),
            ("x-codex-primary-used-percent", "6"),
            ("x-codex-primary-window-minutes", "43200"),
            ("x-codex-primary-reset-at", "1794464253"),
            ("x-codex-secondary-used-percent", "0"),
            ("x-codex-secondary-window-minutes", "0"),
            ("x-codex-secondary-reset-after-seconds", "0"),
        ] {
            h.insert(k, v.parse().unwrap());
        }
        let q = quota_obs(&h).unwrap();
        assert_eq!(q.plan.as_deref(), Some("free"));
        assert_eq!(
            (q.p_pct, q.p_reset, q.p_window_min),
            (Some(6.0), Some(1794464253), Some(43200))
        );
        assert_eq!(
            (q.s_pct, q.s_reset),
            (None, None),
            "free plan's empty secondary dropped"
        );
        assert!(quota_obs(&HeaderMap::new()).is_none());
        // pro: no 5-hour window. The weekly one arrives in the primary slot; the slot is kept as
        // sent and `window_minutes` (not the position) tells the UI it is the weekly window.
        let mut h = HeaderMap::new();
        for (k, v) in [
            ("x-codex-plan-type", "pro"),
            ("x-codex-primary-used-percent", "30"),
            ("x-codex-primary-window-minutes", "10080"),
            ("x-codex-primary-reset-at", "1794464253"),
        ] {
            h.insert(k, v.parse().unwrap());
        }
        let q = quota_obs(&h).unwrap();
        assert_eq!((q.p_pct, q.p_window_min), (Some(30.0), Some(10080)));
        assert_eq!(
            (q.s_pct, q.s_window_min),
            (None, None),
            "no invented 5h window"
        );
        assert_eq!(
            (q.cr_flags, q.cr_balance),
            (None, None),
            "no credit headers"
        );
    }

    #[test]
    fn quota_obs_keeps_purchased_credits() {
        let mut h = HeaderMap::new();
        for (k, v) in [
            ("x-codex-primary-used-percent", "100"),
            ("x-codex-primary-window-minutes", "10080"),
            ("x-codex-primary-reset-at", "1794464253"),
            ("x-codex-credits-has-credits", "True"),
            ("x-codex-credits-unlimited", "false"),
            ("x-codex-credits-balance", " 812.5 "),
        ] {
            h.insert(k, v.parse().unwrap());
        }
        let q = quota_obs(&h).unwrap();
        assert_eq!(
            (q.cr_flags, q.cr_balance),
            (Some(ciallopa_usage::CR_HAS), Some(812.5))
        );
        // Like Codex: without both flags there is no credit snapshot.
        h.remove("x-codex-credits-unlimited");
        assert_eq!(quota_obs(&h).unwrap().cr_flags, None);
    }

    // ---------------- TDD red phase (P1-1): observed event names ----------------

    /// Codex event types the stream diagnostics name exactly (static strings, never the
    /// upstream's own text).
    #[test]
    fn stream_observation_names_new_codex_events() {
        for ty in [
            "response.custom_tool_call_input.delta",
            "response.custom_tool_call_input.done",
            "response.reasoning_summary_part.added",
            "response.reasoning_summary_part.done",
            "response.reasoning_summary_text.done",
            "response.interrupt.accepted",
            "response.interrupt.failed",
        ] {
            let text = format!(r#"{{"type":"{ty}"}}"#);
            let ws = crate::classify::classify(None, &text).ws_view(&text);
            assert_eq!(ws.ty.as_deref(), Some(ty));
            assert!(!ws.ends_ws_turn(), "{ty}");
            let sse = crate::classify::sse_observation(&text);
            assert_eq!(sse.ty.as_deref(), Some(ty));
            assert!(!is_terminal_type(ty), "{ty}");
            let mut obs = StreamObservation::new();
            obs.event(ty);
            assert_eq!(obs.last_event, Some(ty), "{ty}");
            assert_eq!(obs.events, 1, "{ty}");
        }
    }

    #[test]
    fn normalize_effort_maps_persistent_wire_alias_and_bounds_tokens() {
        for raw in ["disabled", "DISABLED", " disabled "] {
            assert_eq!(
                normalize_effort(raw).as_deref(),
                Some("persistent"),
                "{raw:?}"
            );
        }
        for raw in [
            "none",
            "minimal",
            "low",
            "medium",
            "high",
            "xhigh",
            "max",
            "ultra",
            "persistent",
        ] {
            assert_eq!(normalize_effort(raw).as_deref(), Some(raw), "{raw:?}");
        }
        assert_eq!(normalize_effort(""), None);
        assert_eq!(normalize_effort("   "), None);
        assert_eq!(normalize_effort(&"x".repeat(129)), None);
    }

    /// Guard: anything not on the list is still logged as `unknown`.
    #[test]
    fn stream_observation_keeps_unlisted_event_names_out_of_logs() {
        for ty in [
            "response.secret_custom_unlisted",
            "response.custom_tool_call_input.deltax",
            "response.interrupt",
            "",
        ] {
            let mut obs = StreamObservation::new();
            obs.event(ty);
            assert_eq!(obs.last_event, Some("unknown"), "{ty:?}");
        }
    }
}
