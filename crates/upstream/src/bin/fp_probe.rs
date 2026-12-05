//! Fingerprint probe: issues the same requests through `build_reqwest` that
//! Codex CLI issues at startup, so fpserver can record JA4 + Akamai h2.
//! Usage: fp-probe [base_url]   (trust a custom CA with SSL_CERT_FILE)
use ciallopa_core::config::PINNED_CODEX_VERSION;
use ciallopa_upstream::{build_reqwest, ClientOptions};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let base = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "https://chatgpt.com/backend-api".into());
    let c = build_reqwest(&ClientOptions::default())?;
    let models = format!("/codex/models?client_version={PINNED_CODEX_VERSION}");
    let ua = format!("codex_exec/{PINNED_CODEX_VERSION} (Debian 13.0.0; x86_64) dumb");
    for path in [models.as_str(), "/wham/accounts/check"] {
        let r = c
            .get(format!("{base}{path}"))
            .header("originator", "codex_exec")
            .header("user-agent", ua.as_str())
            .header("authorization", "Bearer fake")
            .send()
            .await?;
        println!("{path} -> {} {:?}", r.status(), r.version());
    }
    // Responses WebSocket handshake through the same dialer the proxy uses.
    let up = ciallopa_upstream::UpstreamClient {
        base_url: base.trim_end_matches('/').to_string(),
        pools: std::sync::Arc::new(ciallopa_upstream::ClientPool::new(ClientOptions::default())),
        drain: Default::default(),
    };
    let mut h = http::HeaderMap::new();
    h.insert("authorization", "Bearer fake".parse()?);
    h.insert("user-agent", ua.parse()?);
    h.insert("originator", "codex_exec".parse()?);
    match up.ws_connect("/codex/responses", h).await {
        Ok(_) => println!("ws -> connected"),
        Err(e) => println!("ws -> {e}"),
    }
    Ok(())
}
