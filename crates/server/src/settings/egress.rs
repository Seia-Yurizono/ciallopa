//! One credential-free egress probe for doctor and the management API.
use super::{cs, csrf, err, Config, S};
use axum::{
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use serde::Deserialize;
use serde_json::json;
use std::time::Duration;

pub(crate) fn probe(
    cfg: &Config,
    timeout: Duration,
) -> Result<(reqwest::Client, reqwest::Url), String> {
    let mut url = reqwest::Url::parse(&cfg.upstream).map_err(|e| format!("upstream: {e}"))?;
    url.set_path("/cdn-cgi/trace");
    url.set_query(None);
    url.set_fragment(None);
    let client = ciallopa_upstream::build_reqwest(&ciallopa_upstream::ClientOptions {
        proxy_url: cfg.effective_proxy(),
        connect_timeout: Some(timeout),
        cloudflare_cookies: false,
        ipv6: cfg.ipv6,
    })
    .map_err(|e| format!("proxy_url: {e}"))?;
    Ok((client, url))
}

#[derive(Deserialize, Default)]
pub(super) struct ProxyTestReq {
    /// Candidate address (may be unsaved). Absent = the saved `proxy_url`; the masked form of
    /// the saved one (`user:***@…`) also means the saved one. `""` = direct.
    proxy_url: Option<String>,
}

/// Egress check: `GET <upstream origin>/cdn-cgi/trace` through the candidate proxy with a
/// fresh client: no account, no credentials, no cookies, not the account pools.
pub(super) async fn proxy_test(
    State(s): State<S>,
    headers: HeaderMap,
    body: Option<Json<ProxyTestReq>>,
) -> Response {
    if let Some(r) = csrf(&headers) {
        return r;
    }
    let req = body.map(|b| b.0).unwrap_or_default();
    let saved = s
        .read_file()
        .ok()
        .and_then(|t| Config::parse(&t).ok())
        .unwrap_or_else(|| Config::clone(&s.st.config.load()))
        .proxy_url;
    let url = match req.proxy_url {
        None => saved,
        Some(u) if u.trim() == cs::mask_proxy(&saved) => saved,
        Some(u) => u.trim().to_string(),
    };
    let running = s.st.config.load();
    let mut candidate = Config::clone(&running);
    candidate.proxy_url = url;
    candidate.proxy_enabled = true;
    if let Err(e) = candidate.validate() {
        return err(StatusCode::UNPROCESSABLE_ENTITY, &e.to_string());
    }
    let timeout = Duration::from_secs(running.upstream_opts.connect_timeout_secs.clamp(1, 15));
    let (client, target) = match probe(&candidate, timeout) {
        Ok(pair) => pair,
        Err(e) => return err(StatusCode::UNPROCESSABLE_ENTITY, &e),
    };
    let proxy = candidate.effective_proxy();
    let mut out = json!({
        "proxy": cs::mask_proxy(&proxy),
        "direct": proxy.is_empty(),
        "target": target.as_str(),
    });
    let t0 = std::time::Instant::now();
    let res = client
        .get(target)
        .timeout(Duration::from_secs(20))
        .send()
        .await;
    match res {
        Ok(r) => {
            let status = r.status();
            let text = r.text().await.unwrap_or_default();
            for (k, v) in text.lines().filter_map(|l| l.split_once('=')) {
                if matches!(k, "ip" | "loc" | "colo" | "http" | "tls") {
                    out[k] = json!(v.trim());
                }
            }
            let ok = status.is_success() && out["ip"].is_string();
            out["ok"] = json!(ok);
            out["status"] = json!(status.as_u16());
            if !ok {
                out["error"] = json!(format!("unexpected response: HTTP {}", status.as_u16()));
            }
        }
        Err(e) => {
            out["ok"] = json!(false);
            out["stage"] = json!(if e.is_timeout() {
                "timeout"
            } else if e.is_connect() {
                "connect"
            } else {
                "transport"
            });
            out["error"] = json!(e.without_url().to_string());
        }
    }
    out["latency_ms"] = json!(t0.elapsed().as_millis() as u64);
    Json(out).into_response()
}
