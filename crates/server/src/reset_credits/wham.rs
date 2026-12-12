//! Decode the upstream usage payload independently from quota polling and redemption.
use super::{short, QuotaObs};
use serde_json::{json, Value};

/// The `/wham/usage` fields the quota snapshot does not keep: the reset-card count,
/// `rate_limit.allowed`, and `rate_limit.limit_reached`.
pub fn usage_extras(v: &Value) -> (Option<i64>, Option<bool>, Option<bool>) {
    let rc = v.get("rate_limit_reset_credits");
    let count = rc
        .and_then(|r| r.get("available_count"))
        .or(rc.filter(|r| r.is_number()))
        .and_then(Value::as_i64)
        .filter(|n| *n >= 0);
    let allowed = v.pointer("/rate_limit/allowed").and_then(Value::as_bool);
    let reached = v
        .pointer("/rate_limit/limit_reached")
        .and_then(Value::as_bool);
    (count, allowed, reached)
}

/// `GET /wham/usage` (codex-rs `backend-client` `get_rate_limits`) → snapshot. Windows map like
/// the `x-codex-{primary,secondary}-*` headers: primary = short window, secondary = weekly.
pub fn usage_to_quota(v: &Value, now_s: i64) -> Option<QuotaObs> {
    let rl = v.get("rate_limit").filter(|r| r.is_object())?;
    let win = |k: &str| {
        let w = rl.get(k).filter(|w| w.is_object())?;
        let pct = w
            .get("used_percent")
            .and_then(Value::as_f64)
            .filter(|p| (0.0..=100.0).contains(p))?;
        let reset = w
            .get("reset_at")
            .and_then(Value::as_i64)
            .filter(|r| *r > 0)
            .or_else(|| {
                w.get("reset_after_seconds")
                    .and_then(Value::as_i64)
                    .and_then(|a| now_s.checked_add(a))
            });
        let mins = w
            .get("limit_window_seconds")
            .and_then(Value::as_i64)
            .filter(|s| *s > 0)
            .map(|s| s / 60);
        Some((pct, reset, mins))
    };
    let (p, s) = (win("primary_window"), win("secondary_window"));
    if p.is_none() && s.is_none() {
        return None;
    }
    let (cards, _, _) = usage_extras(v);
    let mut q = QuotaObs {
        plan: v
            .get("plan_type")
            .and_then(Value::as_str)
            .map(|p| p.trim().to_ascii_lowercase())
            .filter(|p| !p.is_empty()),
        p_pct: p.map(|w| w.0),
        p_reset: p.and_then(|w| w.1),
        p_window_min: p.and_then(|w| w.2),
        s_pct: s.map(|w| w.0),
        s_reset: s.and_then(|w| w.1),
        s_window_min: s.and_then(|w| w.2),
        cards,
        ..Default::default()
    };
    // `credits` / `spend_control` as in codex-rs `RateLimitStatusPayload`; the balance is a
    // decimal string. `overage_limit_reached` is not in Codex's model but is sent upstream.
    if let Some(c) = v.get("credits").filter(|c| c.is_object()) {
        let flag = |k: &str| c.get(k).and_then(Value::as_bool);
        let balance = c.get("balance").and_then(|b| match b {
            Value::String(s) => s.trim().parse::<f64>().ok(),
            other => other.as_f64(),
        });
        let spend = v
            .get("spend_control")
            .and_then(|s| s.get("reached"))
            .and_then(Value::as_bool);
        q.set_credits(
            flag("has_credits"),
            flag("unlimited"),
            balance,
            flag("overage_limit_reached"),
            spend,
        );
    }
    Some(q)
}

pub(super) fn quota_json(q: &QuotaObs) -> Value {
    let w = |pct: Option<f64>, reset: Option<i64>, mins: Option<i64>| {
        pct.map(|p| json!({"used_pct": p, "resets_at": reset, "window_minutes": mins}))
    };
    json!({
        "plan": q.plan,
        "primary": w(q.p_pct, q.p_reset, q.p_window_min),
        "secondary": w(q.s_pct, q.s_reset, q.s_window_min),
    })
}

