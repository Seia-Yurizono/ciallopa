use async_trait::async_trait;
use ciallopa_core::*;
use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};

/// Fixed credentials and a precomputed snapshot, with explicit mutations for admin tests.
pub struct FixedStore {
    accounts: RwLock<Arc<[Account]>>,
    generation: AtomicU64,
    rotating_tokens: bool,
    pub refreshed: AtomicUsize,
    pub relogin: Mutex<HashSet<AccountId>>,
}
impl FixedStore {
    pub fn new(ids: &[&str]) -> Self {
        Self::with_accounts(
            ids.iter()
                .map(|id| Account {
                    id: (*id).into(),
                    email: None,
                    chatgpt_account_id: Some(format!("acct-{id}")),
                    plan_type: None,
                    priority: 0,
                    weight: 1,
                    disabled: false,
                })
                .collect(),
        )
    }
    pub fn with_accounts(mut accounts: Vec<Account>) -> Self {
        accounts.sort_by(|a, b| a.id.cmp(&b.id));
        Self {
            accounts: RwLock::new(accounts.into()),
            generation: AtomicU64::new(0),
            rotating_tokens: false,
            refreshed: AtomicUsize::new(0),
            relogin: Mutex::default(),
        }
    }
    pub fn rotating(ids: &[&str]) -> Self {
        Self {
            rotating_tokens: true,
            ..Self::new(ids)
        }
    }
    pub fn update(&self, change: impl FnOnce(&mut Vec<Account>)) {
        let mut snapshot = self.accounts.write().unwrap();
        let mut accounts = snapshot.to_vec();
        change(&mut accounts);
        accounts.sort_by(|a, b| a.id.cmp(&b.id));
        *snapshot = accounts.into();
        self.generation.fetch_add(1, Ordering::Release);
    }
}
#[async_trait]
impl AccountStore for FixedStore {
    fn accounts(&self) -> Arc<[Account]> {
        self.accounts.read().unwrap().clone()
    }
    fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }
    async fn credentials(&self, id: &AccountId) -> Result<Credentials, AuthError> {
        let access_token = if self.rotating_tokens {
            let generation = if self.refreshed.load(Ordering::SeqCst) > 0 {
                2
            } else {
                1
            };
            format!("tok-{id}-{generation}")
        } else {
            format!("tok-{id}")
        };
        Ok(Credentials {
            account: id.clone(),
            access_token,
            chatgpt_account_id: Some(format!("acct-{id}")),
        })
    }
    async fn force_refresh(&self, id: &AccountId) -> Result<Credentials, AuthError> {
        self.refreshed.fetch_add(1, Ordering::SeqCst);
        self.credentials(id).await
    }
    async fn manual_refresh(&self, id: &AccountId) -> Result<Credentials, AuthError> {
        self.force_refresh(id).await
    }
    async fn reload(&self) -> Result<(), AuthError> {
        Ok(())
    }
    async fn relogin_required(&self) -> Vec<AccountId> {
        self.relogin.lock().unwrap().iter().cloned().collect()
    }
}

#[derive(Default)]
pub struct RecordingRouter(pub Mutex<Vec<(String, Outcome)>>);
impl Router for RecordingRouter {
    fn select(&self, req: &RouteRequest, accounts: &[Account]) -> Result<Selection, RouteError> {
        accounts
            .iter()
            .find(|a| !req.exclude.contains(&a.id))
            .map(|a| Selection {
                account: a.id.clone(),
                from_binding: false,
            })
            .ok_or(RouteError::NoAccounts)
    }
    fn report(&self, _: &RouteRequest, id: &AccountId, outcome: &Outcome) {
        self.0.lock().unwrap().push((id.clone(), outcome.clone()));
    }
    fn cooling_until(&self, _: &AccountId) -> Option<std::time::SystemTime> {
        None
    }
    fn model_cooling_until(&self, _: &AccountId, _: &str) -> Option<std::time::SystemTime> {
        None
    }
    fn note_attempt(&self, _: &AccountId) {}
    fn content_ok(&self, _: &AccountId, _: &str) {}
}

