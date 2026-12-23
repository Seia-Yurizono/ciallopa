//! Black-box contracts for management users (setup, sessions, three-tier roles, root
//! invisibility), hard plane separation between UI sessions and API keys, and the API key
//! subscription allowlist (`allowed_accounts`) across routing, `/v1/models`, exempt routes,
//! WebSocket turns and `/admin/v1/keys/status`.
//!
//! Design: `docs/plans/user-auth-and-key-allowlist.md` (§2, §3, §8); matrix:
//! `docs/plans/user-auth-and-key-allowlist-tests.md`. Every fixture keeps `ui.users_path`
//! (and `HOME` for CLI runs) inside its own temp directory, so no test touches the real
//! `~/.ciallopa/users.db`.
#![allow(clippy::unwrap_used)]
use super::support::{app_state, completed, dial_ws, http_client, serve, Ws};
use axum::extract::ws::{Message as UpMsg, WebSocketUpgrade};
use axum::http::{HeaderMap, Uri};
use axum::response::Response;
use axum::routing::{get, post};
use axum::{body::Body, Router};
use ciallopa::settings::Settings;
use ciallopa_core::Router as _;
use ciallopa_core::{Config, QuotaSnapshot, QuotaWindow};
use futures::{SinkExt, StreamExt};
use reqwest::Method;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};
use tokio_tungstenite::tungstenite::Message as C;

/// Distinctive root username: any occurrence in a non-root response is a leak.
const ROOT: &str = "zz-root-7f3a";
const ROOT_PW: &str = "Root-Passw0rd-7f3a";
const OPEN: &str = "sk-cpa-open-0123456789abcdef";
const ONLY_B: &str = "sk-cpa-only-b-0123456789abcdef";
const GHOST: &str = "sk-cpa-ghost-0123456789abcdef";
const CAPPED: &str = "sk-cpa-capped-0123456789abcdef";
const LEGACY: &str = "sk-cpa-legacy-admin-0123456789";
const MODEL: &str = "gpt-5.5";
const INSUFFICIENT: &str = "insufficient_role";
const UNAVAILABLE: &str = "key_subscriptions_unavailable";

// ---------------------------------------------------------------------------------------
// Fixture
// ---------------------------------------------------------------------------------------

/// One upstream observation: what was hit (`http`, `handshake`, `turn`, `ws-closed`,
/// `models`, or the raw path for anything else) and by which account.
type Hits = Arc<Mutex<Vec<(String, String)>>>;

fn account_of(h: &HeaderMap) -> String {
    h.get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer tok-"))
        .unwrap_or("?")
        .to_string()
}

fn push(hits: &Hits, kind: &str, account: &str) {
    hits.lock()
        .unwrap()
        .push((kind.to_string(), account.to_string()));
}

