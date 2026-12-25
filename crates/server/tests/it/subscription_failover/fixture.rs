//! One scripted answer per account and call kind, and a client view of what came back.
use crate::support::{dial_ws, http_client, proxy_state, serve, units, FixedStore, Ws, TIME_UNIT};
use axum::extract::ws::{Message, WebSocketUpgrade};
use axum::http::HeaderMap;
use axum::response::Response;
use axum::routing::get;
use axum::{body::Body, Router};
use ciallopa_core::Router as _;
use ciallopa_core::*;
use ciallopa_routing::CpaRouter;
use futures::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio_tungstenite::tungstenite::{Error as WsError, Message as C};

pub const KEY: &str = "sk-cpa-0123456789abcdef";
pub const MODEL: &str = "gpt-5.5";
pub const MINUTE: u64 = 60;
pub const HOUR: u64 = 3600;
pub const FIVE_HOURS: u64 = 5 * HOUR;
pub const DAY: u64 = 24 * HOUR;
/// A recovery well inside the hold budget (`cooldown_wait_secs` = 20 units = 2 s).
pub const WITHIN_HOLD: Duration = Duration::from_secs(1);
const HOLD_UNITS: u32 = 20;
/// Ends `Reply::Hang` after 3 s. Long enough that a loaded machine never times out a real answer,
/// which would look like a network failure of that account.
const HEADER_TIMEOUT_UNITS: u32 = 30;

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Call {
    Http,
    Handshake,
    Turn,
    Usage,
}

#[derive(Clone)]
pub enum Reply {
    Answer {
        status: u16,
        headers: Vec<(String, String)>,
        body: String,
    },
    /// Never answers: the response header timeout ends the attempt as a network failure.
    Hang,
}

impl Reply {
    pub fn json(status: u16, body: Value) -> Self {
        Self::Answer {
            status,
            headers: vec![("content-type".into(), "application/json".into())],
            body: body.to_string(),
        }
    }
    /// SSE body, or the frames of one WebSocket turn.
    pub fn events(events: &[Value]) -> Self {
        Self::Answer {
            status: 200,
            headers: vec![("content-type".into(), "text/event-stream".into())],
            body: events.iter().map(|e| format!("data: {e}\n\n")).collect(),
        }
    }
    pub fn with(mut self, extra: &[(&str, String)]) -> Self {
        if let Self::Answer { headers, .. } = &mut self {
            headers.extend(extra.iter().map(|(k, v)| (k.to_string(), v.clone())));
        }
        self
    }
    pub fn served(account: &str) -> Self {
        Self::events(&served_events(account))
    }
}

pub fn served_events(account: &str) -> Vec<Value> {
    let id = format!("r-{account}");
    vec![
        json!({"type": "response.created", "response": {"id": id}}),
        json!({"type": "response.output_text.delta", "delta": "hi"}),
        json!({"type": "response.completed", "response": {"id": id}}),
    ]
}

/// A quota error that does not say when quota returns.
pub fn quota_error_without_reset() -> Value {
    json!({"type": "usage_limit_reached", "message": "The usage limit has been reached"})
}

pub fn quota_error(resets_in: u64) -> Value {
    json!({"type": "usage_limit_reached", "message": "The usage limit has been reached",
        "plan_type": "plus", "resets_at": unix_now() + resets_in, "resets_in_seconds": resets_in})
}

/// HTTP 429 of an exhausted subscription.
pub fn quota_429(resets_in: u64) -> Reply {
    Reply::json(429, json!({"error": quota_error(resets_in)}))
}

/// The same exhaustion reported inside a 200 stream before any output.
pub fn quota_in_stream(resets_in: u64) -> Reply {
    Reply::events(&[
        json!({"type": "response.created", "response": {"id": "r-limited"}}),
        json!({"type": "response.failed", "response": {"id": "r-limited", "error": quota_error(resets_in)}}),
    ])
}

pub fn server_error() -> Reply {
    Reply::json(
        500,
        json!({"error": {"code": "internal_error", "message": "try again"}}),
    )
}

/// `x-codex-{name}-*` headers of one usage window.
pub fn window_headers(name: &str, used: u32, minutes: u32, reset: u64) -> Vec<(String, String)> {
    let p = format!("x-codex-{name}");
    vec![
        (format!("{p}-used-percent"), used.to_string()),
        (format!("{p}-window-minutes"), minutes.to_string()),
        (format!("{p}-reset-at"), (unix_now() + reset).to_string()),
    ]
}