pub async fn serve(app: axum::Router) -> String {
    let ln = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = ln.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(
            ln,
            app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await
        .unwrap()
    });
    format!("127.0.0.1:{}", addr.port())
}

/// Socket I/O stays on the real clock; one configured second is 100 ms in these fixtures.
pub const TIME_UNIT: std::time::Duration = std::time::Duration::from_millis(100);

pub fn units(seconds: u32) -> std::time::Duration {
    TIME_UNIT * seconds
}

pub fn millis(milliseconds: u64) -> std::time::Duration {
    TIME_UNIT.mul_f64(milliseconds as f64 / 1000.0)
}

pub fn proxy_state(
    mut config: Config,
    accounts: Arc<dyn AccountStore>,
    router: Arc<dyn Router>,
    usage: Option<Arc<ciallopa_usage::Recorder>>,
) -> ciallopa_forward::AppState {
    config.upstream_opts.time_unit = TIME_UNIT;
    let state = app_state(config, accounts, router, usage);
    state.upstream.pools.allow_any_cookie_host_for_tests();
    state
}

/// H-01: a default `ui.users_path` (the developer's `~/.ciallopa/users.db`) moves into a fresh
/// directory under the target dir, so no test ever touches the real one.
pub fn isolate_users(config: &mut Config) {
    static N: AtomicUsize = AtomicUsize::new(0);
    let default = Config::parse("").unwrap().ui.users_path;
    if config.ui.users_path == default || config.ui.users_path.starts_with("~") {
        config.ui.users_path = std::path::PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
            .join(format!(
                "users-{}-{}",
                std::process::id(),
                N.fetch_add(1, Ordering::Relaxed)
            ))
            .join("users.db");
    }
}

/// [`isolate_users`] for fixtures that build their own `AppState`.
pub fn isolated(mut config: Config) -> Config {
    isolate_users(&mut config);
    config
}

pub fn app_state(
    mut config: Config,
    accounts: Arc<dyn AccountStore>,
    router: Arc<dyn Router>,
    usage: Option<Arc<ciallopa_usage::Recorder>>,
) -> ciallopa_forward::AppState {
    isolate_users(&mut config);
    let upstream = ciallopa_upstream::UpstreamClient::new(&config).unwrap();
    ciallopa_forward::AppState {
        accounts,
        router,
        upstream: Arc::new(upstream),
        usage,
        config: Arc::new(config.into()),
        egress: Default::default(),
    }
}

/// Password of the root user every management fixture claims.
pub const ROOT_PW: &str = "Root-Passw0rd-test";

/// Claims root (`root` / [`ROOT_PW`]) on the app at `addr`, or signs in when it is claimed
/// already, and returns the session cookie pair (`ciallopa_session=...`).
pub async fn root_cookie(addr: impl std::fmt::Display) -> String {
    let body = serde_json::json!({"username": "root", "password": ROOT_PW});
    let post = |path: &str| {
        http_client()
            .post(format!("http://{addr}/admin/v1/session/{path}"))
            .header("sec-fetch-site", "same-origin")
            .json(&body)
            .send()
    };
    let mut r = post("setup").await.unwrap();
    if r.status() == 409 {
        r = post("login").await.unwrap();
    }
    assert_eq!(r.status(), 200, "root session on {addr}");
    let v = r.headers()["set-cookie"].to_str().unwrap();
    v.split_once(';').map_or(v, |p| p.0).to_string()
}

/// Root session for the management plane at `addr` (`host:port`, optionally `http://`).
/// Cached per address and revalidated, so a reused port never hands out a stale cookie.
pub async fn mgmt(addr: impl std::fmt::Display) -> String {
    static CACHE: std::sync::LazyLock<
        tokio::sync::Mutex<std::collections::HashMap<String, String>>,
    > = std::sync::LazyLock::new(Default::default);
    let addr = addr.to_string();
    let addr = addr.trim_start_matches("http://").to_string();
    let mut cache = CACHE.lock().await;
    if let Some(cookie) = cache.get(&addr) {
        let live = http_client()
            .get(format!("http://{addr}/admin/v1/session"))
            .header("cookie", cookie)
            .send()
            .await
            .ok();
        if let Some(r) = live {
            let v: serde_json::Value = r.json().await.unwrap_or_default();
            if v["state"] == "ready" {
                return cookie.clone();
            }
        }
    }
    let cookie = root_cookie(&addr).await;
    cache.insert(addr, cookie.clone());
    cookie
}