async fn upstream(hits: Hits) -> String {
    let (h1, h2, h3, h4) = (hits.clone(), hits.clone(), hits.clone(), hits);
    let app = Router::new()
        .route(
            "/backend-api/codex/responses",
            post(move |h: HeaderMap| async move {
                let a = account_of(&h);
                push(&h1, "http", &a);
                Response::builder()
                    .header("content-type", "text/event-stream")
                    .body(Body::from(format!(
                        "data: {{\"type\":\"response.created\",\"response\":{{\"id\":\"r-{a}\"}}}}\n\n\
                         data: {{\"type\":\"response.completed\",\"response\":{{\"id\":\"r-{a}\"}}}}\n\n"
                    )))
                    .unwrap()
            })
            .get(move |h: HeaderMap, ws: WebSocketUpgrade| async move {
                let a = account_of(&h);
                push(&h2, "handshake", &a);
                let log = h2.clone();
                ws.on_upgrade(move |mut socket| async move {
                    while let Some(Ok(m)) = socket.recv().await {
                        let UpMsg::Text(_) = m else { continue };
                        push(&log, "turn", &a);
                        let created =
                            format!(r#"{{"type":"response.created","response":{{"id":"r-{a}"}}}}"#);
                        for frame in [created, completed(&format!("r-{a}"))] {
                            if socket.send(UpMsg::Text(frame.into())).await.is_err() {
                                break;
                            }
                        }
                    }
                    push(&log, "ws-closed", &a);
                })
            }),
        )
        .route(
            "/backend-api/codex/models",
            get(move |h: HeaderMap| async move {
                let a = account_of(&h);
                push(&h3, "models", &a);
                axum::Json(json!({"models": [{"slug": format!("model-only-{a}")}]}))
            }),
        )
        .fallback(move |h: HeaderMap, uri: Uri| async move {
            push(&h4, uri.path(), &account_of(&h));
            if uri.path().ends_with("/cdn-cgi/trace") {
                Response::new(Body::from("h=x\nip=192.0.2.1\nloc=JP\ncolo=NRT\n"))
            } else {
                Response::builder()
                    .header("content-type", "application/json")
                    .body(Body::from("{}"))
                    .unwrap()
            }
        });
    serve(app).await
}

/// Paths and per-test sections of the generated config file.
struct Layout {
    up: String,
    auth: PathBuf,
    usage_db: PathBuf,
    users: PathBuf,
    routing: String,
    ui: String,
}

impl Layout {
    fn text(&self, keys: &str) -> String {
        format!(
            "api_keys = [{keys}]\nupstream = \"http://{}/backend-api\"\nauth_dir = \"{}\"\n\n\
             [routing]\nstrategy = \"fill-first\"\ncooldown_wait_secs = 0\n{}\n\n\
             [usage]\nenabled = true\npath = \"{}\"\n\n\
             [ui]\nusers_path = \"{}\"\n{}\n",
            self.up,
            self.auth.display(),
            self.routing,
            self.usage_db.display(),
            self.users.display(),
            self.ui,
        )
    }
}

struct Env {
    proxy: String,
    path: PathBuf,
    layout: Layout,
    settings: Arc<Settings>,
    router: Arc<ciallopa_routing::CpaRouter>,
    usage: Arc<ciallopa_usage::Recorder>,
    hits: Hits,
    _dir: tempfile::TempDir,
}

/// Staff accounts created by [`Env::staff`]: cookies and passwords.
struct Staff {
    root: String,
    ada: String,
    vic: String,
    vic_pw: String,
}

struct Resp {
    status: u16,
    headers: reqwest::header::HeaderMap,
    text: String,
}

impl Resp {
    fn json(&self) -> Value {
        serde_json::from_str(&self.text).unwrap_or(Value::Null)
    }
    /// `ciallopa_session=<token>` from `Set-Cookie`.
    fn cookie(&self) -> String {
        let v = self
            .headers
            .get("set-cookie")
            .unwrap_or_else(|| panic!("no Set-Cookie: {} {}", self.status, self.text))
            .to_str()
            .unwrap();
        let pair = v.split_once(';').map_or(v, |p| p.0).to_string();
        assert!(pair.starts_with("ciallopa_session="), "{v}");
        pair
    }
    fn code(&self) -> Value {
        self.json()["error"]["code"].clone()
    }
}

async fn send(rb: reqwest::RequestBuilder) -> Resp {
    let r = rb.send().await.unwrap();
    let status = r.status().as_u16();
    let headers = r.headers().clone();
    let text = r.text().await.unwrap();
    Resp {
        status,
        headers,
        text,
    }
}

impl Env {
    /// Accounts `a` and `b` (file store), usage on, fill-first routing, UI users in the temp
    /// directory. `keys` is the body of the `api_keys` array.
    async fn new(keys: &str) -> Env {
        Self::with(keys, "", "").await
    }

    async fn with(keys: &str, routing: &str, ui: &str) -> Env {
        let dir = tempfile::tempdir().unwrap();
        let auth = dir.path().join("auths");
        std::fs::create_dir_all(&auth).unwrap();
        for id in ["a", "b"] {
            std::fs::write(
                auth.join(format!("{id}.json")),
                json!({"type":"codex","email":format!("{id}@example.invalid"),
                    "access_token":format!("tok-{id}"),"account_id":format!("acct-{id}")})
                .to_string(),
            )
            .unwrap();
        }
        let hits = Hits::default();
        let layout = Layout {
            up: upstream(hits.clone()).await,
            auth,
            usage_db: dir.path().join("usage.db"),
            users: dir.path().join("state").join("users.db"),
            routing: routing.to_string(),
            ui: ui.to_string(),
        };
        let path = dir.path().join("config.toml");
        std::fs::write(&path, layout.text(keys)).unwrap();
        let cfg = Config::load(&path).unwrap();
        let router = Arc::new(ciallopa_routing::CpaRouter::new(cfg.routing.clone()));
        let usage = ciallopa_usage::Recorder::open(&cfg.usage).unwrap();
        let accounts = Arc::new(
            ciallopa_auth::FileAccountStore::open(layout.auth.clone())
                .await
                .unwrap(),
        );
        let state = app_state(cfg, accounts, router.clone(), Some(usage.clone()));
        let settings = Settings::new(state, Some(path.clone()), None);
        settings.init_known_accounts().await;
        Env {
            proxy: serve(ciallopa::build_app_with(settings.clone())).await,
            path,
            layout,
            settings,
            router,
            usage,
            hits,
            _dir: dir,
        }
    }

    /// Rewrites `api_keys` in the config file and hot-reloads it.
    async fn set_keys(&self, keys: &str) {
        std::fs::write(&self.path, self.layout.text(keys)).unwrap();
        self.settings.reload("file", None).await.unwrap();
    }

    fn url(&self, p: &str) -> String {
        format!("http://{}{p}", self.proxy)
    }

    /// No auth and no browser provenance headers.
    fn raw(&self, m: Method, p: &str) -> reqwest::RequestBuilder {
        http_client().request(m, self.url(p))
    }

    /// Same-origin browser request, with the session cookie when given.
    fn ui_req(&self, m: Method, p: &str, cookie: Option<&str>) -> reqwest::RequestBuilder {
        let mut r = self
            .raw(m, p)
            .header("origin", format!("http://{}", self.proxy))
            .header("sec-fetch-site", "same-origin");
        if let Some(c) = cookie {
            r = r.header("cookie", c);
        }
        r
    }

    /// Same-origin JSON call; non-GET requests always carry a JSON body (`{}` by default).
    async fn call(&self, m: Method, p: &str, cookie: Option<&str>, body: Option<Value>) -> Resp {
        let read = m == Method::GET || m == Method::HEAD;
        let mut r = self.ui_req(m, p, cookie);
        if !read || body.is_some() {
            r = r.json(&body.unwrap_or_else(|| json!({})));
        }
        send(r).await
    }

    async fn get(&self, p: &str, cookie: &str) -> Resp {
        self.call(Method::GET, p, Some(cookie), None).await
    }

    async fn version(&self, cookie: &str) -> String {
        let r = self.get("/admin/v1/config", cookie).await;
        assert_eq!(r.status, 200, "{}", r.text);
        r.json()["version"].as_str().unwrap().to_string()
    }

    /// Same-origin JSON write with `If-Match`.
    async fn write(&self, m: Method, p: &str, cookie: &str, version: &str, body: Value) -> Resp {
        send(
            self.ui_req(m, p, Some(cookie))
                .header("if-match", format!("\"{version}\""))
                .json(&body),
        )
        .await
    }

    async fn claim_root(&self) -> String {
        let r = self
            .call(
                Method::POST,
                "/admin/v1/session/setup",
                None,
                Some(json!({"username": ROOT, "password": ROOT_PW})),
            )
            .await;
        assert_eq!(r.status, 200, "{}", r.text);
        r.cookie()
    }

    async fn add_user(&self, root: &str, name: &str, role: &str) -> String {
        let r = self
            .call(
                Method::POST,
                "/admin/v1/users",
                Some(root),
                Some(json!({"username": name, "role": role})),
            )
            .await;
        assert_eq!(r.status, 201, "{}", r.text);
        r.json()["generated_password"].as_str().unwrap().to_string()
    }

    async fn login_from(&self, name: &str, pw: &str, ip: Option<&str>) -> Resp {
        let mut r = self
            .ui_req(Method::POST, "/admin/v1/session/login", None)
            .json(&json!({"username": name, "password": pw}));
        if let Some(ip) = ip {
            r = r.header("cf-connecting-ip", ip);
        }
        send(r).await
    }

    async fn login(&self, name: &str, pw: &str) -> String {
        let r = self.login_from(name, pw, None).await;
        assert_eq!(r.status, 200, "{name}: {}", r.text);
        r.cookie()
    }

    /// Root (`zz-root-7f3a`), admin `ada` and viewer `vic`, each logged in once.
    async fn staff(&self) -> Staff {
        let root = self.claim_root().await;
        let ada_pw = self.add_user(&root, "ada", "admin").await;
        let vic_pw = self.add_user(&root, "vic", "viewer").await;
        Staff {
            ada: self.login("ada", &ada_pw).await,
            vic: self.login("vic", &vic_pw).await,
            root,
            vic_pw,
        }
    }

    async fn responses(&self, key: &str, session: Option<&str>) -> Resp {
        let mut r = self
            .raw(Method::POST, "/v1/responses")
            .bearer_auth(key)
            .header("content-type", "application/json")
            .body(format!(r#"{{"model":"{MODEL}","stream":true,"input":[]}}"#));
        if let Some(s) = session {
            r = r.header("session_id", s);
        }
        send(r).await
    }

    /// Accounts that served `kind`, in order.
    fn hits(&self, kind: &str) -> Vec<String> {
        self.hits
            .lock()
            .unwrap()
            .iter()
            .filter(|(k, _)| k == kind)
            .map(|(_, a)| a.clone())
            .collect()
    }

    fn clear_hits(&self) {
        self.hits.lock().unwrap().clear();
    }

    /// Waits until `n` usage rows carry `code` as their error.
    async fn wait_errors(&self, code: &str, n: usize) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            self.usage.flush_blocking().unwrap();
            let rows = self
                .usage
                .recent(ciallopa_usage::RecentQuery {
                    limit: 200,
                    ..Default::default()
                })
                .await
                .unwrap();
            let got = rows
                .iter()
                .filter(|r| r.error.as_deref() == Some(code))
                .count();
            if got >= n {
                assert_eq!(got, n, "usage errors {code}");
                return;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "only {got} of {n} usage rows with error {code}: {:?}",
                rows.iter().map(|r| r.error.clone()).collect::<Vec<_>>()
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }
}

fn open_key() -> String {
    format!("{{ label = \"open\", key = \"{OPEN}\" }}")
}

fn forbidden_body() -> Value {
    json!({"error": {"code": INSUFFICIENT, "message": "insufficient role for this action"}})
}

fn assert_forbidden(r: &Resp, what: &str) {
    assert_eq!(r.status, 403, "{what}: {}", r.text);
    assert_eq!(r.json(), forbidden_body(), "{what}");
}

fn assert_policy_password(pw: &str) {
    assert_eq!(pw.chars().count(), 20, "{pw}");
    assert!(pw.chars().any(|c| c.is_ascii_lowercase()), "{pw}");
    assert!(pw.chars().any(|c| c.is_ascii_uppercase()), "{pw}");
    assert!(pw.chars().any(|c| c.is_ascii_digit()), "{pw}");
    assert!(pw.chars().any(|c| !c.is_ascii_alphanumeric()), "{pw}");
    assert!(
        !pw.contains(['0', 'O', '1', 'l', 'I', '"', '\'', '\\', ' ']),
        "{pw}"
    );
}

/// JSON keys anywhere in `v` that must never reach a management client.
fn forbidden_keys(v: &Value, out: &mut Vec<String>) {
    match v {
        Value::Object(m) => {
            for (k, v) in m {
                if ["user_id", "session_epoch", "password_hash", "created_by"].contains(&k.as_str())
                {
                    out.push(k.clone());
                }
                forbidden_keys(v, out);
            }
        }
        Value::Array(a) => a.iter().for_each(|v| forbidden_keys(v, out)),
        _ => {}
    }
}

fn file_key(path: &Path, label: &str) -> toml_edit::InlineTable {
    let doc: toml_edit::DocumentMut = std::fs::read_to_string(path).unwrap().parse().unwrap();
    let found = doc["api_keys"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v.as_inline_table())
        .find(|t| t.get("label").and_then(|l| l.as_str()) == Some(label))
        .unwrap_or_else(|| panic!("no key {label} in the file"))
        .clone();
    found
}

fn file_allowlist(path: &Path, label: &str) -> Option<Vec<String>> {
    file_key(path, label).get("allowed_accounts").map(|v| {
        v.as_array()
            .unwrap()
            .iter()
            .map(|s| s.as_str().unwrap().to_string())
            .collect()
    })
}

// ---------------------------------------------------------------------------------------
// CFG: configuration compatibility and fail-closed key entries (§2.1, §5.1)
// ---------------------------------------------------------------------------------------

#[test]
fn cfg_retired_ui_write_flags_parse_with_deprecation_advisories() {
    let cfg =
        Config::parse("[ui]\nallow_config_write = true\nallow_reset_consume = false\n").unwrap();
    let advisories = cfg.advisories();
    for want in [
        "ui.allow_config_write is retired and ignored; write permissions are now controlled by user roles (root / admin / viewer)",
        "ui.allow_reset_consume is retired and ignored; manual reset-credit consume is now controlled by user roles (root / admin)",
    ] {
        assert!(advisories.iter().any(|a| a == want), "{advisories:#?}");
    }
    let ui = &serde_json::to_value(&cfg).unwrap()["ui"];
    assert!(ui.get("allow_config_write").is_none(), "{ui}");
    assert!(ui.get("allow_reset_consume").is_none(), "{ui}");
    assert!(ui["users_path"].is_string(), "{ui}");

    // Only the retired pair is stripped: typos and an empty users_path still fail closed.
    assert!(Config::parse("[ui]\nallow_config_writ = true\n").is_err());
    let empty = Config::parse("[ui]\nusers_path = \"\"\n").unwrap_err();
    assert!(empty.to_string().contains("users_path"), "{empty}");
    let custom = Config::parse("[ui]\nusers_path = \"/srv/cpa/users.db\"\n").unwrap();
    assert_eq!(
        serde_json::to_value(&custom).unwrap()["ui"]["users_path"],
        "/srv/cpa/users.db"
    );
}

#[test]
fn cfg_deprecated_key_admin_flag_parses_with_advisory_and_is_never_written() {
    for flag in ["true", "false"] {
        let cfg = Config::parse(&format!(
            "api_keys = [{{ label = \"ops\", key = \"{LEGACY}\", admin = {flag} }}]\n"
        ))
        .unwrap();
        let want = "api_keys \"ops\": `admin` is deprecated and ignored; API keys only access /v1 forwarding routes (manage UI users at /ui/users)";
        let advisories = cfg.advisories();
        assert_eq!(
            advisories.iter().filter(|a| *a == want).count(),
            1,
            "{advisories:#?}"
        );
        let entry = &serde_json::to_value(&cfg).unwrap()["api_keys"][0];
        assert!(entry.get("admin").is_none(), "{entry}");
        assert_eq!(entry["label"], "ops");
    }
    let plain = Config::parse(&format!("api_keys = [\"{OPEN}\"]\n")).unwrap();
    assert!(plain.advisories().iter().all(|a| !a.contains("deprecated")));
}

#[test]
fn cfg_key_entry_typos_and_empty_allowlists_fail_closed() {
    for (typo, field) in [
        ("allowed_acount = [\"a\"]", "allowed_acount"),
        ("quota_share = 50", "quota_share"),
        ("enabled = false", "enabled"),
    ] {
        let e = Config::parse(&format!(
            "api_keys = [{{ label = \"k\", key = \"{OPEN}\", {typo} }}]\n"
        ))
        .expect_err(typo)
        .to_string();
        assert!(
            e.contains(&format!("unknown field `{field}`")),
            "{typo}: {e}"
        );
    }
    let empty = Config::parse(&format!(
        "api_keys = [{{ label = \"k\", key = \"{OPEN}\", allowed_accounts = [] }}]\n"
    ))
    .unwrap_err()
    .to_string();
    assert!(
        empty.contains("allowed_accounts must not be empty"),
        "{empty}"
    );
    for bad in ["a/b", "..", ".hidden", "a b", "a%2F", ""] {
        assert!(
            Config::parse(&format!(
                "api_keys = [{{ label = \"k\", key = \"{OPEN}\", allowed_accounts = [\"{bad}\"] }}]\n"
            ))
            .is_err(),
            "{bad:?} must be rejected"
        );
    }
}

#[test]
fn cfg_allowlists_load_including_dangling_account_ids() {
    let cfg = Config::parse(&format!(
        "api_keys = [\"{OPEN}\", {{ label = \"r\", key = \"{ONLY_B}\", quota_share_percent = 40, \
         allowed_accounts = [\"acc1\", \"acc2\", \"ghost-id\"] }}, {{ label = \"u\", key = \"{GHOST}\" }}]\n"
    ))
    .unwrap();
    let keys = serde_json::to_value(&cfg).unwrap()["api_keys"].clone();
    assert_eq!(
        keys[1]["allowed_accounts"],
        json!(["acc1", "acc2", "ghost-id"])
    );
    assert_eq!(keys[1]["quota_share_percent"], 40);
    assert!(
        keys[2].get("allowed_accounts").is_none_or(Value::is_null),
        "{keys}"
    );
    assert_eq!(cfg.keys().len(), 3);
}

// ---------------------------------------------------------------------------------------
// AUTH: hard plane separation and conditional mounting (§1.1)
// ---------------------------------------------------------------------------------------

#[tokio::test]
async fn ui_disabled_mounts_only_the_runtime_plane() {
    let legacy = format!("{{ label = \"legacy\", key = \"{LEGACY}\", admin = true }}");
    let e = Env::with(&format!("{}, {legacy}", open_key()), "", "enabled = false").await;
    let paths = [
        (Method::GET, "/ui"),
        (Method::GET, "/ui/users"),
        (Method::GET, "/ui/keys"),
        (Method::GET, "/admin/v1/session"),
        (Method::POST, "/admin/v1/session/setup"),
        (Method::POST, "/admin/v1/session/login"),
        (Method::GET, "/admin/v1/config"),
        (Method::GET, "/admin/v1/users"),
        (Method::POST, "/admin/v1/users"),
        (Method::GET, "/admin/v1/keys/status"),
        (Method::GET, "/admin/v1/runtime"),
        (Method::GET, "/usage/v1/summary"),
        (Method::POST, "/usage/v1/reset-credits/refresh"),
    ];
    for (m, p) in paths {
        for key in [None, Some(OPEN), Some(LEGACY)] {
            let mut r = e.ui_req(m.clone(), p, None);
            if m != Method::GET {
                r = r.json(&json!({}));
            }
            if let Some(k) = key {
                r = r.bearer_auth(k);
            }
            assert_eq!(send(r).await.status, 404, "{m} {p} key={key:?}");
        }
    }
    assert_eq!(send(e.raw(Method::GET, "/healthz")).await.status, 200);
    assert_eq!(e.responses(OPEN, None).await.status, 200);
    assert!(
        !e.layout.users.exists(),
        "ui disabled must not create users.db"
    );
}

#[tokio::test]
async fn api_keys_never_authenticate_management_or_usage_routes() {
    let legacy = format!("{{ label = \"legacy\", key = \"{LEGACY}\", admin = true }}");
    let e = Env::new(&format!("{}, {legacy}", open_key())).await;
    let root = e.claim_root().await;
    let reads = [
        "/admin/v1/config",
        "/admin/v1/accounts",
        "/admin/v1/keys/status",
        "/admin/v1/users",
        "/admin/v1/runtime",
        "/admin/v1/meta",
        "/usage/v1/summary",
        "/usage/v1/reset-credits",
    ];
    for p in reads {
        for key in [OPEN, LEGACY] {
            let bearer = send(e.ui_req(Method::GET, p, None).bearer_auth(key)).await;
            assert_eq!(bearer.status, 401, "Bearer {p}");
            let header = send(e.ui_req(Method::GET, p, None).header("x-api-key", key)).await;
            assert_eq!(header.status, 401, "x-api-key {p}");
        }
        // A valid session with junk Authorization: the header is ignored.
        let both = send(
            e.ui_req(Method::GET, p, Some(&root))
                .header("authorization", "Bearer junk"),
        )
        .await;
        assert_eq!(both.status, 200, "cookie {p}: {}", both.text);
    }
    for (m, p) in [
        (Method::POST, "/admin/v1/config/reload"),
        (Method::POST, "/admin/v1/accounts/a/clear-cooldown"),
        (Method::POST, "/usage/v1/reset-credits/refresh"),
    ] {
        let r = send(e.ui_req(m, p, None).bearer_auth(LEGACY).json(&json!({}))).await;
        assert_eq!(r.status, 401, "{p}");
    }
    // An API key is an anonymous caller to the session probe.
    let probe = send(e.raw(Method::GET, "/admin/v1/session").bearer_auth(LEGACY)).await;
    assert_eq!(probe.status, 200);
    assert_eq!(probe.json()["state"], "login");
    assert!(probe.json()["user"].is_null());
}

#[tokio::test]
async fn session_cookies_never_authenticate_runtime_routes() {
    let e = Env::new(&open_key()).await;
    let root = e.claim_root().await;
    for (m, p) in [
        (Method::GET, "/v1/models"),
        (Method::GET, "/backend-api/codex/models"),
        (Method::GET, "/api/codex/usage"),
        (Method::GET, "/backend-api/wham/usage"),
    ] {
        let r = send(e.ui_req(m, p, Some(&root))).await;
        assert_eq!(r.status, 401, "{p}");
    }
    let post = send(
        e.ui_req(Method::POST, "/v1/responses", Some(&root))
            .header("content-type", "application/json")
            .body(format!(r#"{{"model":"{MODEL}","stream":true,"input":[]}}"#)),
    )
    .await;
    assert_eq!(post.status, 401);
    assert!(e.hits("http").is_empty());

    let models = send(e.raw(Method::GET, "/v1/models").bearer_auth(OPEN)).await;
    assert_eq!(models.status, 200, "{}", models.text);
    assert_eq!(e.responses(OPEN, None).await.status, 200);
    assert_eq!(e.hits("http").len(), 1);
}

// ---------------------------------------------------------------------------------------
// USR / AUTH: first-run setup, users, passwords and sessions (§1.3, §2.2, §2.3.2)
// ---------------------------------------------------------------------------------------

#[tokio::test]
async fn first_run_setup_claims_root_exactly_once() {
    let e = Env::new(&open_key()).await;
    let probe = e.call(Method::GET, "/admin/v1/session", None, None).await;
    assert_eq!(probe.status, 200);
    assert_eq!(probe.headers["cache-control"], "no-store");
    let policy = json!({"min_length": 12, "max_length": 256, "min_classes": 3});
    let none = json!({"config": false, "accounts": false, "keys": false, "users": false});
    let p = probe.json();
    assert_eq!(p["state"], "setup", "{p}");
    assert!(p["user"].is_null());
    assert_eq!(p["can"], none);
    assert_eq!(p["password_policy"], policy);

    let setup = "/admin/v1/session/setup";
    let good = json!({"username": " ZZ-Root-7F3A ", "password": ROOT_PW});
    let cross = send(
        e.raw(Method::POST, setup)
            .header("sec-fetch-site", "cross-site")
            .json(&good),
    )
    .await;
    assert_eq!(cross.status, 403, "{}", cross.text);
    let text = send(
        e.ui_req(Method::POST, setup, None)
            .header("content-type", "text/plain")
            .body(good.to_string()),
    )
    .await;
    assert_eq!(text.status, 400);
    for (body, status) in [
        (json!({"username": "bad name", "password": ROOT_PW}), 400),
        (
            json!({"username": "x".repeat(33), "password": ROOT_PW}),
            400,
        ),
        (json!({"username": "ok-name", "password": "Short1!"}), 422),
        (
            json!({"username": "ok-name", "password": "alllowercase12"}),
            422,
        ),
    ] {
        let r = e.call(Method::POST, setup, None, Some(body.clone())).await;
        assert_eq!(r.status, status, "{body}: {}", r.text);
    }
    assert_eq!(
        e.call(Method::GET, "/admin/v1/session", None, None)
            .await
            .json()["state"],
        "setup",
        "rejected setups must not claim root"
    );

    let r = e.call(Method::POST, setup, None, Some(good)).await;
    assert_eq!(r.status, 200, "{}", r.text);
    let set_cookie = r.headers["set-cookie"].to_str().unwrap().to_string();
    for attr in ["HttpOnly", "SameSite=Lax", "Path=/"] {
        assert!(set_cookie.contains(attr), "{set_cookie}");
    }
    let ready = r.json();
    assert_eq!(ready["state"], "ready");
    assert_eq!(ready["user"], json!({"username": ROOT, "role": "root"}));
    assert_eq!(
        ready["can"],
        json!({"config": true, "accounts": true, "keys": true, "users": true})
    );
    assert_eq!(ready["password_policy"], policy);
    let cookie = r.cookie();
    let me = e.get("/admin/v1/session", &cookie).await.json();
    assert_eq!(me["state"], "ready");
    assert_eq!(me["user"]["username"], ROOT);
    let anon = e
        .call(Method::GET, "/admin/v1/session", None, None)
        .await
        .json();
    assert_eq!(anon["state"], "login");
    assert!(anon["user"].is_null());
    assert_eq!(anon["can"], none);

    for c in [None, Some(cookie.as_str())] {
        let again = e
            .call(
                Method::POST,
                setup,
                c,
                Some(json!({"username": "second", "password": ROOT_PW})),
            )
            .await;
        assert_eq!(again.status, 409, "{}", again.text);
    }
    assert_eq!(e.login_from("second", ROOT_PW, None).await.status, 401);
}

#[tokio::test]
async fn concurrent_first_run_setups_have_exactly_one_winner() {
    let e = Arc::new(Env::new(&open_key()).await);
    let tasks: Vec<_> = (0..6)
        .map(|i| {
            let e = e.clone();
            tokio::spawn(async move {
                e.call(
                    Method::POST,
                    "/admin/v1/session/setup",
                    None,
                    Some(json!({"username": format!("root-{i}"), "password": ROOT_PW})),
                )
                .await
            })
        })
        .collect();
    let mut won = Vec::new();
    for t in tasks {
        let r = t.await.unwrap();
        match r.status {
            200 => won.push(r.cookie()),
            409 => {}
            s => panic!("setup race answered {s}: {}", r.text),
        }
    }
    assert_eq!(won.len(), 1, "exactly one setup may claim root");
    let users = e.get("/admin/v1/users", &won[0]).await.json();
    let roots: Vec<_> = users["users"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|u| u["role"] == "root")
        .collect();
    assert_eq!(roots.len(), 1, "{users}");
}

#[tokio::test]
async fn password_policy_needs_three_classes_and_never_trims() {
    let e = Env::new(&open_key()).await;
    let mut cookie = e.claim_root().await;
    let change = |cookie: String, current: &'static str, new: &'static str| {
        let e = &e;
        async move {
            e.call(
                Method::POST,
                "/admin/v1/session/password",
                Some(&cookie),
                Some(json!({"current_password": current, "new_password": new})),
            )
            .await
        }
    };
    for weak in [
        "Abcdefgh123",  // 11 chars
        "abcdefgh1234", // lower + digit only
        "ABCDEFGHIJK!", // upper + symbol only
        "abcdefghijkl",
    ] {
        let r = change(cookie.clone(), ROOT_PW, weak).await;
        assert_eq!(r.status, 422, "{weak}: {}", r.text);
    }
    assert_eq!(e.get("/admin/v1/config", &cookie).await.status, 200);
    // Chrome-style generated password: 3 of 4 classes, no symbol.
    let r = change(cookie.clone(), ROOT_PW, "AbcdEfgh1234").await;
    assert_eq!(r.status, 200, "{}", r.text);
    assert_eq!(r.json(), json!({"ok": true}));
    cookie = r.cookie();
    // Leading and trailing spaces are part of the password.
    let r = change(cookie.clone(), "AbcdEfgh1234", " Abcdefgh12 ").await;
    assert_eq!(r.status, 200, "{}", r.text);
    assert_eq!(e.login_from(ROOT, "Abcdefgh12", None).await.status, 401);
    assert_eq!(e.login_from(ROOT, "AbcdEfgh1234", None).await.status, 401);
    let ok = e.login_from(ROOT, " Abcdefgh12 ", None).await;
    assert_eq!(ok.status, 200, "{}", ok.text);
    assert_eq!(ok.json()["user"]["username"], ROOT);
}

#[tokio::test]
async fn self_password_change_keeps_this_browser_and_revokes_other_devices() {
    let e = Env::new(&open_key()).await;
    let s = e.staff().await;
    let root2 = e.login(ROOT, ROOT_PW).await;
    let vic2 = e.login("vic", &s.vic_pw).await;
    let pw = "/admin/v1/session/password";

    let wrong = e
        .call(
            Method::POST,
            pw,
            Some(&s.vic),
            Some(json!({"current_password": "Wrong-Passw0rd", "new_password": "Vic-New-Passw0rd"})),
        )
        .await;
    assert_eq!(wrong.status, 400, "{}", wrong.text);
    assert_eq!(wrong.code(), "invalid_current_password");
    assert_eq!(e.get("/admin/v1/config", &s.vic).await.status, 200);

    let r = e
        .call(
            Method::POST,
            pw,
            Some(&s.vic),
            Some(json!({"current_password": s.vic_pw, "new_password": "Vic-New-Passw0rd"})),
        )
        .await;
    assert_eq!(r.status, 200, "{}", r.text);
    assert_eq!(r.json(), json!({"ok": true}));
    let rotated = r.cookie();
    assert_ne!(rotated, s.vic);
    let me = e.get("/admin/v1/session", &rotated).await.json();
    assert_eq!(me["state"], "ready");
    assert_eq!(me["user"]["username"], "vic");
    assert_eq!(e.get("/admin/v1/config", &rotated).await.status, 200);
    for stale in [&s.vic, &vic2] {
        assert_eq!(e.get("/admin/v1/config", stale).await.status, 401);
    }
    for other in [&s.root, &root2, &s.ada] {
        assert_eq!(e.get("/admin/v1/config", other).await.status, 200);
    }
    assert_eq!(e.login_from("vic", &s.vic_pw, None).await.status, 401);
    e.login("vic", "Vic-New-Passw0rd").await;
}

#[tokio::test]
async fn role_changes_and_deletion_apply_on_the_next_request() {
    let e = Env::new(&open_key()).await;
    let s = e.staff().await;
    let clear = "/admin/v1/accounts/a/clear-cooldown";
    assert_eq!(
        e.call(Method::POST, clear, Some(&s.ada), None).await.status,
        200
    );

    let demote = e
        .call(
            Method::PATCH,
            "/admin/v1/users/ada",
            Some(&s.root),
            Some(json!({"role": "viewer"})),
        )
        .await;
    assert_eq!(demote.status, 200, "{}", demote.text);
    assert_eq!(demote.json()["user"]["role"], "viewer");
    assert_forbidden(
        &e.call(Method::POST, clear, Some(&s.ada), None).await,
        "demoted admin",
    );
    assert_eq!(e.get("/admin/v1/config", &s.ada).await.status, 200);
    let me = e.get("/admin/v1/session", &s.ada).await.json();
    assert_eq!(me["user"], json!({"username": "ada", "role": "viewer"}));
    assert_eq!(
        me["can"],
        json!({"config": false, "accounts": false, "keys": false, "users": false})
    );

    let promote = e
        .call(
            Method::PATCH,
            "/admin/v1/users/vic",
            Some(&s.root),
            Some(json!({"role": "admin"})),
        )
        .await;
    assert_eq!(promote.status, 200, "{}", promote.text);
    assert_eq!(
        e.call(Method::POST, clear, Some(&s.vic), None).await.status,
        200
    );

    let missing = e
        .call(
            Method::PATCH,
            "/admin/v1/users/nobody-x",
            Some(&s.root),
            Some(json!({"role": "viewer"})),
        )
        .await;
    assert_eq!(missing.status, 404);
    let mismatch = e
        .call(
            Method::DELETE,
            "/admin/v1/users/vic",
            Some(&s.root),
            Some(json!({"confirm": "bob"})),
        )
        .await;
    assert_eq!(mismatch.status, 400);
    assert_eq!(e.get("/admin/v1/config", &s.vic).await.status, 200);

    let deleted = e
        .call(
            Method::DELETE,
            "/admin/v1/users/vic",
            Some(&s.root),
            Some(json!({"confirm": "vic"})),
        )
        .await;
    assert_eq!(deleted.status, 200, "{}", deleted.text);
    assert_eq!(deleted.json(), json!({"ok": true}));
    assert_eq!(e.get("/admin/v1/config", &s.vic).await.status, 401);
    // Recreating the name never revives the old sessions.
    e.add_user(&s.root, "vic", "viewer").await;
    assert_eq!(e.get("/admin/v1/config", &s.vic).await.status, 401);
    assert_eq!(e.login_from("vic", &s.vic_pw, None).await.status, 401);
}

#[tokio::test]
async fn reset_password_hands_out_a_new_secret_and_revokes_the_target() {
    let e = Env::new(&open_key()).await;
    let s = e.staff().await;
    let path = "/admin/v1/users/vic/reset-password";
    let mismatch = e
        .call(
            Method::POST,
            path,
            Some(&s.root),
            Some(json!({"confirm": "ada"})),
        )
        .await;
    assert_eq!(mismatch.status, 400);
    assert_eq!(e.get("/admin/v1/config", &s.vic).await.status, 200);

    let r = e
        .call(
            Method::POST,
            path,
            Some(&s.root),
            Some(json!({"confirm": "vic"})),
        )
        .await;
    assert_eq!(r.status, 200, "{}", r.text);
    let body = r.json();
    assert_eq!(body["ok"], true);
    assert_eq!(body["username"], "vic");
    let fresh = body["generated_password"].as_str().unwrap().to_string();
    assert_policy_password(&fresh);
    assert_ne!(fresh, s.vic_pw);

    assert_eq!(e.get("/admin/v1/config", &s.vic).await.status, 401);
    assert_eq!(e.login_from("vic", &s.vic_pw, None).await.status, 401);
    let cookie = e.login("vic", &fresh).await;
    assert_eq!(e.get("/admin/v1/config", &cookie).await.status, 200);
    for other in [&s.root, &s.ada] {
        assert_eq!(e.get("/admin/v1/config", other).await.status, 200);
    }
}

#[tokio::test]
async fn created_users_are_normalized_and_get_a_one_time_password() {
    let e = Env::new(&open_key()).await;
    let root = e.claim_root().await;
    let r = e
        .call(
            Method::POST,
            "/admin/v1/users",
            Some(&root),
            Some(json!({"username": " New.User_1 ", "role": "viewer"})),
        )
        .await;
    assert_eq!(r.status, 201, "{}", r.text);
    let body = r.json();
    assert_eq!(body["ok"], true);
    let user = body["user"].as_object().unwrap();
    let mut fields: Vec<_> = user.keys().cloned().collect();
    fields.sort();
    assert_eq!(
        fields,
        [
            "created_at_ms",
            "last_login_at_ms",
            "role",
            "updated_at_ms",
            "username"
        ]
    );
    assert_eq!(user["username"], "new.user_1");
    assert_eq!(user["role"], "viewer");
    assert!(user["last_login_at_ms"].is_null());
    let pw = body["generated_password"].as_str().unwrap().to_string();
    assert_policy_password(&pw);

    for (body, status) in [
        (json!({"username": "NEW.USER_1", "role": "admin"}), 409),
        (json!({"username": ROOT, "role": "viewer"}), 409),
        (json!({"username": "a b", "role": "viewer"}), 400),
        (json!({"username": "a/b", "role": "viewer"}), 400),
        (json!({"username": "x".repeat(33), "role": "viewer"}), 400),
        (json!({"username": "", "role": "viewer"}), 400),
        (json!({"username": "second-root", "role": "root"}), 400),
    ] {
        let r = e
            .call(
                Method::POST,
                "/admin/v1/users",
                Some(&root),
                Some(body.clone()),
            )
            .await;
        assert_eq!(r.status, status, "{body}: {}", r.text);
    }

    let list = e.get("/admin/v1/users", &root).await;
    assert_eq!(list.status, 200);
    let names: Vec<_> = list.json()["users"]
        .as_array()
        .unwrap()
        .iter()
        .map(|u| u["username"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(names, ["new.user_1", ROOT]);
    let mut leaked = Vec::new();
    forbidden_keys(&list.json(), &mut leaked);
    assert!(leaked.is_empty(), "{leaked:?}");
    assert!(list.json()["users"][0].get("id").is_none());

    let cookie = e.login("New.User_1", &pw).await;
    let me = e.get("/admin/v1/session", &cookie).await.json();
    assert_eq!(
        me["user"],
        json!({"username": "new.user_1", "role": "viewer"})
    );
}

#[tokio::test]
async fn per_user_session_cap_never_evicts_another_users_sessions() {
    let e = Env::new(&open_key()).await;
    let root = e.claim_root().await;
    let pw = e.add_user(&root, "vic", "viewer").await;
    let mut cookies = Vec::new();
    for _ in 0..16 {
        cookies.push(e.login("vic", &pw).await);
    }
    for c in &cookies {
        assert_eq!(e.get("/admin/v1/config", c).await.status, 200);
    }
    cookies.push(e.login("vic", &pw).await);
    assert_eq!(
        e.get("/admin/v1/config", &cookies[0]).await.status,
        401,
        "the least recently active session of the same user is evicted"
    );
    for c in &cookies[1..] {
        assert_eq!(e.get("/admin/v1/config", c).await.status, 200);
    }
    assert_eq!(e.get("/admin/v1/config", &root).await.status, 200);
}

#[tokio::test]
async fn login_limiter_charges_ip_and_username_buckets_and_fails_closed() {
    let e = Env::new(&open_key()).await;
    let root = e.claim_root().await;
    let pw = e.add_user(&root, "vic", "viewer").await;

    // Unknown users and wrong passwords are indistinguishable.
    let unknown = e
        .login_from("nobody-x", "Wrong-Passw0rd", Some("10.9.0.1"))
        .await;
    let wrong_root = e.login_from(ROOT, "Wrong-Passw0rd", Some("10.9.0.2")).await;
    assert_eq!(unknown.status, 401);
    assert_eq!(wrong_root.status, 401);
    assert_eq!(unknown.text, wrong_root.text);
    assert_eq!(
        unknown.json()["error"]["message"],
        "invalid username or password"
    );
    assert!(!unknown.text.contains(ROOT));

    // Username bucket: nine failures from nine addresses, a success refunds only itself.
    for i in 1..=9 {
        let ip = format!("10.0.0.{i}");
        assert_eq!(
            e.login_from("vic", "Wrong-Passw0rd", Some(&ip))
                .await
                .status,
            401
        );
    }
    assert_eq!(
        e.login_from("vic", &pw, Some("10.0.0.50")).await.status,
        200
    );
    assert_eq!(
        e.login_from("vic", "Wrong-Passw0rd", Some("10.0.0.51"))
            .await
            .status,
        401
    );
    let limited = e.login_from("vic", &pw, Some("10.0.0.52")).await;
    assert_eq!(limited.status, 429, "{}", limited.text);
    assert_eq!(limited.code(), "rate_limited");
    let retry: u64 = limited.headers["retry-after"]
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!((1..=300).contains(&retry), "{retry}");

    // IP bucket: ten failures for unknown names lock the address, even for root's password.
    for i in 0..10 {
        let r = e
            .login_from(&format!("ghost{i}"), "Wrong-Passw0rd", Some("10.0.1.1"))
            .await;
        assert_eq!(r.status, 401);
    }
    let blocked = e.login_from(ROOT, ROOT_PW, Some("10.0.1.1")).await;
    assert_eq!(blocked.status, 429, "{}", blocked.text);
    assert!(blocked.headers.contains_key("retry-after"));
    assert!(!blocked.headers.contains_key("set-cookie"));
    // Root's own username bucket is untouched by the junk names.
    assert_eq!(
        e.login_from(ROOT, ROOT_PW, Some("10.0.1.2")).await.status,
        200
    );
}

// ---------------------------------------------------------------------------------------
// ROLE: method + path gate, CSRF and root invisibility (§1.2, §2.3.1)
// ---------------------------------------------------------------------------------------

fn mutations() -> Vec<(Method, &'static str, Value)> {
    vec![
        (
            Method::POST,
            "/admin/v1/config/validate",
            json!({"changes": {}}),
        ),
        (Method::POST, "/admin/v1/config/reload", json!({})),
        (Method::POST, "/admin/v1/proxy/test", json!({})),
        (
            Method::POST,
            "/admin/v1/accounts/a/refresh",
            json!({"confirm": "a"}),
        ),
        (
            Method::POST,
            "/admin/v1/accounts/a/clear-cooldown",
            json!({}),
        ),
        (
            Method::PATCH,
            "/admin/v1/accounts/a",
            json!({"disabled": true}),
        ),
        (
            Method::DELETE,
            "/admin/v1/accounts/a",
            json!({"confirm": "a"}),
        ),
        (Method::POST, "/usage/v1/reset-credits/refresh", json!({})),
        (
            Method::POST,
            "/admin/v1/accounts/a/reset-credits/consume",
            json!({"confirm": "a"}),
        ),
        (Method::POST, "/admin/v1/accounts/quota-refresh", json!({})),
        (
            Method::POST,
            "/admin/v1/users",
            json!({"username": "x", "role": "viewer"}),
        ),
        (
            Method::PATCH,
            "/admin/v1/users/ada",
            json!({"role": "viewer"}),
        ),
        (
            Method::DELETE,
            "/admin/v1/users/ada",
            json!({"confirm": "ada"}),
        ),
        (
            Method::POST,
            "/admin/v1/users/ada/reset-password",
            json!({"confirm": "ada"}),
        ),
        (
            Method::PUT,
            "/admin/v1/config",
            json!({"changes": {"routing.strategy": "round-robin"}}),
        ),
        (Method::POST, "/admin/v1/config/keys", json!({"label": "x"})),
        (
            Method::PUT,
            "/admin/v1/config/keys/open",
            json!({"quota_share_percent": null, "allowed_accounts": null}),
        ),
        (Method::DELETE, "/admin/v1/config/keys/open", json!({})),
    ]
}

#[tokio::test]
async fn viewer_reads_every_page_but_every_mutation_is_forbidden() {
    let e = Env::new(&open_key()).await;
    let s = e.staff().await;
    for p in [
        "/admin/v1/config",
        "/admin/v1/accounts",
        "/admin/v1/keys/status",
        "/admin/v1/users",
        "/admin/v1/runtime",
        "/admin/v1/meta",
        "/admin/v1/prices",
        "/usage/v1/summary",
        "/usage/v1/records",
        "/usage/v1/reset-credits",
        "/usage/v1/client-fingerprint",
    ] {
        let r = e.get(p, &s.vic).await;
        assert_eq!(r.status, 200, "viewer GET {p}: {}", r.text);
    }
    let version = e.version(&s.vic).await;
    for (m, p, body) in mutations() {
        let r = e.write(m.clone(), p, &s.vic, &version, body).await;
        assert_forbidden(&r, &format!("viewer {m} {p}"));
    }
    // Nothing changed: ada is still an admin, the key and account are intact.
    assert_eq!(
        e.call(
            Method::POST,
            "/admin/v1/accounts/a/clear-cooldown",
            Some(&s.ada),
            None
        )
        .await
        .status,
        200
    );
    assert_eq!(e.responses(OPEN, None).await.status, 200);
    assert_eq!(e.version(&s.root).await, version);

    let me = e.get("/admin/v1/session", &s.vic).await.json();
    assert_eq!(me["user"], json!({"username": "vic", "role": "viewer"}));
    assert_eq!(
        me["can"],
        json!({"config": false, "accounts": false, "keys": false, "users": false})
    );
    // Own password and logout pass the gate.
    let pw = e
        .call(
            Method::POST,
            "/admin/v1/session/password",
            Some(&s.vic),
            Some(json!({"current_password": "Wrong-Passw0rd", "new_password": "Vic-New-Passw0rd"})),
        )
        .await;
    assert_eq!(pw.status, 400, "{}", pw.text);
    assert_eq!(pw.code(), "invalid_current_password");
    let out = e
        .call(Method::POST, "/admin/v1/session/logout", Some(&s.vic), None)
        .await;
    assert_eq!(out.status, 200, "{}", out.text);
    assert_eq!(out.json(), json!({"ok": true}));
    assert!(out.headers["set-cookie"]
        .to_str()
        .unwrap()
        .contains("Max-Age=0"));
    assert_eq!(e.get("/admin/v1/config", &s.vic).await.status, 401);
}

#[tokio::test]
async fn admin_manages_config_and_accounts_but_not_keys_or_users() {
    let e = Env::new(&open_key()).await;
    let s = e.staff().await;
    let me = e.get("/admin/v1/session", &s.ada).await.json();
    assert_eq!(me["user"], json!({"username": "ada", "role": "admin"}));
    assert_eq!(
        me["can"],
        json!({"config": true, "accounts": true, "keys": false, "users": false})
    );

    let version = e.version(&s.ada).await;
    let put = e
        .write(
            Method::PUT,
            "/admin/v1/config",
            &s.ada,
            &version,
            json!({"changes": {"routing.strategy": "round-robin"}}),
        )
        .await;
    assert_eq!(put.status, 200, "{}", put.text);
    let reload = e
        .call(Method::POST, "/admin/v1/config/reload", Some(&s.ada), None)
        .await;
    assert_eq!(reload.status, 200, "{}", reload.text);
    let clear = e
        .call(
            Method::POST,
            "/admin/v1/accounts/a/clear-cooldown",
            Some(&s.ada),
            None,
        )
        .await;
    assert_eq!(clear.status, 200, "{}", clear.text);
    let patch = e
        .call(
            Method::PATCH,
            "/admin/v1/accounts/b",
            Some(&s.ada),
            Some(json!({"weight": 2})),
        )
        .await;
    assert_eq!(patch.status, 200, "{}", patch.text);
    // No allow_reset_consume flag any more: the handler itself answers (confirm mismatch).
    let consume = e
        .call(
            Method::POST,
            "/admin/v1/accounts/a/reset-credits/consume",
            Some(&s.ada),
            Some(json!({"confirm": "not-a"})),
        )
        .await;
    assert_eq!(consume.status, 400, "{}", consume.text);
    for (m, p, body) in [
        (
            Method::POST,
            "/admin/v1/accounts/a/refresh",
            json!({"confirm": "a"}),
        ),
        (Method::POST, "/usage/v1/reset-credits/refresh", json!({})),
    ] {
        let r = e.call(m.clone(), p, Some(&s.ada), Some(body)).await;
        assert!(
            ![401, 403].contains(&r.status),
            "admin {m} {p}: {} {}",
            r.status,
            r.text
        );
    }

    let version = e.version(&s.ada).await;
    for (m, p, body) in [
        (Method::POST, "/admin/v1/config/keys", json!({"label": "x"})),
        (
            Method::PUT,
            "/admin/v1/config/keys/open",
            json!({"quota_share_percent": 10, "allowed_accounts": null}),
        ),
        (Method::DELETE, "/admin/v1/config/keys/open", json!({})),
        (
            Method::POST,
            "/admin/v1/users",
            json!({"username": "x", "role": "viewer"}),
        ),
        (
            Method::PATCH,
            "/admin/v1/users/vic",
            json!({"role": "admin"}),
        ),
        (
            Method::DELETE,
            "/admin/v1/users/vic",
            json!({"confirm": "vic"}),
        ),
        (
            Method::POST,
            "/admin/v1/users/vic/reset-password",
            json!({"confirm": "vic"}),
        ),
    ] {
        let r = e.write(m.clone(), p, &s.ada, &version, body).await;
        assert_forbidden(&r, &format!("admin {m} {p}"));
    }
    assert_eq!(e.get("/admin/v1/config", &s.vic).await.status, 200);
    assert_eq!(e.responses(OPEN, None).await.status, 200);
}

#[tokio::test]
async fn root_holds_every_capability_but_cannot_demote_or_delete_itself() {
    let e = Env::new(&open_key()).await;
    let s = e.staff().await;
    let me = e.get("/admin/v1/session", &s.root).await.json();
    assert_eq!(me["user"], json!({"username": ROOT, "role": "root"}));
    assert_eq!(
        me["can"],
        json!({"config": true, "accounts": true, "keys": true, "users": true})
    );
    let me_path = format!("/admin/v1/users/{ROOT}");
    for (m, p, body) in [
        (Method::PATCH, me_path.clone(), json!({"role": "admin"})),
        (Method::DELETE, me_path.clone(), json!({"confirm": ROOT})),
        (
            Method::POST,
            format!("{me_path}/reset-password"),
            json!({"confirm": ROOT}),
        ),
        (
            Method::POST,
            "/admin/v1/users".into(),
            json!({"username": "root-two", "role": "root"}),
        ),
        (
            Method::PATCH,
            "/admin/v1/users/vic".into(),
            json!({"role": "root"}),
        ),
    ] {
        let r = e.call(m.clone(), &p, Some(&s.root), Some(body)).await;
        assert_eq!(r.status, 400, "root {m} {p}: {}", r.text);
    }
    let users = e.get("/admin/v1/users", &s.root).await.json();
    let roles: Vec<_> = users["users"]
        .as_array()
        .unwrap()
        .iter()
        .map(|u| (u["username"].as_str().unwrap(), u["role"].as_str().unwrap()))
        .collect();
    assert_eq!(roles, [("ada", "admin"), ("vic", "viewer"), (ROOT, "root")]);
    assert_eq!(
        e.get("/admin/v1/session", &s.root).await.json()["user"]["role"],
        "root"
    );

    let version = e.version(&s.root).await;
    let add = e
        .write(
            Method::POST,
            "/admin/v1/config/keys",
            &s.root,
            &version,
            json!({"label": "fresh"}),
        )
        .await;
    assert_eq!(add.status, 200, "{}", add.text);
    assert!(add.json()["key"].as_str().unwrap().starts_with("sk-cpa-"));
    let version = add.json()["version"].as_str().unwrap().to_string();
    let del = e
        .write(
            Method::DELETE,
            "/admin/v1/config/keys/fresh",
            &s.root,
            &version,
            json!({}),
        )
        .await;
    assert_eq!(del.status, 200, "{}", del.text);
}

#[tokio::test]
async fn csrf_and_session_checks_precede_the_role_gate() {
    let e = Env::new(&open_key()).await;
    let s = e.staff().await;
    let version = e.version(&s.root).await;
    for (m, p, body) in
        mutations()
            .into_iter()
            .chain([(Method::POST, "/admin/v1/session/logout", json!({}))])
    {
        for cookie in [&s.root, &s.vic] {
            let cross = send(
                e.raw(m.clone(), p)
                    .header("cookie", cookie.as_str())
                    .header("sec-fetch-site", "cross-site")
                    .header("if-match", format!("\"{version}\""))
                    .json(&body),
            )
            .await;
            assert_eq!(cross.status, 403, "cross-site {m} {p}: {}", cross.text);
            assert!(
                !cross.text.contains(INSUFFICIENT),
                "{m} {p}: {}",
                cross.text
            );
            let foreign = send(
                e.raw(m.clone(), p)
                    .header("cookie", cookie.as_str())
                    .header("origin", "https://evil.example")
                    .header("if-match", format!("\"{version}\""))
                    .json(&body),
            )
            .await;
            assert_eq!(foreign.status, 403, "foreign origin {m} {p}");
            let plain = send(
                e.ui_req(m.clone(), p, Some(cookie))
                    .header("if-match", format!("\"{version}\""))
                    .header("content-type", "text/plain")
                    .body(body.to_string()),
            )
            .await;
            assert_eq!(plain.status, 400, "text/plain {m} {p}: {}", plain.text);
        }
        let anon = e
            .write(m.clone(), p, "ciallopa_session=forged", &version, body)
            .await;
        assert_eq!(anon.status, 401, "no session {m} {p}");
    }
    for p in ["/admin/v1/session/login", "/admin/v1/session/setup"] {
        let body = json!({"username": ROOT, "password": ROOT_PW});
        let cross = send(
            e.raw(Method::POST, p)
                .header("sec-fetch-site", "cross-site")
                .json(&body),
        )
        .await;
        assert_eq!(cross.status, 403, "{p}");
        let plain = send(
            e.ui_req(Method::POST, p, None)
                .header("content-type", "text/plain")
                .body(body.to_string()),
        )
        .await;
        assert_eq!(plain.status, 400, "{p}");
    }
    // Nothing above went through: every session is alive and root is still unique.
    for c in [&s.root, &s.ada, &s.vic] {
        assert_eq!(e.get("/admin/v1/config", c).await.status, 200);
    }
    assert_eq!(e.version(&s.root).await, version);
}

#[tokio::test]
async fn root_is_invisible_to_admin_and_viewer() {
    let e = Env::new(&open_key()).await;
    let s = e.staff().await;
    // Leave root's traces everywhere it could leak: config write, reload, key add.
    let version = e.version(&s.root).await;
    let put = e
        .write(
            Method::PUT,
            "/admin/v1/config",
            &s.root,
            &version,
            json!({"changes": {"routing.strategy": "round-robin"}}),
        )
        .await;
    assert_eq!(put.status, 200, "{}", put.text);
    assert_eq!(
        e.call(Method::POST, "/admin/v1/config/reload", Some(&s.root), None)
            .await
            .status,
        200
    );
    let version = e.version(&s.root).await;
    let add = e
        .write(
            Method::POST,
            "/admin/v1/config/keys",
            &s.root,
            &version,
            json!({"label": "probe"}),
        )
        .await;
    assert_eq!(add.status, 200, "{}", add.text);
    assert_eq!(e.responses(OPEN, None).await.status, 200);

    let own = e.get("/admin/v1/users", &s.root).await.json();
    assert!(own["users"]
        .as_array()
        .unwrap()
        .iter()
        .any(|u| u["username"] == ROOT));

    for (who, cookie) in [("admin", &s.ada), ("viewer", &s.vic)] {
        let list = e.get("/admin/v1/users", cookie).await;
        assert_eq!(list.status, 200, "{who}");
        assert!(!list.text.contains(ROOT), "{who}: {}", list.text);
        let users = list.json();
        let names: Vec<_> = users["users"]
            .as_array()
            .unwrap()
            .iter()
            .map(|u| u["username"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["ada", "vic"], "{who}");
        assert!(users["users"]
            .as_array()
            .unwrap()
            .iter()
            .all(|u| u["role"] != "root"));

        // A root target is indistinguishable from a nonexistent user.
        for (m, suffix, field) in [
            (Method::PATCH, "", "role"),
            (Method::DELETE, "", "confirm"),
            (Method::POST, "/reset-password", "confirm"),
        ] {
            let mut seen = Vec::new();
            for target in [ROOT, "nobody-x"] {
                let body = if field == "role" {
                    json!({"role": "viewer"})
                } else {
                    json!({"confirm": target})
                };
                let path = format!("/admin/v1/users/{target}{suffix}");
                seen.push(e.call(m.clone(), &path, Some(cookie), Some(body)).await);
            }
            let (hit, miss) = (&seen[0], &seen[1]);
            assert_eq!(hit.status, 403, "{who} {m} root{suffix}");
            assert_eq!(
                (hit.status, &hit.text),
                (miss.status, &miss.text),
                "{who} {m}{suffix}"
            );
            assert!(!hit.text.contains(ROOT));
        }

        for p in [
            "/admin/v1/session",
            "/admin/v1/config",
            "/admin/v1/runtime",
            "/admin/v1/accounts",
            "/admin/v1/keys/status",
            "/admin/v1/meta",
            "/usage/v1/summary",
            "/usage/v1/records",
            "/usage/v1/reset-credits",
            "/usage/v1/scope-values",
        ] {
            let r = e.get(p, cookie).await;
            assert_eq!(r.status, 200, "{who} {p}: {}", r.text);
            assert!(!r.text.contains(ROOT), "{who} {p} leaks root: {}", r.text);
            for (name, value) in &r.headers {
                assert!(
                    !value.to_str().unwrap_or_default().contains(ROOT),
                    "{who} {p} header {name}"
                );
            }
            let mut leaked = Vec::new();
            forbidden_keys(&r.json(), &mut leaked);
            assert!(leaked.is_empty(), "{who} {p}: {leaked:?}");
        }
    }
}

// ---------------------------------------------------------------------------------------
// KST: key write API and /admin/v1/keys/status (§2.3.2, §2.5.6)
// ---------------------------------------------------------------------------------------

#[tokio::test]
async fn key_write_api_validates_and_canonicalizes_allowlists() {
    let e = Env::new(&open_key()).await;
    let root = e.claim_root().await;
    let keys = "/admin/v1/config/keys";
    let mut version = e.version(&root).await;
    for (allowed, ok) in [
        (json!([]), [400, 422]),
        (json!(["ghost-id"]), [400, 400]),
        (json!(["a/b"]), [400, 400]),
        (json!(["a", "ghost-id"]), [400, 400]),
    ] {
        let r = e
            .write(
                Method::POST,
                keys,
                &root,
                &version,
                json!({"label": "r1", "allowed_accounts": allowed}),
            )
            .await;
        assert!(ok.contains(&r.status), "{allowed}: {} {}", r.status, r.text);
    }
    let created = e
        .write(
            Method::POST,
            keys,
            &root,
            &version,
            json!({"label": "r1", "allowed_accounts": [" b", "a", "a"]}),
        )
        .await;
    assert_eq!(created.status, 200, "{}", created.text);
    let body = created.json();
    assert_eq!(body["allowed_accounts"], json!(["a", "b"]));
    let r1 = body["key"].as_str().unwrap().to_string();
    version = body["version"].as_str().unwrap().to_string();
    assert_eq!(
        file_allowlist(&e.path, "r1"),
        Some(vec!["a".to_string(), "b".to_string()])
    );

    let unrestricted = e
        .write(
            Method::POST,
            keys,
            &root,
            &version,
            json!({"label": "r2", "allowed_accounts": null}),
        )
        .await;
    assert_eq!(unrestricted.status, 200, "{}", unrestricted.text);
    assert!(unrestricted.json()["allowed_accounts"].is_null());
    version = unrestricted.json()["version"].as_str().unwrap().to_string();
    assert_eq!(file_allowlist(&e.path, "r2"), None);

    // The config view shows only counts, never the account ids.
    let cfg = e.get("/admin/v1/config", &root).await.json();
    for view in ["running", "values"] {
        let rows = cfg[view]["api_keys"].as_array().unwrap();
        let row = |label: &str| rows.iter().find(|k| k["label"] == label).unwrap().clone();
        assert_eq!(row("r1")["allowed_accounts_count"], 2, "{view}");
        assert!(row("r2")["allowed_accounts_count"].is_null(), "{view}");
        assert!(row("r1").get("allowed_accounts").is_none(), "{view}");
        assert!(row("r1").get("admin").is_none(), "{view}");
    }

    // PUT is a full replace: both fields are required; null clears.
    let put = format!("{keys}/r1");
    for (bad, ok) in [
        (json!({"quota_share_percent": 30}), [400, 422]),
        (json!({"allowed_accounts": ["b"]}), [400, 422]),
        (
            json!({"quota_share_percent": 30, "allowed_accounts": []}),
            [400, 422],
        ),
        (
            json!({"quota_share_percent": 30, "allowed_accounts": ["ghost-id"]}),
            [400, 400],
        ),
    ] {
        let r = e
            .write(Method::PUT, &put, &root, &version, bad.clone())
            .await;
        assert!(ok.contains(&r.status), "{bad}: {} {}", r.status, r.text);
    }
    assert_eq!(
        file_allowlist(&e.path, "r1"),
        Some(vec!["a".to_string(), "b".to_string()])
    );
    let narrowed = e
        .write(
            Method::PUT,
            &put,
            &root,
            &version,
            json!({"quota_share_percent": 30, "allowed_accounts": ["b"]}),
        )
        .await;
    assert_eq!(narrowed.status, 200, "{}", narrowed.text);
    version = narrowed.headers["etag"]
        .to_str()
        .unwrap()
        .trim_matches('"')
        .to_string();
    assert_eq!(file_allowlist(&e.path, "r1"), Some(vec!["b".to_string()]));
    assert_eq!(
        file_key(&e.path, "r1")
            .get("quota_share_percent")
            .and_then(|v| v.as_integer()),
        Some(30)
    );
    for _ in 0..3 {
        assert_eq!(e.responses(&r1, None).await.status, 200);
    }
    assert_eq!(e.hits("http"), ["b", "b", "b"]);

    let cleared = e
        .write(
            Method::PUT,
            &put,
            &root,
            &version,
            json!({"quota_share_percent": null, "allowed_accounts": null}),
        )
        .await;
    assert_eq!(cleared.status, 200, "{}", cleared.text);
    let entry = file_key(&e.path, "r1");
    assert!(entry.get("allowed_accounts").is_none(), "{entry}");
    assert!(entry.get("quota_share_percent").is_none(), "{entry}");
}

#[tokio::test]
async fn keys_status_scopes_rows_and_reports_oversold_per_account() {
    let k1 = format!("{{ label = \"k1\", key = \"{ONLY_B}\", quota_share_percent = 60, allowed_accounts = [\"a\"] }}");
    let k2 = format!("{{ label = \"k2\", key = \"{GHOST}\", quota_share_percent = 60, allowed_accounts = [\"b\"] }}");
    let base = format!("{}, {k1}, {k2}", open_key());
    let e = Env::new(&base).await;
    let root = e.claim_root().await;
    let status = || async { e.get("/admin/v1/keys/status", &root).await.json() };
    let key = |s: &Value, label: &str| {
        s["keys"]
            .as_array()
            .unwrap()
            .iter()
            .find(|k| k["label"] == label)
            .unwrap_or_else(|| panic!("no {label}: {s}"))
            .clone()
    };
    let rows = |k: &Value| -> Vec<String> {
        k["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["account"].as_str().unwrap().to_string())
            .collect()
    };

    // Two keys at 60% on disjoint subscriptions are not oversold.
    let s = status().await;
    assert_eq!(s["pool"]["share_total"], 60, "{s}");
    assert_eq!(s["pool"]["oversold"], false);
    assert_eq!(s["pool"]["oversold_accounts"], json!([]));
    assert!(key(&s, "open")["allowed"].is_null());
    assert_eq!(rows(&key(&s, "open")), ["a", "b"]);
    assert_eq!(
        key(&s, "k1")["allowed"],
        json!([{"account": "a", "state": "ok"}])
    );
    assert_eq!(rows(&key(&s, "k1")), ["a"]);
    assert_eq!(rows(&key(&s, "k2")), ["b"]);
    assert!(key(&s, "k1").get("admin").is_none());

    let k3 = format!("{{ label = \"k3\", key = \"{CAPPED}\", quota_share_percent = 50 }}");
    let k4 = format!(
        "{{ label = \"k4\", key = \"{LEGACY}\", allowed_accounts = [\"b\", \"ghost-id\"] }}"
    );
    e.set_keys(&format!("{base}, {k3}, {k4}")).await;
    let s = status().await;
    assert_eq!(s["pool"]["share_total"], 110, "{s}");
    assert_eq!(s["pool"]["oversold"], true);
    assert_eq!(
        s["pool"]["oversold_accounts"],
        json!([{"account": "a", "share_total": 110}, {"account": "b", "share_total": 110}])
    );
    assert_eq!(
        key(&s, "k4")["allowed"],
        json!([{"account": "b", "state": "ok"}, {"account": "ghost-id", "state": "missing"}])
    );
    assert_eq!(rows(&key(&s, "k4")), ["b"]);

    let off = e
        .call(
            Method::PATCH,
            "/admin/v1/accounts/b",
            Some(&root),
            Some(json!({"disabled": true})),
        )
        .await;
    assert_eq!(off.status, 200, "{}", off.text);
    let s = status().await;
    assert_eq!(
        key(&s, "k4")["allowed"],
        json!([{"account": "b", "state": "disabled"}, {"account": "ghost-id", "state": "missing"}])
    );
    assert_eq!(
        key(&s, "k2")["allowed"],
        json!([{"account": "b", "state": "disabled"}])
    );
    assert!(rows(&key(&s, "k2")).is_empty());
    assert_eq!(s["pool"]["share_total"], 110);
    assert_eq!(
        s["pool"]["oversold_accounts"],
        json!([{"account": "a", "share_total": 110}])
    );
}

// ---------------------------------------------------------------------------------------
// RTE / MOD / WS: allowlist enforcement on every runtime path (§2.5, §3.3)
// ---------------------------------------------------------------------------------------

fn only_b_key() -> String {
    format!("{{ label = \"only-b\", key = \"{ONLY_B}\", allowed_accounts = [\"b\"] }}")
}

#[tokio::test]
async fn restricted_keys_only_reach_allowed_accounts() {
    let e = Env::new(&format!("{}, {}", open_key(), only_b_key())).await;
    for _ in 0..4 {
        let r = e.responses(ONLY_B, None).await;
        assert_eq!(r.status, 200, "{}", r.text);
        assert!(r.text.contains("r-b"), "{}", r.text);
    }
    assert_eq!(e.hits("http"), ["b", "b", "b", "b"]);
    // Fill-first puts the unrestricted key on the first account.
    e.clear_hits();
    assert_eq!(e.responses(OPEN, None).await.status, 200);
    assert_eq!(e.hits("http"), ["a"]);
}

#[tokio::test]
async fn unusable_allowlists_fail_closed_with_key_subscriptions_unavailable() {
    let ghost =
        format!("{{ label = \"ghost\", key = \"{GHOST}\", allowed_accounts = [\"ghost-id\"] }}");
    let e = Env::new(&format!("{}, {}, {ghost}", open_key(), only_b_key())).await;
    let root = e.claim_root().await;

    let dangling = e.responses(GHOST, None).await;
    assert_eq!(dangling.status, 503, "{}", dangling.text);
    for secret in ["ghost-id", "tok-", "example.invalid"] {
        assert!(!dangling.text.contains(secret), "{}", dangling.text);
    }
    assert!(
        e.hits("http").is_empty(),
        "never falls back outside the allowlist"
    );
    e.wait_errors(UNAVAILABLE, 1).await;

    let off = e
        .call(
            Method::PATCH,
            "/admin/v1/accounts/b",
            Some(&root),
            Some(json!({"disabled": true})),
        )
        .await;
    assert_eq!(off.status, 200, "{}", off.text);
    let disabled = e.responses(ONLY_B, None).await;
    assert_eq!(disabled.status, 503, "{}", disabled.text);
    assert!(e.hits("http").is_empty());
    e.wait_errors(UNAVAILABLE, 2).await;

    let gone = e
        .call(
            Method::DELETE,
            "/admin/v1/accounts/b",
            Some(&root),
            Some(json!({"confirm": "b"})),
        )
        .await;
    assert_eq!(gone.status, 200, "{}", gone.text);
    assert_eq!(e.responses(ONLY_B, None).await.status, 503);
    assert!(e.hits("http").is_empty());
    e.wait_errors(UNAVAILABLE, 3).await;

    // The healthy account stays available to keys that are allowed to use it.
    assert_eq!(e.responses(OPEN, None).await.status, 200);
    assert_eq!(e.hits("http"), ["a"]);
}

#[tokio::test]
async fn quota_share_is_enforced_within_the_allowed_subscriptions() {
    let capped = |allowed: &str| {
        format!(
            "{{ label = \"capped\", key = \"{CAPPED}\", quota_share_percent = 30, allowed_accounts = [{allowed}] }}"
        )
    };
    let e = Env::new(&format!("{}, {}", open_key(), capped("\"b\""))).await;
    // b's long window is full: a share-limited key cannot use it.
    let now = SystemTime::now();
    e.router.observe_quota(
        &"b".to_string(),
        &QuotaSnapshot {
            primary: Some(QuotaWindow {
                used_percent: 100.0,
                window_minutes: Some(10080),
                resets_at: Some(now + Duration::from_secs(86_400)),
            }),
            secondary: None,
            plan: None,
        },
        now,
    );
    let r = e.responses(CAPPED, None).await;
    assert_ne!(r.status, 200, "{}", r.text);
    assert!(
        e.hits("http").is_empty(),
        "the healthy outside account a stays off limits"
    );

    e.set_keys(&format!("{}, {}", open_key(), capped("\"a\", \"b\"")))
        .await;
    let r = e.responses(CAPPED, None).await;
    assert_eq!(r.status, 200, "{}", r.text);
    assert_eq!(e.hits("http"), ["a"]);
}

#[tokio::test]
async fn session_affinity_rebinds_when_the_bound_account_leaves_the_allowlist() {
    let both =
        format!("{{ label = \"pair\", key = \"{ONLY_B}\", allowed_accounts = [\"a\", \"b\"] }}");
    let e = Env::with(
        &format!("{}, {both}", open_key()),
        "session_affinity_rebind_on = \"quota\"",
        "",
    )
    .await;
    assert_eq!(e.responses(ONLY_B, Some("sess-1")).await.status, 200);
    let first = e.hits("http")[0].clone();
    let other = if first == "a" { "b" } else { "a" };

    let narrowed =
        format!("{{ label = \"pair\", key = \"{ONLY_B}\", allowed_accounts = [\"{other}\"] }}");
    e.set_keys(&format!("{}, {narrowed}", open_key())).await;
    assert_eq!(e.responses(ONLY_B, Some("sess-1")).await.status, 200);
    assert_eq!(e.hits("http"), [first.as_str(), other], "immediate rebind");

    // The binding moved: widening again keeps the session on its new account.
    e.set_keys(&format!("{}, {both}", open_key())).await;
    assert_eq!(e.responses(ONLY_B, Some("sess-1")).await.status, 200);
    assert_eq!(e.hits("http"), [first.as_str(), other, other]);
}

#[tokio::test]
async fn models_and_exempt_routes_respect_the_allowlist() {
    let ghost =
        format!("{{ label = \"ghost\", key = \"{GHOST}\", allowed_accounts = [\"ghost-id\"] }}");
    let e = Env::new(&format!("{}, {}, {ghost}", open_key(), only_b_key())).await;
    let models = |key: &'static str, path: &'static str| {
        let e = &e;
        async move { send(e.raw(Method::GET, path).bearer_auth(key)).await }
    };
    // The unrestricted key fills its catalog first.
    let all = models(OPEN, "/v1/models").await;
    assert_eq!(all.status, 200, "{}", all.text);
    assert!(all.text.contains("model-only-a") && all.text.contains("model-only-b"));
    e.clear_hits();

    let scoped = models(ONLY_B, "/v1/models").await;
    assert_eq!(scoped.status, 200, "{}", scoped.text);
    assert!(scoped.text.contains("model-only-b"), "{}", scoped.text);
    assert!(!scoped.text.contains("model-only-a"), "{}", scoped.text);
    assert_eq!(
        e.hits("models"),
        ["b"],
        "separate cache partition, allowed account only"
    );
    let codex = models(ONLY_B, "/backend-api/codex/models").await;
    assert_eq!(codex.status, 200, "{}", codex.text);
    assert!(!codex.text.contains("model-only-a"), "{}", codex.text);
    assert!(e.hits("models").iter().all(|a| a == "b"));
    let again = models(OPEN, "/v1/models").await;
    assert!(again.text.contains("model-only-a") && again.text.contains("model-only-b"));

    assert_eq!(models(GHOST, "/v1/models").await.status, 503);

    e.clear_hits();
    for _ in 0..3 {
        let r = models(ONLY_B, "/backend-api/wham/usage").await;
        assert_eq!(r.status, 200, "{}", r.text);
    }
    assert_eq!(e.hits("/backend-api/wham/usage"), ["b", "b", "b"]);
}

/// Frames of one client turn, up to `response.completed`, an error event or the close.
async fn ws_turn(s: &mut Ws) -> Vec<String> {
    s.send(C::Text(
        format!(r#"{{"type":"response.create","model":"{MODEL}","input":[]}}"#).into(),
    ))
    .await
    .unwrap();
    let mut got = Vec::new();
    loop {
        let m = tokio::time::timeout(Duration::from_secs(15), s.next())
            .await
            .expect("turn timed out");
        match m {
            Some(Ok(C::Close(f))) => {
                got.push(format!("close {}", f.map_or(1005, |f| u16::from(f.code))));
                return got;
            }
            Some(Ok(C::Text(t))) => {
                let done = t.contains("response.completed") || t.contains(r#""type":"error""#);
                got.push(t.to_string());
                if done {
                    return got;
                }
            }
            Some(Ok(_)) => {}
            other => panic!("{other:?} after {got:?}"),
        }
    }
}

#[tokio::test]
async fn websocket_turns_follow_the_live_allowlist() {
    let pair = |allowed: &str| {
        format!("{{ label = \"pair\", key = \"{ONLY_B}\", allowed_accounts = [{allowed}] }}")
    };
    let e = Env::new(&format!("{}, {}", open_key(), pair("\"a\", \"b\""))).await;
    let (mut ws, _) = dial_ws(&e.proxy, ONLY_B, &[]).await.unwrap();
    let first = ws_turn(&mut ws).await;
    let pinned = e.hits("turn")[0].clone();
    assert!(
        first.last().unwrap().contains(&format!("r-{pinned}")),
        "{first:?}"
    );
    let other = if pinned == "a" { "b" } else { "a" };

    // Narrowed away from the pinned account: the next replayable turn redials.
    e.set_keys(&format!(
        "{}, {}",
        open_key(),
        pair(&format!("\"{other}\""))
    ))
    .await;
    e.clear_hits();
    let second = ws_turn(&mut ws).await;
    assert!(
        second.last().unwrap().contains(&format!("r-{other}")),
        "{second:?}"
    );
    assert_eq!(e.hits("turn"), [other]);
    assert_eq!(e.hits("handshake"), [other]);

    // No allowed account left: the turn is refused, nothing reaches upstream, the idle
    // upstream socket is dropped and the client socket stays open.
    e.set_keys(&format!("{}, {}", open_key(), pair("\"ghost-id\"")))
        .await;
    e.clear_hits();
    let refused = ws_turn(&mut ws).await;
    let event: Value = serde_json::from_str(refused.last().unwrap()).unwrap();
    assert_eq!(event["type"], "error", "{refused:?}");
    assert_eq!(event["status"], 503, "{refused:?}");
    assert!(e.hits("turn").is_empty() && e.hits("handshake").is_empty());
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !e.hits("ws-closed").contains(&other.to_string()) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "upstream socket on {other} still open after the refusal"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    e.set_keys(&format!("{}, {}", open_key(), pair("\"a\", \"b\"")))
        .await;
    let back = ws_turn(&mut ws).await;
    assert!(
        back.last().unwrap().contains("response.completed"),
        "{back:?}"
    );

    // Deleting the key rejects the next turn.
    e.set_keys(&open_key()).await;
    e.clear_hits();
    let deleted = ws_turn(&mut ws).await;
    let event: Value = serde_json::from_str(deleted.last().unwrap()).unwrap();
    assert_eq!(event["type"], "error", "{deleted:?}");
    assert_eq!(event["status"], 401, "{deleted:?}");
    assert_eq!(event["error"]["code"], "invalid_api_key", "{deleted:?}");
    assert!(e.hits("turn").is_empty());
}

// ---------------------------------------------------------------------------------------
// CLI: root-password, init, doctor (§2.4)
// ---------------------------------------------------------------------------------------

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

struct Cli {
    status: i32,
    stdout: String,
    stderr: String,
}

async fn cli(config: &Path, home: &Path, args: &[&str]) -> Cli {
    let out = tokio::process::Command::new(env!("CARGO_BIN_EXE_ciallopa"))
        .arg("-c")
        .arg(config)
        .args(args)
        .env("HOME", home)
        .env_remove("RUST_LOG")
        .output()
        .await
        .unwrap();
    Cli {
        status: out.status.code().unwrap(),
        stdout: String::from_utf8(out.stdout).unwrap(),
        stderr: String::from_utf8(out.stderr).unwrap(),
    }
}

/// `Root user: <name>` / `Password:  <20 chars>` on stdout.
fn printed_password(out: &Cli, user: &str) -> String {
    assert_eq!(out.status, 0, "{}{}", out.stdout, out.stderr);
    let mut lines = out.stdout.lines();
    assert_eq!(
        lines.next(),
        Some(format!("Root user: {user}").as_str()),
        "{}",
        out.stdout
    );
    let pw = lines
        .next()
        .and_then(|l| l.strip_prefix("Password:  "))
        .unwrap_or_else(|| panic!("{}", out.stdout))
        .to_string();
    assert_policy_password(&pw);
    assert!(!out.stderr.contains(&pw), "password leaked to stderr");
    pw
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn cli_root_password_creates_or_resets_root_and_revokes_live_sessions() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let auth = dir.path().join("auths");
    std::fs::create_dir_all(&auth).unwrap();
    let users = dir.path().join("state").join("users.db");
    let config = dir.path().join("config.toml");
    std::fs::write(
        &config,
        format!(
            "listen = \"127.0.0.1:{}\"\napi_keys = [\"{OPEN}\"]\nupstream = \"http://127.0.0.1:9/backend-api\"\nauth_dir = \"{}\"\n[usage]\nenabled = false\n[ui]\nusers_path = \"{}\"\n",
            free_port(),
            auth.display(),
            users.display()
        ),
    )
    .unwrap();

    let first = printed_password(&cli(&config, &home, &["root-password"]).await, "root");
    assert_eq!(
        std::fs::metadata(&users).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert!(!home.join(".ciallopa").exists(), "HOME must stay untouched");

    let (_server, addr) =
        super::support::start_server(&config, &[("HOME", home.to_str().unwrap())]).await;
    let base = format!("http://{addr}");
    let login = |pw: String| {
        let base = base.clone();
        async move {
            send(
                http_client()
                    .post(format!("{base}/admin/v1/session/login"))
                    .header("sec-fetch-site", "same-origin")
                    .json(&json!({"username": "root", "password": pw})),
            )
            .await
        }
    };
    let get = |cookie: String| {
        let base = base.clone();
        async move {
            send(
                http_client()
                    .get(format!("{base}/admin/v1/config"))
                    .header("cookie", cookie),
            )
            .await
            .status
        }
    };
    let r = login(first.clone()).await;
    assert_eq!(r.status, 200, "{}", r.text);
    let cookie = r.cookie();
    assert_eq!(get(cookie.clone()).await, 200);

    // Reset while the server runs: its sessions die on the next request.
    let second = printed_password(
        &cli(&config, &home, &["root-password", "--username", " Root "]).await,
        "root",
    );
    assert_ne!(first, second);
    assert_eq!(get(cookie).await, 401);
    assert_eq!(login(first).await.status, 401);
    let r = login(second.clone()).await;
    assert_eq!(r.status, 200, "{}", r.text);

    let mismatch = cli(
        &config,
        &home,
        &["root-password", "--username", "someone-else"],
    )
    .await;
    assert_eq!(mismatch.status, 1, "{}", mismatch.stdout);
    assert!(
        mismatch.stderr.contains("root already exists"),
        "{}",
        mismatch.stderr
    );
    assert!(!mismatch.stdout.contains("Password:"));
    assert_eq!(
        login(second).await.status,
        200,
        "a refused run changes nothing"
    );
}

#[tokio::test]
async fn cli_init_writes_a_plain_forwarding_key_and_points_to_root_setup() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let config = dir.path().join("config.toml");
    let out = cli(&config, &home, &["init"]).await;
    assert_eq!(out.status, 0, "{}{}", out.stdout, out.stderr);
    let text = std::fs::read_to_string(&config).unwrap();
    assert!(text.contains("label = \"default\""), "{text}");
    for retired in ["admin = true", "allow_config_write", "allow_reset_consume"] {
        assert!(!text.contains(retired), "init still writes {retired}");
    }
    let cfg = Config::load(&config).unwrap();
    assert_eq!(cfg.advisories(), Vec::<String>::new());
    let key = &cfg.keys()[0];
    assert_eq!(key.label, "default");
    assert!(
        out.stdout.contains(&format!("API key (/v1): {}", key.key)),
        "{}",
        out.stdout
    );
    assert!(!out.stdout.contains("Admin key"), "{}", out.stdout);
    assert!(out.stdout.contains("/ui") && out.stdout.contains("root-password"));
    assert!(!home.join(".ciallopa").join("users.db").exists());
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn cli_doctor_reports_unclaimed_and_claimed_users_without_leaking_root() {
    use axum::response::IntoResponse;
    use base64::Engine;
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let hits = Hits::default();
    let up = serve(Router::new().fallback(move |h: HeaderMap, uri: Uri| {
        let hits = hits.clone();
        async move {
            push(&hits, uri.path(), &account_of(&h));
            if uri.path().ends_with("/codex/responses") {
                axum::http::StatusCode::UNAUTHORIZED.into_response()
            } else {
                "ip=127.0.0.1\n".into_response()
            }
        }
    }))
    .await;
    let auth = dir.path().join("auths");
    std::fs::create_dir_all(&auth).unwrap();
    let exp = SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 3 * 86_400;
    let claims =
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(format!(r#"{{"exp":{exp}}}"#));
    std::fs::write(
        auth.join("codex-ok.json"),
        json!({"type":"codex","email":"ok@example.invalid","access_token":format!("e30.{claims}.sig"),
            "refresh_token":"rt-doctor","account_id":"codex-ok"})
        .to_string(),
    )
    .unwrap();
    let usage = ciallopa_core::config::UsageConfig {
        path: dir.path().join("usage.db"),
        ..Default::default()
    };
    let rec = ciallopa_usage::Recorder::open_as(&usage, "doctor-users").unwrap();
    rec.shutdown();
    drop(rec);
    let c = rusqlite::Connection::open(&usage.path).unwrap();
    c.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
        .unwrap();
    drop(c);
    let state = dir.path().join("state");
    let users = state.join("users.db");
    let config = dir.path().join("config.toml");
    std::fs::write(
        &config,
        format!(
            "listen = \"127.0.0.1:{}\"\napi_keys = [\"{OPEN}\"]\nupstream = \"http://{up}/backend-api\"\nauth_dir = \"{}\"\n[usage]\npath = \"{}\"\n[ui]\nusers_path = \"{}\"\n",
            free_port(),
            auth.display(),
            usage.path.display(),
            users.display()
        ),
    )
    .unwrap();
    let check = |report: &Value| {
        report["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["id"] == "users.db")
            .unwrap_or_else(|| panic!("no users.db check: {report:#}"))
            .clone()
    };

    let out = cli(&config, &home, &["doctor", "--json"]).await;
    let report: Value = serde_json::from_str(&out.stdout).unwrap();
    assert_eq!(out.status, 0, "{report:#}");
    let users_check = check(&report);
    assert_eq!(users_check["status"], "warn", "{users_check}");
    assert!(
        users_check.to_string().contains("unclaimed"),
        "{users_check}"
    );
    assert!(
        !state.exists(),
        "doctor must not create the users directory or database"
    );

    let claimed = cli(&config, &home, &["root-password", "--username", ROOT]).await;
    printed_password(&claimed, ROOT);
    let mode = std::fs::metadata(&users).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);

    let out = cli(&config, &home, &["doctor", "--json"]).await;
    let report: Value = serde_json::from_str(&out.stdout).unwrap();
    assert_eq!(out.status, 0, "{report:#}");
    let users_check = check(&report);
    assert_eq!(users_check["status"], "pass", "{users_check}");
    assert_eq!(
        users_check["evidence"]["root_claimed"], true,
        "{users_check}"
    );
    assert_eq!(users_check["evidence"]["schema"], 1, "{users_check}");
    let human = cli(&config, &home, &["doctor", "-v"]).await;
    for text in [&out.stdout, &out.stderr, &human.stdout, &human.stderr] {
        assert!(
            !text.contains(ROOT),
            "doctor leaks the root username: {text}"
        );
    }
    assert_eq!(
        std::fs::metadata(&users).unwrap().permissions().mode() & 0o777,
        0o600
    );
}