/// What an account's two usage windows say: (used percent, seconds to the reset).
#[derive(Clone, Copy, Debug)]
pub struct Meter {
    pub primary: (u32, u64),
    pub secondary: (u32, u64),
}

/// Primary and secondary window lengths, in minutes.
pub const WINDOW_MINUTES: [u32; 2] = [300, 10080];

impl Meter {
    /// Name, (used percent, seconds to the reset) and length in minutes of both windows.
    pub fn windows(&self) -> [(&'static str, (u32, u64), u32); 2] {
        [
            ("primary", self.primary, WINDOW_MINUTES[0]),
            ("secondary", self.secondary, WINDOW_MINUTES[1]),
        ]
    }
}

pub fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

type Script = Arc<Mutex<HashMap<(String, Call), Reply>>>;
type Hits = Arc<Mutex<Vec<Hit>>>;

/// One request as the upstream saw it.
struct Hit {
    account: String,
    call: Call,
    model: String,
    /// `b` was cooling down for [`MODEL`] at that moment.
    b_cooling: bool,
    /// It carried `if-none-match` or `if-modified-since`.
    conditional: bool,
}

pub struct Env {
    pub proxy: String,
    pub router: Arc<CpaRouter>,
    script: Script,
    hits: Hits,
}

/// `a` is always tried before `b`, `b` before `c`: fill-first over equal accounts, no affinity.
pub async fn env(accounts: &[&str]) -> Env {
    env_with_key(accounts, &format!(r#""{KEY}""#)).await
}

/// The same pool, seen through an API key that may only use `allowed`.
pub async fn env_allowing(accounts: &[&str], allowed: &str) -> Env {
    let key = format!(r#"{{ label = "k", key = "{KEY}", allowed_accounts = ["{allowed}"] }}"#);
    env_with_key(accounts, &key).await
}

/// The same pool, seen through an API key that may use `percent` of each quota cycle.
pub async fn env_sharing(accounts: &[&str], percent: u8) -> Env {
    let key = format!(r#"{{ label = "k", key = "{KEY}", quota_share_percent = {percent} }}"#);
    env_with_key(accounts, &key).await
}

async fn env_with_key(accounts: &[&str], key: &str) -> Env {
    let script = Script::default();
    let hits = Hits::default();
    let routing = Config::parse(&format!(
        "[routing]\nstrategy = \"fill-first\"\nsession_affinity = false\n\
         cooldown_wait_secs = {HOLD_UNITS}\n"
    ))
    .unwrap()
    .routing;
    let router = Arc::new(CpaRouter::new(routing.clone()));
    let answer = {
        let (script, hits, router) = (script.clone(), hits.clone(), router.clone());
        move |h: &HeaderMap, call: Call, model: String| {
            let account = h["chatgpt-account-id"]
                .to_str()
                .unwrap()
                .trim_start_matches("acct-")
                .to_string();
            hits.lock().unwrap().push(Hit {
                account: account.clone(),
                call,
                model,
                b_cooling: cooling(&router, "b"),
                conditional: ["if-none-match", "if-modified-since"]
                    .iter()
                    .any(|name| h.contains_key(*name)),
            });
            script
                .lock()
                .unwrap()
                .get(&(account.clone(), call))
                .cloned()
                .unwrap_or_else(|| Reply::served(&account))
        }
    };
    let (http, ws, usage) = (answer.clone(), answer.clone(), answer);
    let up =
        Router::new()
            .route(
                "/backend-api/codex/responses",
                get(move |h: HeaderMap, up: WebSocketUpgrade| async move {
                    let handshake = ws(&h, Call::Handshake, String::new());
                    let mut extra = vec![];
                    if let Reply::Answer {
                        status, headers, ..
                    } = &handshake
                    {
                        if *status != 200 {
                            return respond(handshake).await;
                        }
                        extra.clone_from(headers);
                    }
                    let mut response = up.on_upgrade(move |mut socket| async move {
                        while let Some(Ok(Message::Text(text))) = socket.recv().await {
                            let Reply::Answer { body, .. } = ws(&h, Call::Turn, model_of(&text))
                            else {
                                continue;
                            };
                            for frame in data_lines(&body) {
                                if socket
                                    .send(Message::Text(frame.to_string().into()))
                                    .await
                                    .is_err()
                                {
                                    return;
                                }
                            }
                        }
                    });
                    for (k, v) in extra.iter().filter(|(k, _)| k.starts_with("x-")) {
                        response.headers_mut().insert(
                            k.parse::<axum::http::HeaderName>().unwrap(),
                            v.parse().unwrap(),
                        );
                    }
                    response
                })
                .post(move |h: HeaderMap, body: String| async move {
                    respond(http(&h, Call::Http, model_of(&body))).await
                }),
            )
            .route(
                "/backend-api/wham/usage",
                get(move |h: HeaderMap| async move {
                    respond(usage(&h, Call::Usage, String::new())).await
                }),
            );
    let up = serve(up).await;
    let mut cfg = Config::parse(&format!(
        r#"
api_keys = [{key}]
upstream = "http://{up}/backend-api"
[upstream_opts]
compress_requests = false
response_header_timeout_secs = {HEADER_TIMEOUT_UNITS}
overload_retry_wait_secs = 0
"#
    ))
    .unwrap();
    cfg.routing = routing;
    assert!(WITHIN_HOLD < units(HOLD_UNITS) && TIME_UNIT < WITHIN_HOLD);
    let state = proxy_state(
        cfg,
        Arc::new(FixedStore::new(accounts)),
        router.clone(),
        None,
    );
    Env {
        proxy: serve(ciallopa::build_app(state)).await,
        router,
        script,
        hits,
    }
}

fn cooling(router: &CpaRouter, account: &str) -> bool {
    router
        .model_cooling_until(&account.into(), MODEL)
        .is_some_and(|until| until > SystemTime::now())
}

fn model_of(body: &str) -> String {
    serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| Some(v["model"].as_str()?.to_string()))
        .unwrap_or_default()
}

async fn respond(reply: Reply) -> Response {
    let Reply::Answer {
        status,
        headers,
        body,
    } = reply
    else {
        return std::future::pending().await;
    };
    let mut response = Response::builder().status(status);
    for (k, v) in headers {
        response = response.header(k, v);
    }
    response.body(Body::from(body)).unwrap()
}

fn data_lines(text: &str) -> impl Iterator<Item = &str> {
    text.lines().filter_map(|l| l.strip_prefix("data: "))
}

fn route(model: &str) -> RouteRequest {
    RouteRequest {
        model: model.into(),
        ..Default::default()
    }
}

impl Env {
    pub fn on(&self, account: &str, call: Call, reply: Reply) -> &Self {
        self.script
            .lock()
            .unwrap()
            .insert((account.into(), call), reply);
        self
    }

    /// The router already knows from an earlier request that the account is out of quota.
    pub fn exhausted(&self, account: &str, resets_in: u64) -> &Self {
        self.router.report(
            &route(MODEL),
            &account.into(),
            &Outcome::RateLimited {
                retry_after: Some(Duration::from_secs(resets_in)),
                usage_limit: true,
                quota: None,
            },
        );
        self
    }

    /// A capacity cooldown: the account still has quota. An empty model cools the account.
    pub fn busy(&self, account: &str, model: &str, cooldown: Duration) -> &Self {
        self.router.report(
            &route(model),
            &account.into(),
            &Outcome::Overloaded {
                streak: 1,
                base: cooldown,
                max: cooldown,
                cool: true,
                retry_after: None,
            },
        );
        self
    }

    pub fn window_used(&self, account: &str, used_percent: f64) -> &Self {
        self.router.observe_quota(
            &account.into(),
            &QuotaSnapshot {
                primary: Some(QuotaWindow {
                    used_percent,
                    window_minutes: Some(300),
                    resets_at: Some(SystemTime::now() + Duration::from_secs(FIVE_HOURS)),
                }),
                secondary: None,
                plan: None,
            },
            SystemTime::now(),
        );
        self
    }

    /// The router observed both windows of the account earlier.
    pub fn metered(&self, account: &str, meter: &Meter) -> &Self {
        let [primary, secondary] = meter.windows().map(|(_, (used, reset), minutes)| {
            Some(QuotaWindow {
                used_percent: used.into(),
                window_minutes: Some(minutes.into()),
                resets_at: Some(SystemTime::now() + Duration::from_secs(reset)),
            })
        });
        self.router.observe_quota(
            &account.into(),
            &QuotaSnapshot {
                primary,
                secondary,
                plan: None,
            },
            SystemTime::now(),
        );
        self
    }

    pub fn accounts_hit(&self, call: Call) -> Vec<String> {
        let hits = self.hits.lock().unwrap();
        hits.iter()
            .filter(|h| h.call == call)
            .map(|h| h.account.clone())
            .collect()
    }

    /// Accounts asked by any kind of call.
    pub fn all_accounts_hit(&self) -> Vec<String> {
        let hits = self.hits.lock().unwrap();
        hits.iter().map(|h| h.account.clone()).collect()
    }

    pub fn hit_with_model(&self, account: &str, model: &str) -> bool {
        let hits = self.hits.lock().unwrap();
        hits.iter()
            .any(|h| h.account == account && h.model == model)
    }

    pub fn sent_conditional_request(&self) -> bool {
        self.hits.lock().unwrap().iter().any(|h| h.conditional)
    }

    pub fn b_is_cooling(&self) -> bool {
        cooling(&self.router, "b")
    }

    /// The hold was really exercised: `b` was cooling when `a` was last asked, and no longer when
    /// `b` was. On a stalled machine this fails instead of passing without any wait.
    #[track_caller]
    pub fn assert_held_until_b_recovered(&self, call: Call) {
        let hits = self.hits.lock().unwrap();
        let b_cooling = |account: &str| {
            let hit = hits
                .iter()
                .rev()
                .find(|h| h.call == call && h.account == account);
            hit.map(|h| h.b_cooling)
        };
        assert_eq!(b_cooling("a"), Some(true), "fixture: b recovered too early");
        assert_eq!(b_cooling("b"), Some(false), "b was asked while cooling");
    }

    /// The account is cooled as a whole for about `seconds`.
    #[track_caller]
    pub fn assert_account_cooled_for(&self, account: &str, seconds: u64) {
        let left = self
            .router
            .cooling_until(&account.into())
            .and_then(|t| t.duration_since(SystemTime::now()).ok())
            .map_or(0, |d| d.as_secs());
        assert!(
            about(seconds).contains(&left),
            "I4 CooldownCoversQuota: {account} is used up for {seconds}s, but it cools for {left}s"
        );
    }

    pub async fn post(&self) -> Answer {
        self.post_model(MODEL).await
    }

    pub async fn post_model(&self, model: &str) -> Answer {
        let response = http_client()
            .post(format!("http://{}/v1/responses", self.proxy))
            .bearer_auth(KEY)
            .json(&json!({"model": model, "stream": true, "input": []}))
            .send();
        Answer::read(response).await
    }

    pub async fn get(&self, path: &str) -> Answer {
        self.get_with(path, &[]).await
    }

    pub async fn get_with(&self, path: &str, headers: &[(&str, &str)]) -> Answer {
        let mut request = http_client()
            .get(format!("http://{}{path}", self.proxy))
            .bearer_auth(KEY);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        Answer::read(request.send()).await
    }

    /// The WebSocket handshake: an open socket with its 101 headers, or the refusal.
    pub async fn dial(&self) -> Result<(Ws, HeaderMap), Answer> {
        match dial_ws(&self.proxy, KEY, &[]).await {
            Ok((ws, response)) => Ok((ws, response.headers().clone())),
            Err(WsError::Http(r)) => Err(Answer {
                status: r.status().as_u16(),
                headers: r.headers().clone(),
                text: String::from_utf8(r.body().clone().unwrap_or_default()).unwrap(),
            }),
            Err(e) => panic!("{e}"),
        }
    }

    pub async fn connect(&self) -> Ws {
        match self.dial().await {
            Ok((ws, _)) => ws,
            Err(refusal) => panic!("handshake refused: {refusal:?}"),
        }
    }

    /// The first request of a test may take most of a second on a loaded machine. Send it before
    /// starting a cooldown of [`WITHIN_HOLD`], which would otherwise end before `a` is asked.
    pub async fn warm_up_on_a(&self) {
        let first = self.post().await;
        first.assert_served("a");
    }

    /// A connection whose first turn was served by `a`.
    pub async fn connect_on_a(&self) -> Ws {
        let mut ws = self.connect().await;
        let first = turn(&mut ws, "").await;
        first.assert_served("a");
        ws
    }
}

/// One `response.create`, up to its end. A close frame shows as `status` 1000..=4999.
pub async fn turn(ws: &mut Ws, extra: &str) -> Answer {
    ws.send(C::text(format!(
        r#"{{"type":"response.create","model":"{MODEL}"{extra},"input":[]}}"#
    )))
    .await
    .unwrap();
    let mut answer = Answer {
        status: 200,
        headers: HeaderMap::new(),
        text: String::new(),
    };
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match ws.next().await.unwrap().unwrap() {
                C::Close(frame) => {
                    answer.status = frame.map_or(1005, |f| f.code.into());
                    return;
                }
                C::Text(frame) => {
                    answer.text.push_str(&format!("data: {frame}\n\n"));
                    let v: Value = serde_json::from_str(&frame).unwrap();
                    if matches!(
                        v["type"].as_str(),
                        Some("response.completed" | "response.failed" | "error")
                    ) {
                        answer.status = v["status"].as_u64().unwrap_or(200) as u16;
                        return;
                    }
                }
                _ => {}
            }
        }
    })
    .await
    .expect("the turn did not end");
    answer
}

/// A turn that lives on the upstream connection's previous response and cannot be replayed.
pub async fn incremental_turn(ws: &mut Ws) -> Answer {
    turn(ws, r#","previous_response_id":"r-a""#).await
}

/// What the client can observe of one request or turn.
#[derive(Debug)]
pub struct Answer {
    pub status: u16,
    pub headers: HeaderMap,
    pub text: String,
}

impl Answer {
    async fn read(
        response: impl std::future::Future<Output = reqwest::Result<reqwest::Response>>,
    ) -> Self {
        let r = tokio::time::timeout(Duration::from_secs(10), response)
            .await
            .expect("no response")
            .unwrap();
        Self {
            status: r.status().as_u16(),
            headers: r.headers().clone(),
            text: r.text().await.unwrap(),
        }
    }

    /// The JSON body, which must be one.
    #[track_caller]
    pub fn json(&self) -> Value {
        serde_json::from_str(&self.text).unwrap_or_else(|e| panic!("not JSON ({e}): {self:?}"))
    }

    /// The JSON body, or every event of a stream. Anything else fails the test.
    #[track_caller]
    pub fn values(&self) -> Vec<Value> {
        if let Ok(v) = serde_json::from_str(&self.text) {
            return vec![v];
        }
        let values: Vec<_> = data_lines(&self.text)
            .map(|l| serde_json::from_str(l).unwrap_or_else(|e| panic!("{e} in event {l:?}")))
            .collect();
        assert!(
            !values.is_empty() || self.text.is_empty(),
            "neither JSON nor events: {self:?}"
        );
        values
    }

    fn errors(&self) -> Vec<Value> {
        self.values()
            .iter()
            .flat_map(|v| [v.get("error"), v.pointer("/response/error")])
            .flatten()
            .filter(|e| e.is_object())
            .cloned()
            .collect()
    }

    /// The only error of the answer, with a message for the user.
    #[track_caller]
    fn error(&self) -> Value {
        let errors = self.errors();
        assert_eq!(errors.len(), 1, "one error expected: {self:?}");
        let message = errors[0]["message"].as_str();
        assert!(message.is_some_and(|m| !m.is_empty()), "{self:?}");
        errors[0].clone()
    }

    /// Account that completed the response.
    pub fn served_by(&self) -> Option<&str> {
        ["a", "b", "c"].into_iter().find(|a| {
            self.values().iter().any(|v| {
                v["type"] == "response.completed" && v["response"]["id"] == format!("r-{a}")
            })
        })
    }

    /// A 200 with exactly the business events of `account`, in order. Only usage events may
    /// come in between.
    #[track_caller]
    pub fn assert_served(&self, account: &str) {
        assert_eq!(self.status, 200, "{self:?}");
        let mut events = self.values();
        events.retain(|e| e["type"] != "codex.rate_limits");
        assert_eq!(events, served_events(account), "{self:?}");
    }

    pub fn is_quota_error(&self) -> bool {
        self.errors()
            .iter()
            .any(|e| [&e["type"], &e["code"]].contains(&&json!("usage_limit_reached")))
    }

    /// Every time the error tells the client to stay away, in seconds: `retry-after(-ms)` of the
    /// HTTP response or of a WebSocket error frame, and the reset in the error itself.
    #[track_caller]
    pub fn advertised_recoveries(&self) -> Vec<(&'static str, u64)> {
        let parse = |v: &str| -> u64 { v.parse().unwrap_or_else(|_| panic!("{v:?}: {self:?}")) };
        let mut headers: Vec<_> = self
            .headers
            .iter()
            .filter(|(k, _)| k.as_str().starts_with("retry-after"))
            .map(|(k, v)| (k.to_string(), v.to_str().unwrap().to_string()))
            .collect();
        for frame in self.values().iter().filter(|v| v["type"] == "error") {
            for (k, v) in frame["headers"].as_object().into_iter().flatten() {
                let v = v.as_str().map_or_else(|| v.to_string(), Into::into);
                headers.push((k.to_ascii_lowercase(), v));
            }
        }
        let mut told = vec![];
        for (k, v) in headers {
            match k.as_str() {
                "retry-after" => told.push(("retry-after", parse(&v))),
                "retry-after-ms" => told.push(("retry-after-ms", parse(&v).div_ceil(1000))),
                _ => {}
            }
        }
        for e in self.errors() {
            for name in ["resets_in_seconds", "resets_at"] {
                let Some(v) = e.get(name).filter(|v| !v.is_null()) else {
                    continue;
                };
                let v = v.as_u64().unwrap_or_else(|| panic!("{name}: {self:?}"));
                told.push(match name {
                    "resets_at" => (name, v.saturating_sub(unix_now())),
                    _ => (name, v),
                });
            }
        }
        told
    }

    /// I1: some account is usable, so this must not say the usage limit was reached.
    #[track_caller]
    pub fn assert_not_a_quota_error(&self, usable: &str) {
        assert!(
            !self.is_quota_error(),
            "I1 NoQuotaErrorWhileUsable: {usable}, but the client got status {} with \
             usage_limit_reached, recovery {:?}",
            self.status,
            self.advertised_recoveries()
        );
    }

    /// I1: a failure the client should simply retry, with no word of a quota or of `r-limited`.
    /// `code` is null for a gateway failure.
    #[track_caller]
    pub fn assert_transient(&self, status: u16, code: Value, usable: &str) {
        self.assert_not_a_quota_error(usable);
        assert_eq!(self.status, status, "{usable}: {self:?}");
        assert_eq!(self.error()["code"], code, "{usable}: {self:?}");
        for leak in ["r-limited", "response.failed", "usage limit", "resets_"] {
            assert!(!self.text.contains(leak), "{leak} leaked: {self:?}");
        }
        let told = self.advertised_recoveries();
        assert!(told.iter().all(|(_, t)| *t <= MINUTE), "{told:?}: {self:?}");
    }

    /// I2: every advertised time is the pool's first recovery, and `required` ones are there.
    #[track_caller]
    fn assert_recovery(&self, first: u64, required: &[&str]) {
        let told = self.advertised_recoveries();
        for name in required {
            assert!(
                told.iter().any(|(k, _)| k == name),
                "no {name} in {told:?}: {self:?}"
            );
        }
        assert!(
            told.iter().all(|(_, t)| about(first).contains(t)),
            "I2 RecoveryIsPoolMin: the pool first recovers in {first}s, but the client was told \
             {told:?} (status {})",
            self.status
        );
    }

    /// A usage-limit error with the reset in `first` seconds, whatever carries it.
    #[track_caller]
    pub fn assert_usage_limit(&self, first: u64) {
        assert!(self.served_by().is_none(), "{self:?}");
        assert_eq!(self.error()["type"], "usage_limit_reached", "{self:?}");
        self.assert_recovery(first, &["resets_in_seconds", "resets_at"]);
    }

    /// I2: every account is out of quota and the first one resets in `first` seconds.
    #[track_caller]
    pub fn assert_pool_used_up(&self, first: u64) {
        assert_eq!(self.status, 429, "{self:?}");
        self.assert_usage_limit(first);
    }

    /// I2: the first account to recover, in `first` seconds, is only short of capacity.
    #[track_caller]
    pub fn assert_pool_overloaded(&self, first: u64) {
        assert_eq!(self.status, 503, "{self:?}");
        assert_eq!(self.error()["code"], "server_is_overloaded", "{self:?}");
        self.assert_not_a_quota_error("an account has quota");
        self.assert_recovery(first, &["retry-after", "retry-after-ms"]);
        let told = self.advertised_recoveries();
        assert!(told.iter().all(|t| t.1 == told[0].1), "{told:?}: {self:?}");
        assert!(told.iter().all(|t| !t.0.starts_with("resets")), "{told:?}");
    }
}

/// `seconds` measured a moment later, by clocks that may differ a little.
pub fn about(seconds: u64) -> std::ops::RangeInclusive<u64> {
    seconds.saturating_sub(30)..=seconds + 5
}
