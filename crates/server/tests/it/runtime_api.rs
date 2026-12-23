use axum::body::{to_bytes, Body};
use ciallopa_core::Config;
use ciallopa_forward::AppState;
use ciallopa_usage::Recorder;
use http::{Request, StatusCode};
use serde_json::Value;
use std::sync::Arc;
use tower::ServiceExt;

const ADMIN: &str = "sk-runtime-admin-0123456789";
const READER: &str = "sk-runtime-reader-0123456789";

/// `auth` is a full header: `("authorization", "Bearer …")` or `("cookie", "ciallopa_session=…")`.
async fn get(
    app: &axum::Router,
    path: &str,
    auth: Option<(&str, &str)>,
) -> axum::response::Response {
    let mut req = Request::get(path);
    if let Some((name, value)) = auth {
        req = req.header(name, value);
    }
    app.clone()
        .oneshot(req.body(Body::empty()).unwrap())
        .await
        .unwrap()
}

async fn json(response: axum::response::Response) -> Value {
    assert_eq!(response.status(), StatusCode::OK);
    serde_json::from_slice(&to_bytes(response.into_body(), 1 << 20).await.unwrap()).unwrap()
}

#[tokio::test]
async fn runtime_needs_a_session_and_reports_live_state_without_config_file_reads() {
    for usage_enabled in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = Config::parse(&format!(
            "api_keys = [{{label='admin', key='{ADMIN}'}}, {{label='reader', key='{READER}'}}]\n\
             proxy_url = 'http://demo:private-password@127.0.0.1:7890'\nmax_inflight_requests = 1\n"
        ))
        .unwrap();
        cfg.auth_dir = dir.path().join("auths");
        cfg.usage.path = dir.path().join("usage.db");
        let rec = usage_enabled.then(|| Recorder::open_as(&cfg.usage, "runtime-test").unwrap());
        let state = AppState {
            accounts: Arc::new(
                ciallopa_auth::FileAccountStore::open(cfg.auth_dir.clone())
                    .await
                    .unwrap(),
            ),
            router: Arc::new(ciallopa_routing::CpaRouter::new(cfg.routing.clone())),
            upstream: Arc::new(ciallopa_upstream::UpstreamClient::new(&cfg).unwrap()),
            usage: rec,
            config: Arc::new(crate::support::isolated(cfg).into()),
            egress: Default::default(),
        };
        let drain = state.upstream.drain.clone();
        let _lease = drain.admit(1).unwrap();
        assert!(drain.admit(1).is_err());
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "").unwrap();
        let settings = ciallopa::settings::Settings::new(state, Some(path.clone()), None);
        let app = ciallopa::build_app_with(settings.clone());
        let root = crate::support::oneshot_root_cookie(&app).await;
        let viewer = crate::support::oneshot_user_cookie(&app, &root, "viewer", "viewer").await;
        let admin = Some(("cookie", root.as_str()));

        for path in [
            "/admin/v1/config",
            "/admin/v1/runtime",
            "/admin/v1/meta",
            "/admin/v1/keys/status",
        ] {
            // API keys are runtime credentials only; any session may read.
            let bearer = |key| format!("Bearer {key}");
            for (auth, expected) in [
                (None, StatusCode::UNAUTHORIZED),
                (
                    Some(("authorization", bearer("wrong-key"))),
                    StatusCode::UNAUTHORIZED,
                ),
                (
                    Some(("authorization", bearer(READER))),
                    StatusCode::UNAUTHORIZED,
                ),
                (
                    Some(("authorization", bearer(ADMIN))),
                    StatusCode::UNAUTHORIZED,
                ),
                (Some(("cookie", viewer.clone())), StatusCode::OK),
            ] {
                let auth = auth.as_ref().map(|(n, v)| (*n, v.as_str()));
                assert_eq!(get(&app, path, auth).await.status(), expected, "{path}");
            }
        }
        let meta = json(get(&app, "/admin/v1/meta", admin).await).await;
        assert_eq!(
            meta["errors"],
            serde_json::json!(ciallopa_core::catalog::ERROR_CATALOG)
        );
        assert_eq!(
            meta["settings_schema"],
            serde_json::json!(ciallopa_core::settings::SCHEMA)
        );
        let _handshake = drain.ws_slot(1).unwrap();
        assert!(drain.ws_slot(1).is_err());
        for mut permit in [drain.body_permit(), drain.ws_permit()] {
            assert!(drain
                .reserve_body(&mut permit, 2, 1, std::time::Duration::ZERO)
                .await
                .is_err());
        }
        let live = json(get(&app, "/admin/v1/runtime", admin).await).await;
        assert_eq!(live.as_object().unwrap().len(), 9);
        assert_eq!(live["inflight"], 1);
        assert_eq!(
            live["ws_connections"], 1,
            "an in-progress handshake holds a slot"
        );
        assert_eq!(
            live["refused_by_reason"],
            serde_json::json!({"inflight":1,"ws":1,"body":1,"ws_msg":1})
        );
        if cfg!(target_os = "linux") {
            assert!(live["rss_bytes"].as_u64().unwrap() > 0);
        }
        assert!(!live.to_string().contains("private-password"));

        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert_eq!(
            get(&app, "/admin/v1/config", admin).await.status(),
            StatusCode::INTERNAL_SERVER_ERROR
        );

        assert_eq!(
            json(get(&app, "/admin/v1/runtime", admin).await).await["limit"],
            1
        );
    }
}