/// [`root_cookie`] for an in-process router driven with `oneshot`.
pub async fn oneshot_root_cookie(app: &axum::Router) -> String {
    use tower::ServiceExt;
    let req = axum::http::Request::post("/admin/v1/session/setup")
        .header("content-type", "application/json")
        .header("sec-fetch-site", "same-origin")
        .body(axum::body::Body::from(
            serde_json::json!({"username": "root", "password": ROOT_PW}).to_string(),
        ))
        .unwrap();
    let r = app.clone().oneshot(req).await.unwrap();
    assert_eq!(r.status(), 200, "root setup");
    let v = r.headers()["set-cookie"].to_str().unwrap();
    v.split_once(';').map_or(v, |p| p.0).to_string()
}

/// [`user_cookie`] for an in-process router driven with `oneshot`.
pub async fn oneshot_user_cookie(app: &axum::Router, root: &str, name: &str, role: &str) -> String {
    use tower::ServiceExt;
    let post = |path: &str, cookie: Option<&str>, body: serde_json::Value| {
        let mut req = axum::http::Request::post(path).header("content-type", "application/json");
        if let Some(cookie) = cookie {
            req = req.header("cookie", cookie);
        }
        app.clone()
            .oneshot(req.body(axum::body::Body::from(body.to_string())).unwrap())
    };
    let r = post(
        "/admin/v1/users",
        Some(root),
        serde_json::json!({"username": name, "role": role}),
    )
    .await
    .unwrap();
    assert_eq!(r.status(), 201, "create {name}");
    let body = axum::body::to_bytes(r.into_body(), 1 << 16).await.unwrap();
    let created: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let password = created["generated_password"].as_str().unwrap();
    let r = post(
        "/admin/v1/session/login",
        None,
        serde_json::json!({"username": name, "password": password}),
    )
    .await
    .unwrap();
    assert_eq!(r.status(), 200, "{name} session");
    let v = r.headers()["set-cookie"].to_str().unwrap();
    v.split_once(';').map_or(v, |p| p.0).to_string()
}

