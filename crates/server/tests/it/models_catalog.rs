use super::support::{http_client, proxy_state, serve, units, FixedStore};
use axum::body::Body;
use axum::extract::{State, WebSocketUpgrade};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use ciallopa_core::{Account, Config, Outcome, RouteRequest, Router as _};
use ciallopa_routing::CpaRouter;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::Write;
use std::sync::{Arc, Mutex};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

const KEY: &str = "sk-cpa-0123456789abcdef";
const MODELS: &str = "/v1/models";
const RESPONSES: &str = "/v1/responses";
const PRO_MODEL: &str = "pro-exclusive";

enum Catalog {
    Models {
        plan: Option<&'static str>,
        models: Value,
    },
    Status(StatusCode),
    Pending,
}

fn catalog(plan: Option<&'static str>, models: Value) -> Catalog {
    Catalog::Models { plan, models }
}

fn single(slug: &str) -> Catalog {
    catalog(None, json!([{ "slug": slug }]))
}

#[derive(Default)]
struct Mock {
    catalogs: HashMap<String, Catalog>,
    models_hits: Mutex<Vec<(String, HeaderMap)>>,
    response_hits: Mutex<Vec<String>>,
}

fn account_id(headers: &HeaderMap) -> &str {
    headers["chatgpt-account-id"]
        .to_str()
        .unwrap()
        .strip_prefix("acct-")
        .unwrap()
}

async fn upstream_models(State(mock): State<Arc<Mock>>, headers: HeaderMap) -> Response {
    let id = account_id(&headers);
    mock.models_hits
        .lock()
        .unwrap()
        .push((id.to_owned(), headers.clone()));
    match &mock.catalogs[id] {
        Catalog::Pending => std::future::pending().await,
        Catalog::Status(status) => status.into_response(),
        Catalog::Models { plan, models } => {
            let mut response = Response::builder();
            if let Some(plan) = plan {
                response = response.header("x-codex-plan-type", *plan);
            }
            let body = json!({ "models": models }).to_string();
            if headers.get("accept-encoding").is_some_and(|v| v == "gzip") {
                let mut gzip = flate2::write::GzEncoder::new(Vec::new(), Default::default());
                gzip.write_all(body.as_bytes()).unwrap();
                response
                    .header("content-encoding", "gzip")
                    .body(Body::from(gzip.finish().unwrap()))
                    .unwrap()
            } else {
                response.body(Body::from(body)).unwrap()
            }
        }
    }
}

async fn upstream_sse(State(mock): State<Arc<Mock>>, headers: HeaderMap) -> Response {
    mock.response_hits
        .lock()
        .unwrap()
        .push(account_id(&headers).into());
    Response::builder()
        .header("content-type", "text/event-stream")
        .header("x-models-etag", "account-tag")
        .header("x-codex-turn-state", "test-turn")
        .body(Body::from(
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"ok\"}\n\n\
             data: {\"type\":\"response.completed\",\"response\":{\"id\":\"r\"}}\n\n",
        ))
        .unwrap()
}

async fn upstream_ws(ws: WebSocketUpgrade) -> Response {
    let mut response = ws.on_upgrade(|mut socket| async move {
        while socket.recv().await.is_some_and(|message| message.is_ok()) {}
    });
    response
        .headers_mut()
        .insert("x-models-etag", HeaderValue::from_static("account-tag"));
    response
        .headers_mut()
        .insert("x-codex-turn-state", HeaderValue::from_static("test-turn"));
    response
}

fn account(id: &str, plan: &str, priority: i32) -> Account {
    Account {
        id: id.into(),
        email: None,
        chatgpt_account_id: Some(format!("acct-{id}")),
        plan_type: Some(plan.into()),
        priority,
        weight: 1,
        disabled: false,
    }
}

struct Env {
    proxy: String,
    router: Arc<CpaRouter>,
    store: Arc<FixedStore>,
    mock: Arc<Mock>,
}

