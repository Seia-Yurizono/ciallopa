//! Read-only status of the local price table loaded by the settings watcher.
use crate::settings::Settings;
use axum::{extract::State, Json};
use serde_json::{json, Value};
use std::sync::Arc;

pub(crate) async fn status(State(s): State<Arc<Settings>>) -> Json<Value> {
    let cfg = s.st.config.load();
    let path = &cfg.usage.prices;
    let updated_ms = std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64);
    let (models, unpriced, ignored, custom) = match &s.st.usage {
        Some(u) => {
            let t = u.prices();
            let now = ciallopa_usage::now_ms();
            let one = ciallopa_usage::prices::Usage {
                input: 1,
                cached: 0,
                cache_write: 0,
                output: 1,
            };
            let used = u
                .models_since(now - 30 * 86_400_000)
                .await
                .unwrap_or_default();
            let unpriced: Vec<String> = used
                .into_iter()
                .filter(|m| {
                    t.cost(Some(m), ciallopa_usage::Tier::Standard, one)
                        .is_none()
                })
                .collect();
            let custom: Vec<Value> = t
                .models
                .iter()
                .filter(|e| e.custom)
                .map(|e| {
                    json!({"model": ciallopa_usage::prices::label(e), "in": e.input,
                            "cache": e.cache, "out": e.out,
                            "summary": ciallopa_usage::prices::fmt_entry(e)})
                })
                .collect();
            (t.models.len(), unpriced, t.ignore.clone(), custom)
        }
        None => (0, vec![], vec![], vec![]),
    };
    Json(json!({
        "usage_enabled": s.st.usage.is_some(),
        "path": path.display().to_string(),
        "models": models,
        "updated_ms": updated_ms.filter(|_| models > 0),
        "unpriced": unpriced,
        "ignored": ignored,
        "custom": custom,
    }))
}