/// Creates `name` with `role` through the root session and returns its own session cookie.
pub async fn user_cookie(
    addr: impl std::fmt::Display,
    root: &str,
    name: &str,
    role: &str,
) -> String {
    let created: serde_json::Value = http_client()
        .post(format!("http://{addr}/admin/v1/users"))
        .header("cookie", root)
        .json(&serde_json::json!({"username": name, "role": role}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let password = created["generated_password"].as_str().unwrap();
    let r = http_client()
        .post(format!("http://{addr}/admin/v1/session/login"))
        .json(&serde_json::json!({"username": name, "password": password}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200, "{name} session on {addr}");
    let v = r.headers()["set-cookie"].to_str().unwrap();
    v.split_once(';').map_or(v, |p| p.0).to_string()
}

/// Each fixture has its own loopback port; share the client's expensive trust setup.
pub fn http_client() -> reqwest::Client {
    static CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
    CLIENT.get_or_init(reqwest::Client::new).clone()
}

/// Starts the server on a free port and returns it with the address it logged.
pub async fn start_server(
    config: &std::path::Path,
    env: &[(&str, &str)],
) -> (tokio::process::Child, std::net::SocketAddr) {
    let (child, addr, mut lines) = start_server_with_logs(config, env).await;
    tokio::spawn(async move { while let Ok(Some(_)) = lines.next_line().await {} });
    (child, addr)
}

type Logs = tokio::io::Lines<tokio::io::BufReader<tokio::process::ChildStderr>>;

pub async fn wait_log(lines: &mut Logs, text: &str, seconds: u64) -> String {
    tokio::time::timeout(std::time::Duration::from_secs(seconds), async {
        let mut tail = std::collections::VecDeque::new();
        while let Some(line) = lines.next_line().await.unwrap() {
            if line.contains(text) {
                return line;
            }
            if tail.len() == 20 {
                tail.pop_front();
            }
            tail.push_back(line);
        }
        let tail = Vec::from(tail).join("\n");
        panic!("server exited before logging {text}:\n{tail}");
    })
    .await
    .unwrap_or_else(|_| panic!("server did not log {text} within {seconds}s"))
}

pub async fn start_server_with_logs(
    config: &std::path::Path,
    env: &[(&str, &str)],
) -> (tokio::process::Child, std::net::SocketAddr, Logs) {
    use std::process::Stdio;
    use tokio::io::{AsyncBufReadExt, BufReader};

    // A fixed `listen` port picked by a fixture can be taken by an unrelated outgoing
    // connection before the child binds it (the local ephemeral range may be small).
    // Only that bind failure is retried; any other early exit still fails the test.
    for _ in 0..20 {
        let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_ciallopa"));
        if !env.iter().any(|(k, _)| *k == "HOME") {
            // H-01: `~` (users.db, affinity file) stays inside the fixture, stable across restarts.
            let home = config.parent().unwrap().join(".home");
            std::fs::create_dir_all(&home).unwrap();
            command.env("HOME", home);
        }
        let mut child = command
            .arg("-c")
            .arg(config)
            .arg("serve")
            .env("RUST_LOG", "info")
            .envs(env.iter().copied())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut lines = BufReader::new(child.stderr.take().unwrap()).lines();
        let wait = async {
            let mut tail = Vec::new();
            while let Some(line) = lines.next_line().await.unwrap() {
                if line.contains("ciallopa listening") {
                    return Ok(line);
                }
                tail.push(line);
            }
            Err(tail.join("\n"))
        };
        let line = match tokio::time::timeout(std::time::Duration::from_secs(10), wait).await {
            Ok(Ok(line)) => line,
            Ok(Err(tail)) if tail.contains("Address already in use") => {
                let _ = child.wait().await;
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                continue;
            }
            Ok(Err(tail)) => panic!("server exited before logging ciallopa listening:\n{tail}"),
            Err(_) => panic!("server did not log ciallopa listening within 10s"),
        };
        let at = line.split("listen=").nth(1).expect("listen field");
        let addr: String = at
            .chars()
            .take_while(|c| c.is_ascii_digit() || *c == '.' || *c == ':')
            .collect();
        return (child, addr.parse().unwrap(), lines);
    }
    panic!("the configured listen port stayed in use");
}

pub type Ws =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;
pub async fn dial_ws(
    proxy: &str,
    key: &str,
    headers: &[(&'static str, &str)],
) -> Result<(Ws, http::Response<Option<Vec<u8>>>), tokio_tungstenite::tungstenite::Error> {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let mut req = format!("ws://{proxy}/v1/responses")
        .into_client_request()
        .unwrap();
    req.headers_mut()
        .insert("authorization", format!("Bearer {key}").parse().unwrap());
    for (k, v) in headers {
        req.headers_mut().insert(*k, v.parse().unwrap());
    }
    tokio_tungstenite::connect_async(req).await
}

pub fn completed(id: &str) -> String {
    serde_json::json!({"type":"response.completed","response":{"id":id}}).to_string()
}

pub fn ws_turns(
    ws: axum::extract::WebSocketUpgrade,
    mut frames: impl FnMut(&str) -> Vec<String> + Send + 'static,
) -> axum::response::Response {
    use axum::extract::ws::Message;
    ws.on_upgrade(move |mut socket| async move {
        while let Some(Ok(m)) = socket.recv().await {
            let Message::Text(t) = m else { continue };
            for frame in frames(t.as_str()) {
                if socket.send(Message::Text(frame.into())).await.is_err() {
                    return;
                }
            }
        }
    })
}