impl Env {
    async fn new(fixtures: Vec<(Account, Catalog)>) -> Self {
        let store = Arc::new(FixedStore::with_accounts(
            fixtures
                .iter()
                .map(|(account, _)| account.clone())
                .collect(),
        ));
        let mock = Arc::new(Mock {
            catalogs: fixtures.into_iter().map(|(a, c)| (a.id, c)).collect(),
            ..Default::default()
        });
        let upstream = serve(
            axum::Router::new()
                .route("/backend-api/codex/models", get(upstream_models))
                .route(
                    "/backend-api/codex/responses",
                    post(upstream_sse).get(upstream_ws),
                )
                .with_state(mock.clone()),
        )
        .await;
        let config = Config::parse(&format!(
            "api_keys = [\"{KEY}\"]\nupstream = \"http://{upstream}/backend-api\"\n[routing]\nstrategy = \"fill-first\"\n"
        ))
        .unwrap();
        let router = Arc::new(CpaRouter::new(config.routing.clone()));
        let state = proxy_state(config, store.clone(), router.clone(), None);
        // Cold per-account TLS client construction competes with the parallel integration
        // suite. Leave room for setup without giving the intentionally hung socket a reply.
        let mut config = (*state.config.load()).clone();
        config.upstream_opts.time_unit = units(5);
        state.config.store(config);
        let proxy = serve(ciallopa::build_app(state)).await;
        Self {
            proxy,
            router,
            store,
            mock,
        }
    }

    fn get(&self, path: &str) -> reqwest::RequestBuilder {
        http_client()
            .get(format!("http://{}{path}", self.proxy))
            .bearer_auth(KEY)
    }

    async fn models(&self) -> Value {
        self.get(MODELS)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap()
    }

    async fn responses(&self, model: &str) -> reqwest::Response {
        http_client()
            .post(format!("http://{}{RESPONSES}", self.proxy))
            .bearer_auth(KEY)
            .json(&json!({ "model": model, "stream": true }))
            .send()
            .await
            .unwrap()
    }

    fn model_accounts(&self) -> Vec<String> {
        let mut ids: Vec<_> = self
            .mock
            .models_hits
            .lock()
            .unwrap()
            .iter()
            .map(|(id, _)| id.clone())
            .collect();
        ids.sort_unstable();
        ids
    }

    fn report(&self, id: &str, outcome: Outcome) {
        self.router
            .report(&RouteRequest::default(), &id.into(), &outcome);
    }
}

#[tokio::test]
async fn unions_all_plans_regardless_of_routing_priority() {
    let e = Env::new(vec![
        (account("free", "free", 20), single("free-model")),
        (account("plus", "plus", 10), single("plus-model")),
        (account("pro", "pro", 0), single("pro-model")),
    ])
    .await;
    assert_eq!(e.model_accounts(), Vec::<String>::new());
    assert_eq!(
        e.models().await,
        json!({"models":[{"slug":"pro-model"},{"slug":"plus-model"},{"slug":"free-model"}]}),
    );
    assert_eq!(e.model_accounts(), ["free", "plus", "pro"]);
}

#[tokio::test]
async fn merges_duplicate_slugs_using_plan_precedence_and_stable_priority() {
    let e = Env::new(vec![
        (
            account("a", "pro", 10),
            catalog(
                Some("PLUS"),
                json!([
                    {"slug":"shared", "name":"Plus", "supported_in_api":true, "visibility":"list",
                     "priority":1, "service_tiers":[{"id":"fast","source":"plus"},{"id":"standard"}],
                     "additional_speed_tiers":["fast","turbo"],
                     "supported_reasoning_levels":[{"effort":"high","source":"plus"},{"effort":"low"}]},
                    {"slug":"plus-next","priority":1},
                    {"slug":" "}, {"slug":""}, {"name":"missing"}, 1
                ]),
            ),
        ),
        (
            account("z", "free", 0),
            catalog(
                Some("PRO"),
                json!([
                    {"slug":"shared", "name":"Pro", "custom":{"keep":true}, "supported_in_api":false,
                     "visibility":"hidden", "priority":3, "service_tiers":[{"id":"fast","source":"pro"}],
                     "additional_speed_tiers":["fast"], "supported_reasoning_levels":[{"effort":"high","source":"pro"}]},
                    {"slug":"shared"},
                    {"slug":"pro-next","priority":1},
                    {"slug":"no-priority"}
                ]),
            ),
        ),
    ])
    .await;
    assert_eq!(
        e.models().await,
        json!({"models":[
            {"slug":"shared", "name":"Pro", "custom":{"keep":true}, "supported_in_api":false,
             "visibility":"list", "priority":1, "service_tiers":[{"id":"fast","source":"pro"},{"id":"standard"}],
             "additional_speed_tiers":["fast","turbo"], "supported_reasoning_levels":[{"effort":"high","source":"pro"},{"effort":"low"}]},
            {"slug":"pro-next","priority":1},
            {"slug":"plus-next","priority":1},
            {"slug":"no-priority"}
        ]}),
    );
    assert_eq!(e.router.observed_plan(&"z".into()).as_deref(), Some("pro"));
}

