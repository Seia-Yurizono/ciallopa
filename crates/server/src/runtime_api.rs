//! Small live snapshot for the 系统 page (`/admin/v1/runtime`) and the page metadata every view reads
//! (`/admin/v1/meta`).
use axum::{extract::State, routing::get, Json, Router};
use ciallopa_forward::AppState;
use serde_json::{json, Value};

pub fn routes(state: AppState) -> Router {
    Router::new()
        .route("/admin/v1/runtime", get(snapshot))
        .route("/admin/v1/meta", get(meta))
        .with_state(state)
}

async fn meta() -> Json<Value> {
    Json(json!({"errors": ciallopa_core::catalog::ERROR_CATALOG,
                "settings_schema": ciallopa_core::settings::SCHEMA}))
}

#[cfg(target_os = "linux")]
fn rss_bytes() -> Option<u64> {
    let statm = std::fs::read_to_string("/proc/self/statm").ok()?;
    let pages: u64 = statm.split_whitespace().nth(1)?.parse().ok()?;
    // SAFETY: sysconf takes a constant selector and no pointers.
    let size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    pages.checked_mul(size.try_into().ok()?)
}

#[cfg(not(target_os = "linux"))]
fn rss_bytes() -> Option<u64> {
    None
}

async fn snapshot(State(st): State<AppState>) -> Json<Value> {
    let cfg = st.config.load();
    let drain = &st.upstream.drain;
    let [inflight, ws, body, ws_msg] = drain.rejected_by();
    Json(json!({
        "inflight": drain.inflight(), "limit": cfg.max_inflight_requests,
        "ws_connections": drain.ws_connections(), "ws_limit": cfg.ws_max_connections,
        "buffered_bytes": drain.body_bytes(), "buffered_limit": cfg.max_buffered_body_mb.saturating_mul(1 << 20),
        "draining": drain.phase() != ciallopa_upstream::drain::Phase::Running,
        "refused_by_reason": {"inflight":inflight,"ws":ws,"body":body,"ws_msg":ws_msg},
        "rss_bytes":rss_bytes()
    }))
}