/// Upstream error text: `detail` / `error.message` of a JSON body, else the start of the body.
pub(super) fn upstream_msg(body: &str) -> String {
    let v: Option<Value> = serde_json::from_str(body).ok();
    let m = v.as_ref().and_then(|v| {
        v.pointer("/error/message")
            .or_else(|| v.pointer("/detail/message"))
            .or_else(|| v.get("detail"))
            .and_then(Value::as_str)
            .map(str::to_owned)
    });
    short(&m.unwrap_or_else(|| body.to_string()))
        .chars()
        .take(200)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn wham_usage_to_snapshot() {
        let v = json!({"plan_type": "Plus", "rate_limit": {"allowed": true, "limit_reached": false,
            "primary_window": {"used_percent": 12, "limit_window_seconds": 18000, "reset_after_seconds": 600, "reset_at": 1700000600},
            "secondary_window": {"used_percent": 40.5, "limit_window_seconds": 604800, "reset_after_seconds": 3600, "reset_at": 0}}});
        let q = usage_to_quota(&v, 1_700_000_000).unwrap();
        assert_eq!(q.plan.as_deref(), Some("plus"));
        assert_eq!(
            (q.p_pct, q.p_reset, q.p_window_min),
            (Some(12.0), Some(1_700_000_600), Some(300))
        );
        assert_eq!(
            (q.s_pct, q.s_reset, q.s_window_min),
            (Some(40.5), Some(1_700_003_600), Some(10080))
        );
        assert!(usage_to_quota(&json!({"plan_type": "free", "rate_limit": null}), 0).is_none());
        assert_eq!(usage_extras(&v), (None, Some(true), Some(false)));
        let w = json!({"rate_limit": {"limit_reached": true}, "rate_limit_reset_credits": {"available_count": 2}});
        assert_eq!(usage_extras(&w), (Some(2), None, Some(true)));
        assert_eq!(
            usage_extras(&json!({"rate_limit_reset_credits": 3})),
            (Some(3), None, None)
        );
        assert_eq!(
            usage_extras(&json!({"rate_limit_reset_credits": {"available_count": -1}})),
            (None, None, None)
        );
        assert_eq!(
            usage_extras(&json!({"rate_limit": {"allowed": false, "limit_reached": false}})),
            (None, Some(false), Some(false))
        );
        assert_eq!(upstream_msg(r#"{"detail":"Unauthorized"}"#), "Unauthorized");
    }

    #[test]
    fn usage_to_quota_ignores_card_expires_at() {
        // openai/codex#60664: a reset-card expires_at must never be read as the
        // window resets_at. Decoys sit on the payload, the window object, and
        // the credits listing; only rate_limit.*.reset_at / reset_after_seconds
        // feed QuotaObs.
        let card_expiry = 1_699_000_000_i64;
        let window_reset = 1_700_000_600_i64;
        let v = json!({
            "plan_type": "Plus",
            "expires_at": card_expiry,
            "rate_limit": {
                "allowed": true,
                "limit_reached": false,
                "expires_at": card_expiry,
                "primary_window": {
                    "used_percent": 80.0,
                    "limit_window_seconds": 18000,
                    "reset_after_seconds": 600,
                    "reset_at": window_reset,
                    "expires_at": card_expiry,
                },
                "secondary_window": {
                    "used_percent": 40.5,
                    "limit_window_seconds": 604800,
                    "reset_after_seconds": 3600,
                    "reset_at": 0,
                    "expires_at": card_expiry,
                },
            },
            "rate_limit_reset_credits": {
                "available_count": 1,
                "credits": [{
                    "status": "available",
                    "expires_at": "2023-11-03T12:26:40Z",
                }],
            },
        });
        let q = usage_to_quota(&v, 1_700_000_000).unwrap();
        assert_eq!(q.p_reset, Some(window_reset));
        assert_ne!(q.p_reset, Some(card_expiry));
        // secondary reset_at is 0 (ignored) so we fall back to now + reset_after_seconds
        assert_eq!(q.s_reset, Some(1_700_003_600));
        assert_ne!(q.s_reset, Some(card_expiry));
        assert_eq!(q.cards, Some(1));

        // A window with only expires_at (no reset_at / reset_after_seconds) must
        // not invent a resets_at from the card date.
        let bare = json!({
            "rate_limit": {
                "primary_window": {
                    "used_percent": 80.0,
                    "limit_window_seconds": 18000,
                    "expires_at": card_expiry,
                }
            },
            "rate_limit_reset_credits": {"available_count": 1},
        });
        let q = usage_to_quota(&bare, 1_700_000_000).unwrap();
        assert_eq!(q.p_reset, None);
        assert_eq!(q.p_pct, Some(80.0));
        assert_eq!(q.cards, Some(1));
    }

    #[test]
    fn wham_usage_keeps_purchased_credits() {
        let v = json!({"plan_type": "pro", "rate_limit": {"allowed": true, "limit_reached": true,
            "primary_window": {"used_percent": 100, "limit_window_seconds": 604800, "reset_at": 1700300000}},
            "credits": {"has_credits": true, "unlimited": false, "balance": "1234.50",
                "overage_limit_reached": false},
            "spend_control": {"reached": false}});
        let q = usage_to_quota(&v, 1_700_000_000).unwrap();
        assert_eq!(
            (q.cr_flags, q.cr_balance),
            (Some(ciallopa_usage::CR_HAS), Some(1234.5))
        );
        let mut v = v;
        v["credits"]["overage_limit_reached"] = json!(true);
        v["spend_control"]["reached"] = json!(true);
        v["credits"]["balance"] = json!(-3.5);
        let q = usage_to_quota(&v, 1_700_000_000).unwrap();
        assert_eq!(
            q.cr_flags,
            Some(
                ciallopa_usage::CR_HAS
                    | ciallopa_usage::CR_OVERAGE_REACHED
                    | ciallopa_usage::CR_SPEND_CONTROL
            )
        );
        assert_eq!(
            q.cr_balance,
            Some(-3.5),
            "a negative balance is shown as is"
        );
        v.as_object_mut().unwrap().remove("credits");
        assert_eq!(usage_to_quota(&v, 1_700_000_000).unwrap().cr_flags, None);
    }
}