#[tokio::test]
async fn retains_quota_cooled_catalogs_and_skips_unusable_or_failed_accounts() {
    let mut disabled = account("disabled", "pro", 10);
    disabled.disabled = true;
    let e = Env::new(vec![
        (disabled, single("disabled")),
        (account("relogin", "pro", 10), single("relogin")),
        (account("auth", "pro", 10), single("auth")),
        (account("payment", "pro", 10), single("payment")),
        (account("workspace", "pro", 10), single("workspace")),
        (account("quota", "pro", 10), single("quota")),
        (account("slow", "pro", 10), Catalog::Pending),
        (
            account("error", "pro", 10),
            Catalog::Status(StatusCode::INTERNAL_SERVER_ERROR),
        ),
        (account("healthy", "plus", 0), single("healthy")),
    ])
    .await;
    e.store.relogin.lock().unwrap().insert("relogin".into());
    e.report("auth", Outcome::AuthFailed);
    for (id, deactivated) in [("payment", false), ("workspace", true)] {
        e.report(
            id,
            Outcome::PaymentRequired {
                deactivated,
                cooldown: units(600),
            },
        );
    }
    e.report(
        "quota",
        Outcome::RateLimited {
            retry_after: Some(units(600)),
            usage_limit: true,
            quota: None,
        },
    );
    let body = tokio::time::timeout(units(50), e.models()).await.unwrap();
    assert_eq!(
        body,
        json!({"models":[{"slug":"quota"},{"slug":"healthy"}]})
    );
    assert_eq!(e.model_accounts(), ["error", "healthy", "quota", "slow"]);

    e.store.update(|accounts| {
        for a in accounts {
            a.disabled = true;
        }
    });
    let response = e.get(MODELS).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(e.model_accounts(), ["error", "healthy", "quota", "slow"]);
}

#[tokio::test]
async fn catalog_deadline_returns_healthy_models_across_multiple_fetch_batches() {
    let mut fixtures = vec![(account("healthy", "pro", 0), single("healthy"))];
    fixtures.extend((0..9).map(|i| (account(&format!("slow-{i}"), "pro", 0), Catalog::Pending)));
    let e = Env::new(fixtures).await;

    // The proxy deadline is 4 × units(5). Allow transport overhead, but not two
    // complete 3 × units(5) per-account timeout windows.
    let response = tokio::time::timeout(units(25), e.get(MODELS).send())
        .await
        .expect("catalog refresh exceeded its overall time budget")
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.json::<Value>().await.unwrap(),
        json!({"models":[{"slug":"healthy"}]}),
    );
}

#[tokio::test]
async fn validators_are_local_and_cache_tracks_originator_accounts_and_plan() {
    let e = Env::new(vec![
        (
            account("a", "free", 0),
            catalog(Some("plus"), json!([{"slug":"a"}])),
        ),
        (account("b", "free", 0), single("b")),
    ])
    .await;
    let initial = e
        .get(MODELS)
        .header("originator", "cli-a")
        .header("if-none-match", "\"irrelevant\"")
        .header("if-modified-since", "Sat, 01 Jan 2000 00:00:00 GMT")
        .send()
        .await
        .unwrap();
    assert_eq!(initial.status(), 200);
    assert_eq!(initial.headers()["content-type"], "application/json");
    assert!(!initial.headers().contains_key("content-encoding"));
    let tag = initial.headers()["etag"].to_str().unwrap().to_owned();
    assert!(tag.starts_with("W/\""));
    assert_eq!(
        initial.json::<Value>().await.unwrap()["models"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    for (_, headers) in e.mock.models_hits.lock().unwrap().iter() {
        assert!(!headers.contains_key("if-none-match"));
        assert!(!headers.contains_key("if-modified-since"));
        assert_eq!(headers["accept-encoding"], "gzip");
    }

    let cached = e
        .get("/backend-api/codex/models")
        .header("originator", "cli-a")
        .header("if-none-match", format!("\"other,tag\", {}", &tag[2..]))
        .send()
        .await
        .unwrap();
    assert_eq!(cached.status(), 304);
    assert_eq!(cached.headers()["etag"], tag);
    assert!(cached.bytes().await.unwrap().is_empty());
    assert_eq!(e.model_accounts(), ["a", "b"]);

    let new_origin = e
        .get(MODELS)
        .header("originator", "cli-b")
        .header("if-none-match", &tag)
        .send()
        .await
        .unwrap();
    assert_eq!(
        new_origin.status(),
        304,
        "also matches a freshly aggregated body"
    );
    assert_eq!(new_origin.headers()["etag"], tag);
    assert!(new_origin.bytes().await.unwrap().is_empty());
    assert_eq!(e.model_accounts(), ["a", "a", "b", "b"]);

    e.router.observe_plan(&"b".into(), "pro");
    let changed = e
        .get(MODELS)
        .header("originator", "cli-a")
        .send()
        .await
        .unwrap();
    assert_eq!(changed.headers()["content-type"], "application/json");
    assert_ne!(changed.headers()["etag"], tag);
    assert_eq!(
        changed.json::<Value>().await.unwrap(),
        json!({"models":[{"slug":"b"},{"slug":"a"}]})
    );
    assert_eq!(e.model_accounts(), ["a", "a", "a", "b", "b", "b"]);

    e.store.update(|accounts| accounts.retain(|a| a.id == "a"));
    let changed = e
        .get(MODELS)
        .header("originator", "cli-a")
        .header("if-none-match", &tag)
        .send()
        .await
        .unwrap();
    assert_eq!(changed.status(), 200);
    assert_ne!(changed.headers()["etag"], tag);
    assert_eq!(
        changed.json::<Value>().await.unwrap(),
        json!({"models":[{"slug":"a"}]})
    );
    assert_eq!(e.model_accounts(), ["a", "a", "a", "a", "b", "b", "b"]);
}

#[tokio::test]
async fn sse_and_websocket_handshake_do_not_leak_account_models_etag() {
    let e = Env::new(vec![(account("a", "plus", 0), single("a"))]).await;
    let sse = e.responses("a").await;
    assert_eq!(sse.status(), 200);
    assert_eq!(sse.headers()["content-type"], "text/event-stream");
    assert!(!sse.headers().contains_key("x-models-etag"));
    assert_eq!(sse.headers()["x-codex-turn-state"], "test-turn");
    assert!(sse.text().await.unwrap().contains("response.completed"));

    let mut request = format!("ws://{}{RESPONSES}", e.proxy)
        .into_client_request()
        .unwrap();
    request
        .headers_mut()
        .insert("authorization", format!("Bearer {KEY}").parse().unwrap());
    let (mut ws, handshake) = tokio_tungstenite::connect_async(request).await.unwrap();
    assert_eq!(handshake.status(), 101);
    assert!(!handshake.headers().contains_key("x-models-etag"));
    assert_eq!(handshake.headers()["x-codex-turn-state"], "test-turn");
    ws.close(None).await.unwrap();
}

#[tokio::test]
async fn catalogs_are_soft_cold_routing_hints_and_are_cleared_on_plan_change_or_forget() {
    let mut fixtures: Vec<_> = ["plus-1", "plus-2", "plus-3", "plus-4"]
        .into_iter()
        .map(|id| (account(id, "plus", 10), single("shared")))
        .collect();
    fixtures.push((
        account("pro", "pro", 0),
        catalog(Some("pro"), json!([{"slug":"shared"}, {"slug":PRO_MODEL}])),
    ));
    let e = Env::new(fixtures).await;
    assert_eq!(
        e.models().await["models"],
        json!([{"slug":"shared"},{"slug":PRO_MODEL}])
    );

    async fn routed(e: &Env, model: &str, expected: &str) {
        assert!(e.mock.response_hits.lock().unwrap().is_empty());
        let response = e.responses(model).await;
        assert_eq!(response.status(), 200);
        assert!(response
            .text()
            .await
            .unwrap()
            .contains("response.completed"));
        assert_eq!(
            std::mem::take(&mut *e.mock.response_hits.lock().unwrap()),
            [expected],
            "first and only attempt for {model}"
        );
    }

    routed(&e, PRO_MODEL, "pro").await;
    routed(&e, "hidden-not-in-catalog", "plus-1").await;
    routed(&e, "unknown", "plus-1").await;

    let pro = "pro".to_string();
    e.report(
        &pro,
        Outcome::RateLimited {
            retry_after: Some(units(600)),
            usage_limit: true,
            quota: None,
        },
    );
    routed(&e, PRO_MODEL, "plus-1").await;
    assert!(e.router.clear_quota_cooldown(&pro));
    routed(&e, PRO_MODEL, "pro").await;

    e.router.observe_plan(&pro, "plus");
    routed(&e, PRO_MODEL, "plus-1").await;
    e.models().await;
    routed(&e, PRO_MODEL, "pro").await;

    e.router.forget_account(&pro);
    assert_eq!(e.router.observed_plan(&pro), None);
    routed(&e, PRO_MODEL, "plus-1").await;
}
