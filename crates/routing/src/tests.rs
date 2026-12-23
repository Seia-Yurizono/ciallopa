//! Ports of CPA selector_test.go / selector_subagent_affinity_test.go /
//! session/info_test.go / codex_quota_test.go / codex_executor_retry_test.go /
//! conductor cooldown tests (table-driven where CPA is).
#![allow(clippy::unwrap_used, clippy::type_complexity)]
use super::*;
use ciallopa_core::SessionInfo;
use http::HeaderMap;
use serde_json::json;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};

fn t0() -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000)
}

struct Clk(Arc<AtomicU64>);
impl Clk {
    fn advance(&self, d: Duration) {
        self.0.fetch_add(d.as_millis() as u64, Ordering::SeqCst);
    }
}

fn router(cfg: RoutingConfig) -> (CpaRouter, Clk) {
    let ms = Arc::new(AtomicU64::new(0));
    let m2 = ms.clone();
    let clock: Clock = Arc::new(move || t0() + Duration::from_millis(m2.load(Ordering::SeqCst)));
    (CpaRouter::with_clock(cfg, clock), Clk(ms))
}

fn cfg(strategy: Strategy) -> RoutingConfig {
    RoutingConfig {
        strategy,
        session_affinity: false,
        ..RoutingConfig::default()
    }
}
fn aff(rebind: RebindOn, subagents: bool) -> RoutingConfig {
    RoutingConfig {
        session_affinity: true,
        session_affinity_rebind_on: rebind,
        session_affinity_subagents: subagents,
        ..RoutingConfig::default()
    }
}

fn acct(id: &str) -> Account {
    Account {
        id: id.into(),
        email: None,
        chatgpt_account_id: None,
        plan_type: None,
        priority: 0,
        weight: 1,
        disabled: false,
    }
}
fn acct_p(id: &str, p: i32) -> Account {
    Account {
        priority: p,
        ..acct(id)
    }
}
fn acct_w(id: &str, w: i64) -> Account {
    Account {
        weight: w,
        ..acct(id)
    }
}

fn rq(model: &str) -> RouteRequest {
    RouteRequest {
        model: model.into(),
        ..Default::default()
    }
}
fn rq_s(model: &str, key: &str) -> RouteRequest {
    RouteRequest {
        model: model.into(),
        session: SessionInfo {
            key: Some(key.into()),
            ..Default::default()
        },
        ..Default::default()
    }
}
fn pick(r: &CpaRouter, req: &RouteRequest, a: &[Account]) -> String {
    r.select(req, a).unwrap().account
}

#[test]
fn image_limit_blocks_only_images_and_preserves_support_evidence() {
    let (r, _) = router(aff(RebindOn::Any, true));
    let accounts = [acct("a"), acct("b")];
    let [a, b] = accounts.each_ref().map(|a| &a.id);
    let text = rq_s("m", "session");
    let mut images = RouteRequest {
        images: true,
        ..text.clone()
    };
    assert_eq!(pick(&r, &text, &accounts), "a");
    r.content_ok(a, "m");
    let before = r.affinity_generation();
    assert!(r.select(&images, &accounts).unwrap().from_binding);
    let limit = Outcome::ImageRateLimited {
        retry_after: Some(Duration::from_secs(90)),
    };
    r.report(&images, a, &limit);
    assert_eq!(
        r.image_cooling_until(a),
        Some(t0() + Duration::from_secs(90))
    );
    assert_eq!(r.image_cooling_until(b), None);
    assert_eq!(r.cooling_until(a), None);
    assert_eq!(r.model_cooling_until(a, "m"), None);
    assert!(r.model_cooldowns(a).is_empty());
    assert!(r.quota_snapshot(a).is_none());
    assert!(r.cycle_share_baselines().is_empty());
    assert!(!r.clear_quota_cooldown(a));
    assert_eq!(r.affinity_generation(), before);
    r.report(&text, a, &Outcome::Success { quota: None });
    assert!(r.usable_other(&text, b, &accounts));
    assert!(!r.usable_other(&images, b, &accounts));
    assert!(r.has_usable_supporter(&text, b, &accounts));
    assert!(!r.has_usable_supporter(&images, b, &accounts));
    let before = r.affinity_generation();
    assert_eq!(pick(&r, &images, &accounts), "b");
    r.report(&images, b, &Outcome::Success { quota: None });
    assert_eq!(r.affinity_generation(), before);
    assert_eq!(
        r.select(&text, &accounts).unwrap(),
        Selection {
            account: a.clone(),
            from_binding: true
        }
    );
    mark(&r, b, 100.);
    assert!(r.prefer_other(&text, b, &accounts));
    assert!(!r.prefer_other(&images, b, &accounts));
    images.exclude.push(a.clone());
    assert!(r.has_eligible_supporter(&images, b, &accounts));
    r.report(&images, b, &limit);
    assert_eq!(
        r.select(
            &RouteRequest {
                images: true,
                ..rq("other")
            },
            &accounts
        ),
        Err(RouteError::AllCoolingDown {
            retry_after: Duration::from_secs(90),
            quota: true,
            reason: ErrKind::UsageLimit,
        })
    );
    assert!(r.clear_cooldown(a));
    assert_eq!(r.image_cooling_until(a), None);
    assert!(r.image_cooling_until(b).is_some());
    images.exclude.clear();
    assert_eq!(pick(&r, &images, &accounts), "a");
}

#[test]
fn image_failover_keeps_text_and_ws_affinity_read_only() {
    for rebind in [RebindOn::Any, RebindOn::Quota] {
        let (r, _) = router(aff(rebind, true));
        let accounts = [acct("a"), acct("b")];
        let request = |model| RouteRequest {
            client_key_label: Some("key".into()),
            ..rq_s(model, "session")
        };
        let handshake = request("");
        let text = request("gpt-6.1-sol");
        let images = RouteRequest {
            images: true,
            ..request("gpt-image-2")
        };
        assert_eq!(pick(&r, &handshake, &accounts), "a");
        assert_eq!(pick(&r, &text, &accounts), "a");
        let before = r.affinity_generation();
        let first = pick(&r, &images, &accounts);
        assert_eq!(first, "a");
        r.report(
            &images,
            &first,
            &Outcome::ImageRateLimited {
                retry_after: Some(Duration::from_secs(90)),
            },
        );
        let second = pick(&r, &images, &accounts);
        assert_eq!(second, "b");
        r.report(&images, &second, &Outcome::Success { quota: None });
        assert_eq!(r.affinity_generation(), before, "{rebind:?}");
        assert_eq!(pick(&r, &handshake, &accounts), "a", "{rebind:?}");
        assert_eq!(pick(&r, &text, &accounts), "a", "{rebind:?}");
    }
}

#[test]
fn image_attempts_leave_the_unbound_ws_model_hint_alone() {
    let (r, _) = router(cfg(Strategy::FillFirst));
    let accounts = [acct("a"), acct_p("b", 5)];
    let text = RouteRequest {
        client_key_label: Some("key".into()),
        ..rq("gpt-6.1-sol")
    };
    let images = RouteRequest {
        images: true,
        model: "gpt-image-2".into(),
        ..text.clone()
    };
    let handshake = RouteRequest {
        model: String::new(),
        ..text.clone()
    };
    let unsupported = Outcome::ModelUnsupported { retry_after: None };
    r.report(&text, &accounts[1].id, &unsupported);
    assert_eq!(pick(&r, &images, &accounts), "b");
    assert_eq!(pick(&r, &handshake, &accounts), "a");
    r.report(&images, &accounts[1].id, &Outcome::Success { quota: None });
    assert_eq!(pick(&r, &handshake, &accounts), "a");
    r.report(&images, &accounts[0].id, &unsupported);
    assert_eq!(pick(&r, &handshake, &accounts), "a");
}

#[test]
fn only_newer_image_success_resets_image_backoff() {
    let (r, clk) = router(RoutingConfig::default());
    let accounts = [acct("a")];
    let a = &accounts[0].id;
    let images = RouteRequest {
        images: true,
        ..rq("m")
    };
    let limit = Outcome::ImageRateLimited { retry_after: None };
    let success = Outcome::Success { quota: None };
    for (secs, successful) in [(1, &rq("m")), (2, &images), (1, &images)] {
        r.report(&images, a, &limit);
        let stale = RouteRequest {
            attempt_at: Some(t0()),
            ..images.clone()
        };
        r.report(&stale, a, &success);
        assert_eq!(
            r.select(&images, &accounts),
            Err(RouteError::AllCoolingDown {
                retry_after: Duration::from_secs(secs),
                quota: true,
                reason: ErrKind::UsageLimit,
            })
        );
        clk.advance(Duration::from_secs(secs));
        assert_eq!(pick(&r, &images, &accounts), "a");
        r.report(successful, a, &success);
    }
}

#[test]
fn repeated_image_limit_supersedes_in_flight_success_without_shortening_the_deadline() {
    let (r, clk) = router(RoutingConfig::default());
    let accounts = [acct("a")];
    let a = &accounts[0].id;
    let mut images = RouteRequest {
        images: true,
        ..rq("m")
    };
    let limit = |secs| Outcome::ImageRateLimited {
        retry_after: Some(Duration::from_secs(secs)),
    };
    r.report(&images, a, &limit(90));
    clk.advance(Duration::from_secs(2));
    r.report(&images, a, &limit(20));
    images.attempt_at = Some(t0() + Duration::from_secs(1));
    r.report(&images, a, &Outcome::Success { quota: None });
    assert_eq!(
        r.select(&images, &accounts),
        Err(RouteError::AllCoolingDown {
            retry_after: Duration::from_secs(88),
            quota: true,
            reason: ErrKind::UsageLimit,
        })
    );
    clk.advance(Duration::from_secs(1));
    images.attempt_at = Some(t0() + Duration::from_secs(3));
    r.report(&images, a, &Outcome::Success { quota: None });
    assert_eq!(pick(&r, &images, &accounts), "a");
}

#[test]
fn clear_cooldown_and_reason() {
    let (r, _) = router(RoutingConfig::default());
    let a: AccountId = "a".into();
    for _ in 0..3 {
        r.report(
            &rq("m"),
            &a,
            &Outcome::ServerError {
                status: 502,
                cooldown: Some(Duration::from_secs(15)),
            },
        );
    }
    assert!(r.clear_cooldown(&a));
    assert_eq!(r.cooling_reason(&a), None);
    assert!(!r.clear_cooldown(&a));
}

#[test]
fn clear_quota_keeps_other_cooldowns() {
    let (r, _) = router(RoutingConfig::default());
    let (a, b): (AccountId, AccountId) = ("a".into(), "b".into());
    let ul = Outcome::RateLimited {
        retry_after: Some(Duration::from_secs(3600)),
        usage_limit: true,
        quota: None,
    };
    r.report(&rq("m"), &a, &ul);
    r.report(
        &rq("n"),
        &a,
        &Outcome::RateLimited {
            retry_after: Some(Duration::from_secs(300)),
            usage_limit: false,
            quota: None,
        },
    );
    assert_eq!(r.cooling_reason(&a), Some("usage_limit"));
    assert!(r.clear_quota_cooldown(&a));
    assert_eq!(r.cooling_reason(&a), None);
    assert_eq!(r.model_cooldowns(&a)[0].reason, ErrKind::RateLimited);
    assert_eq!(r.select(&rq("m"), &[acct("a")]).unwrap().account, "a");
    assert!(r.select(&rq("n"), &[acct("a")]).is_err());
    assert!(!r.clear_quota_cooldown(&a), "no usage limit left to clear");
    // Non-quota cooldowns survive a reset.
    r.report(
        &rq("m"),
        &b,
        &Outcome::PaymentRequired {
            deactivated: true,
            cooldown: Duration::from_secs(86_400),
        },
    );
    r.report(
        &rq("x"),
        &b,
        &Outcome::ModelUnsupported { retry_after: None },
    );
    r.report(&rq("m"), &b, &ul);
    assert!(r.clear_quota_cooldown(&b));
    assert_eq!(r.cooling_reason(&b), Some("workspace_deactivated"));
    assert!(r.select(&rq("m"), &[acct("b")]).is_err());
}

#[test]
fn shorter_rate_limit_keeps_usage_limit_clearable() {
    let (r, _) = router(RoutingConfig::default());
    let a = "a".to_string();
    let req = rq("m");
    for (usage_limit, seconds) in [(true, 3600), (false, 457)] {
        r.report(
            &req,
            &a,
            &Outcome::RateLimited {
                retry_after: Some(Duration::from_secs(seconds)),
                usage_limit,
                quota: None,
            },
        );
    }
    assert_eq!(r.cooling_reason(&a), Some("usage_limit"));
    assert!(r.clear_quota_cooldown(&a));
    assert_eq!(pick(&r, &req, &[acct("a")]), "a");
}

#[test]
fn shorter_usage_limit_keeps_rate_limit_after_clear() {
    let (r, _) = router(RoutingConfig::default());
    let a = "a".to_string();
    let req = rq("m");
    for (usage_limit, seconds) in [(false, 457), (true, 60)] {
        r.report(
            &req,
            &a,
            &Outcome::RateLimited {
                retry_after: Some(Duration::from_secs(seconds)),
                usage_limit,
                quota: None,
            },
        );
    }
    assert!(r.clear_quota_cooldown(&a)); // Clears the account-level usage limit.
    assert_eq!(r.cooling_reason(&a), None);
    assert_eq!(r.model_cooldowns(&a)[0].reason, ErrKind::RateLimited);
    assert_eq!(
        r.model_cooling_until(&a, "m"),
        Some(t0() + Duration::from_secs(457))
    );
    assert!(r.select(&req, &[acct("a")]).is_err());
}

// ---------------- strategies ----------------

#[test]
fn fill_first_deterministic() {
    let (r, _) = router(cfg(Strategy::FillFirst));
    let a = [acct("b"), acct("a"), acct("c")];
    for _ in 0..5 {
        assert_eq!(pick(&r, &rq("m"), &a), "a");
    }
}

#[test]
fn round_robin_cursor_per_model_and_thinking_suffix_shares_cursor() {
    let (r, _) = router(cfg(Strategy::RoundRobin));
    let a = [acct("a"), acct("b")];
    assert_eq!(pick(&r, &rq("gpt-5"), &a), "a");
    assert_eq!(pick(&r, &rq("gpt-5(high)"), &a), "b");
    assert_eq!(pick(&r, &rq("other"), &a), "a");
}

#[test]
fn round_robin_priority_buckets() {
    let (r, _) = router(cfg(Strategy::RoundRobin));
    let a = [acct_p("c", 0), acct_p("a", 10), acct_p("b", 10)];
    let got: Vec<String> = (0..4).map(|_| pick(&r, &rq("m"), &a)).collect();
    assert_eq!(got, ["a", "b", "a", "b"]);
}

#[test]
fn fill_first_priority_fallback_cooldown() {
    let (r, _) = router(cfg(Strategy::FillFirst));
    let a = [acct_p("high", 10), acct_p("low", 0)];
    assert_eq!(pick(&r, &rq("m"), &a), "high");
    r.report(
        &rq("m"),
        &"high".into(),
        &Outcome::RateLimited {
            retry_after: None,
            usage_limit: false,
            quota: None,
        },
    );
    assert_eq!(pick(&r, &rq("m"), &a), "low");
}

#[test]
fn round_robin_resumes_rotation_across_retry_exclusions() {
    let (r, _) = router(cfg(Strategy::RoundRobin));
    let unordered = [acct("b"), acct("a"), acct("c")];
    let cycle: Vec<_> = (0..6).map(|_| pick(&r, &rq("order"), &unordered)).collect();
    assert_eq!(cycle, ["a", "b", "c", "a", "b", "c"]);
    let ids = ["aaa", "bbb", "ccc", "ddd", "eee"];
    let a: Vec<Account> = ids.iter().map(|i| acct(i)).collect();
    let (mut first, mut all) = (HashMap::<String, i32>::new(), HashMap::<String, i32>::new());
    for _ in 0..50 {
        let mut req = rq("m");
        for attempt in 0..3 {
            let got = pick(&r, &req, &a);
            if attempt == 0 {
                *first.entry(got.clone()).or_default() += 1;
            }
            *all.entry(got.clone()).or_default() += 1;
            req.exclude.push(got);
        }
    }
    for id in ids {
        assert_eq!(first[id], 10, "{first:?}");
        assert_eq!(all[id], 30, "{all:?}");
    }
}

#[test]
fn wrr_distributes_and_skips_non_positive_weights() {
    let (r, _) = router(cfg(Strategy::WeightedRoundRobin));
    let a = [
        acct_w("a", 5),
        acct_w("b", 3),
        acct_w("c", 2),
        acct_w("disabled-by-weight", 0),
        acct_w("neg", -1),
    ];
    let mut c = HashMap::<String, i32>::new();
    for _ in 0..100 {
        *c.entry(pick(&r, &rq("m"), &a)).or_default() += 1;
    }
    assert_eq!((c["a"], c["b"], c["c"]), (50, 30, 20));
    assert!(!c.contains_key("disabled-by-weight") && !c.contains_key("neg"));
}

#[test]
fn wrr_resets_credits_when_weights_change() {
    let (r, _) = router(cfg(Strategy::WeightedRoundRobin));
    for _ in 0..1000 {
        pick(&r, &rq("m"), &[acct_w("a", 1_000_000), acct_w("b", 1)]);
    }
    let a = [acct_w("a", 1), acct_w("b", 1)];
    let mut c = HashMap::<String, i32>::new();
    for _ in 0..20 {
        *c.entry(pick(&r, &rq("m"), &a)).or_default() += 1;
    }
    assert_eq!((c["a"], c["b"]), (10, 10));
}

#[test]
fn wrr_keeps_weight_ratios_when_candidates_excluded() {
    let (r, _) = router(cfg(Strategy::WeightedRoundRobin));
    let a = [
        acct_w("auth-a", 5),
        acct_w("auth-b", 3),
        acct_w("auth-c", 1),
    ];
    for _ in 0..9 {
        pick(&r, &rq("m"), &a);
    }
    let req = RouteRequest {
        exclude: vec!["auth-a".into()],
        ..rq("m")
    };
    let mut c = HashMap::<String, i32>::new();
    for _ in 0..400 {
        *c.entry(pick(&r, &req, &a)).or_default() += 1;
    }
    assert_eq!((c["auth-b"], c["auth-c"]), (300, 100));
}

#[test]
fn wrr_overflow_weight_excluded_and_default_weight_is_one() {
    let (r, _) = router(cfg(Strategy::WeightedRoundRobin));
    let a = [acct_w("big", 1_000_001), acct("x"), acct("y")];
    let mut c = HashMap::<String, i32>::new();
    for _ in 0..10 {
        *c.entry(pick(&r, &rq("m"), &a)).or_default() += 1;
    }
    assert_eq!((c.get("big"), c["x"], c["y"]), (None, 5, 5));
    // round-robin ignores weights entirely (CPA availability candidates = all auths)
    let (rr, _) = router(cfg(Strategy::RoundRobin));
    assert_eq!(pick(&rr, &rq("m"), &[acct_w("z", 0)]), "z");
}

#[test]
fn disabled_and_empty_errors() {
    let (r, _) = router(cfg(Strategy::RoundRobin));
    assert_eq!(r.select(&rq("m"), &[]), Err(RouteError::NoAccounts));
    let d = Account {
        disabled: true,
        ..acct("a")
    };
    assert_eq!(r.select(&rq("m"), &[d]), Err(RouteError::NoAccounts));
}

#[test]
fn all_cooling_flags() {
    let quota = |seconds, usage_limit| Outcome::RateLimited {
        retry_after: Some(Duration::from_secs(seconds)),
        usage_limit,
        quota: None,
    };
    let server = Outcome::ServerError {
        status: 502,
        cooldown: Some(TRANSIENT_COOLDOWN),
    };
    for (outcomes, seconds, all_quota, reason, other_usable) in [
        (
            [
                vec![quota(60, true)],
                vec![Outcome::PaymentRequired {
                    deactivated: false,
                    cooldown: Duration::from_secs(1800),
                }],
            ],
            60,
            false,
            ErrKind::UsageLimit,
            false,
        ),
        (
            [vec![quota(300, true)], vec![quota(300, true)]],
            300,
            true,
            ErrKind::UsageLimit,
            false,
        ),
        (
            [vec![quota(300, true)], vec![server; 3]],
            15,
            false,
            ErrKind::Transient,
            true,
        ),
        (
            [vec![quota(120, false)], vec![quota(30, false)]],
            30,
            false,
            ErrKind::RateLimited,
            true,
        ),
    ] {
        let (r, _) = router(cfg(Strategy::RoundRobin));
        let accounts = [acct("a"), acct("b")];
        for (account, outcomes) in accounts.iter().zip(outcomes) {
            for outcome in outcomes {
                r.report(&rq("m"), &account.id, &outcome);
            }
        }
        assert_eq!(
            r.select(&rq("m"), &accounts),
            Err(RouteError::AllCoolingDown {
                retry_after: Duration::from_secs(seconds),
                quota: all_quota,
                reason,
            })
        );
        assert_eq!(r.select(&rq("other"), &accounts).is_ok(), other_usable);
    }
}

// ---------------- cooldown rules ----------------

#[test]
fn cooldown_table() {
    let secs = Duration::from_secs;
    let rl = |hint: Option<u64>, usage_limit| Outcome::RateLimited {
        retry_after: hint.map(secs),
        usage_limit,
        quota: None,
    };
    let missing = |delay, hint: Option<u64>| Outcome::NotFound {
        cooldown: secs(delay),
        retry_after: hint.map(secs),
    };
    let payment = |deactivated, delay| Outcome::PaymentRequired {
        deactivated,
        cooldown: secs(delay),
    };
    let server = |status, cooldown| Outcome::ServerError { status, cooldown };
    let transient = server(502, Some(TRANSIENT_COOLDOWN));
    let success = Outcome::Success { quota: None };
    let (model, account) = (true, false);
    for (outcomes, scoped, delay, reason) in [
        (vec![rl(Some(300), false)], model, secs(300), "rate_limited"),
        (vec![rl(Some(2), false)], model, secs(10), "rate_limited"),
        (vec![rl(None, false); 3], model, secs(1), "rate_limited"),
        (
            vec![rl(Some(3600), true)],
            account,
            secs(3600),
            "usage_limit",
        ),
        (vec![Outcome::AuthFailed], account, AUTH_COOLDOWN, "auth"),
        (
            vec![Outcome::ModelUnsupported { retry_after: None }],
            model,
            NOT_FOUND_COOLDOWN,
            "model_unsupported",
        ),
        (
            vec![Outcome::ModelUnsupported {
                retry_after: Some(secs(90)),
            }],
            model,
            secs(90),
            "model_unsupported",
        ),
        (vec![missing(600, None)], model, secs(600), "not_found"),
        (vec![missing(600, Some(45))], model, secs(45), "not_found"),
        (
            vec![payment(true, 86400)],
            account,
            secs(86400),
            "workspace_deactivated",
        ),
        (
            vec![payment(false, 1800)],
            account,
            secs(1800),
            "payment_required",
        ),
        (
            vec![transient.clone(); 3],
            model,
            TRANSIENT_COOLDOWN,
            "transient",
        ),
        (
            vec![server(503, Some(secs(600))); 3],
            model,
            TRANSIENT_COOLDOWN_MAX,
            "transient",
        ),
    ] {
        let (r, _) = router(cfg(Strategy::RoundRobin));
        let id = acct("a").id;
        for o in &outcomes {
            r.report(&rq("m"), &id, o);
        }
        assert_eq!(
            r.cooling_reason(&id),
            (!scoped).then_some(reason),
            "{outcomes:?}"
        );
        if scoped {
            assert_eq!(
                r.model_cooldowns(&id)[0].reason.as_str(),
                reason,
                "{outcomes:?}"
            );
        }
        assert_eq!(
            r.model_cooling_until(&id, "m"),
            Some(t0() + delay),
            "{outcomes:?}"
        );
        assert_eq!(
            r.model_cooling_until(&id, "other"),
            (!scoped).then_some(t0() + delay),
            "{outcomes:?}"
        );
    }
    for outcomes in [
        vec![missing(0, None)],
        vec![payment(true, 0)],
        vec![Outcome::EgressBlocked; 3],
        vec![transient.clone()],
        vec![server(500, None); 5],
        vec![
            transient.clone(),
            transient.clone(),
            success.clone(),
            transient,
        ],
        vec![Outcome::Transport],
        vec![Outcome::ClientError { status: 400 }],
        vec![rl(Some(300), true), success],
    ] {
        let (r, _) = router(cfg(Strategy::RoundRobin));
        let id = acct("a").id;
        for o in &outcomes {
            r.report(&rq("m"), &id, o);
        }
        assert_eq!(r.cooling_reason(&id), None, "{outcomes:?}");
        assert_eq!(r.cooling_until(&id), None, "{outcomes:?}");
        assert!(r.model_cooldowns(&id).is_empty(), "{outcomes:?}");
    }
}

#[test]
fn quota_backoff_doubles_per_window_and_caps_at_30min() {
    let (r, clk) = router(cfg(Strategy::RoundRobin));
    let mut seen = vec![];
    for _ in 0..14 {
        r.report(
            &rq("m"),
            &"a".into(),
            &Outcome::RateLimited {
                retry_after: None,
                usage_limit: false,
                quota: None,
            },
        );
        let now = t0() + Duration::from_millis(clk.0.load(Ordering::SeqCst));
        let d = r
            .model_cooling_until(&"a".into(), "m")
            .unwrap()
            .duration_since(now)
            .unwrap();
        seen.push(d.as_secs());
        clk.advance(d); // let the window close
    }
    assert_eq!(&seen[..5], &[1, 2, 4, 8, 16]);
    assert_eq!(*seen.last().unwrap(), 1800);
}

#[test]
fn later_shorter_failure_does_not_shorten_cooldown() {
    let quota = |seconds, usage_limit| Outcome::RateLimited {
        retry_after: Some(Duration::from_secs(seconds)),
        usage_limit,
        quota: None,
    };
    let unsupported = |seconds| Outcome::ModelUnsupported {
        retry_after: Some(Duration::from_secs(seconds)),
    };
    let not_found = |seconds| Outcome::NotFound {
        retry_after: None,
        cooldown: Duration::from_secs(seconds),
    };
    for (first, later, deadline, reason) in [
        (
            Outcome::AuthFailed,
            vec![quota(20, true)],
            AUTH_COOLDOWN,
            "usage_limit",
        ),
        (
            quota(3600, true),
            vec![Outcome::AuthFailed],
            Duration::from_secs(3600),
            "usage_limit",
        ),
        (
            unsupported(600),
            vec![quota(20, false)],
            Duration::from_secs(600),
            "model_unsupported",
        ),
        (
            quota(600, false),
            vec![unsupported(20)],
            Duration::from_secs(600),
            "model_unsupported",
        ),
        (
            not_found(600),
            vec![unsupported(20)],
            Duration::from_secs(600),
            "model_unsupported",
        ),
        (
            unsupported(600),
            vec![not_found(20)],
            Duration::from_secs(600),
            "not_found",
        ),
        (
            not_found(600),
            vec![
                Outcome::ServerError {
                    status: 503,
                    cooldown: Some(TRANSIENT_COOLDOWN)
                };
                3
            ],
            Duration::from_secs(600),
            "transient",
        ),
    ] {
        let (r, clk) = router(cfg(Strategy::RoundRobin));
        r.report(&rq("m"), &"a".into(), &first);
        clk.advance(Duration::from_secs(1));
        for outcome in later {
            r.report(&rq("m"), &"a".into(), &outcome);
        }
        assert_eq!(
            r.model_cooling_until(&"a".into(), "m"),
            Some(t0() + deadline)
        );
        assert_eq!(r.model_cooldowns(&"a".into())[0].reason.as_str(), reason);
        if matches!(
            first,
            Outcome::AuthFailed
                | Outcome::RateLimited {
                    usage_limit: true,
                    ..
                }
        ) {
            r.clear_quota_cooldown(&"a".into());
            assert_eq!(r.cooling_reason(&"a".into()), Some("auth"));
        }
    }
}

#[test]
fn forget_account_resets_cooldowns_stats_quota_and_weighted_credits() {
    let (r, _) = router(cfg(Strategy::WeightedRoundRobin));
    let accounts = [acct_w("a", 2), acct_w("b", 1)];
    let id = "a".to_string();
    assert_eq!(pick(&r, &rq("m"), &accounts), "a");
    r.note_attempt(&id);
    r.report(
        &rq("m"),
        &id,
        &Outcome::RateLimited {
            retry_after: Some(Duration::from_secs(60)),
            usage_limit: true,
            quota: Some(QuotaSnapshot::default()),
        },
    );
    r.forget_account(&id);
    assert_eq!(r.quota_snapshot(&id), None);
    assert_eq!(r.overload_stats(&id), (0, 0));
    assert_eq!(r.cooling_until(&id), None);
    assert_eq!(
        pick(&r, &rq("m"), &accounts),
        "a",
        "removed WRR credits must not survive re-addition"
    );
    let failure = Outcome::ServerError {
        status: 503,
        cooldown: Some(TRANSIENT_COOLDOWN),
    };
    r.report(&rq("m"), &id, &failure);
    r.report(
        &RouteRequest {
            attempt_at: Some(t0()),
            ..rq("m")
        },
        &id,
        &Outcome::Success { quota: None },
    );
    for _ in 0..2 {
        r.report(&rq("m"), &id, &failure);
    }
    assert_eq!(
        r.model_cooling_until(&id, "m"),
        None,
        "a removed cooldown timestamp must not reject the new account's success"
    );
}

// ---------------- session affinity ----------------

#[test]
fn affinity_same_session_same_auth_and_sessions_distribute() {
    let (r, _) = router(aff(RebindOn::Any, true));
    let a = [acct("a"), acct("b"), acct("c")];
    let s1 = pick(&r, &rq_s("m", "codex:s1"), &a);
    for _ in 0..5 {
        let sel = r.select(&rq_s("m", "codex:s1"), &a).unwrap();
        assert_eq!(sel.account, s1);
        assert!(sel.from_binding);
    }
    let got: Vec<String> = ["codex:s2", "codex:s3"]
        .iter()
        .map(|k| pick(&r, &rq_s("m", k), &a))
        .collect();
    let mut all = vec![s1];
    all.extend(got);
    all.sort();
    assert_eq!(all, ["a", "b", "c"]);
}

#[test]
fn affinity_no_session_uses_fallback_rotation() {
    let (r, _) = router(aff(RebindOn::Any, true));
    let a = [acct("a"), acct("b")];
    assert_eq!(pick(&r, &rq("m"), &a), "a");
    assert_eq!(pick(&r, &rq("m"), &a), "b");
}

#[test]
fn affinity_binding_outranks_priority_but_cold_uses_priority() {
    let (r, _) = router(aff(RebindOn::Any, true));
    let low_only = [
        acct_p("low", 0),
        Account {
            disabled: true,
            ..acct_p("high", 10)
        },
    ];
    assert_eq!(pick(&r, &rq_s("m", "codex:s"), &low_only), "low");
    let both = [acct_p("low", 0), acct_p("high", 10)];
    assert_eq!(
        pick(&r, &rq_s("m", "codex:s"), &both),
        "low",
        "bound session stays"
    );
    assert_eq!(
        pick(&r, &rq_s("m", "codex:new"), &both),
        "high",
        "cold binding uses priority"
    );
}

#[test]
fn affinity_ttl_expires() {
    let (r, clk) = router(RoutingConfig {
        session_affinity_ttl: "10s".into(),
        ..aff(RebindOn::Any, true)
    });
    let a = [acct("a"), acct("b")];
    assert_eq!(pick(&r, &rq_s("m", "codex:s"), &a), "a");
    clk.advance(Duration::from_secs(8));
    assert_eq!(pick(&r, &rq_s("m", "codex:s"), &a), "a"); // sliding
    clk.advance(Duration::from_secs(9));
    assert_eq!(pick(&r, &rq_s("m", "codex:s"), &a), "a");
    clk.advance(Duration::from_secs(11));
    assert_eq!(
        pick(&r, &rq_s("m", "codex:s"), &a),
        "b",
        "expired → cold rotation continues"
    );
}

#[test]
fn affinity_multi_model_keys_are_independent() {
    let (r, _) = router(aff(RebindOn::Any, true));
    let a = [acct("a"), acct("b")];
    assert_eq!(pick(&r, &rq_s("m1", "codex:s"), &a), "a");
    assert_eq!(pick(&r, &rq_s("m2", "codex:s"), &a), "a"); // separate cursor per model
    assert_eq!(
        pick(&r, &rq_s("m1(high)", "codex:s"), &a),
        "a",
        "thinking suffix shares binding"
    );
}

struct RebindCase {
    name: &'static str,
    rebind: RebindOn,
    outcome: Outcome,
    want_bound_after: &'static str,
}

#[test]
fn rebind_on_table() {
    let cases = [
        RebindCase {
            name: "any: 5xx failover rebinds",
            rebind: RebindOn::Any,
            outcome: Outcome::ServerError {
                status: 503,
                cooldown: Some(TRANSIENT_COOLDOWN),
            },
            want_bound_after: "b",
        },
        RebindCase {
            name: "quota: 5xx keeps binding",
            rebind: RebindOn::Quota,
            outcome: Outcome::ServerError {
                status: 503,
                cooldown: Some(TRANSIENT_COOLDOWN),
            },
            want_bound_after: "a",
        },
        RebindCase {
            name: "quota: 429 rebinds",
            rebind: RebindOn::Quota,
            outcome: Outcome::RateLimited {
                retry_after: Some(Duration::from_secs(60)),
                usage_limit: false,
                quota: None,
            },
            want_bound_after: "b",
        },
        RebindCase {
            name: "quota: usage_limit rebinds",
            rebind: RebindOn::Quota,
            outcome: Outcome::RateLimited {
                retry_after: None,
                usage_limit: true,
                quota: None,
            },
            want_bound_after: "b",
        },
        RebindCase {
            name: "quota: auth rebinds",
            rebind: RebindOn::Quota,
            outcome: Outcome::AuthFailed,
            want_bound_after: "b",
        },
        RebindCase {
            name: "quota: 404 rebinds",
            rebind: RebindOn::Quota,
            outcome: Outcome::ModelUnsupported { retry_after: None },
            want_bound_after: "b",
        },
        RebindCase {
            name: "quota: cloudflare egress block keeps binding",
            rebind: RebindOn::Quota,
            outcome: Outcome::EgressBlocked,
            want_bound_after: "a",
        },
        // CPA: under `any` the failover pick always rebinds, even for transport errors.
        RebindCase {
            name: "any: transport error failover rebinds",
            rebind: RebindOn::Any,
            outcome: Outcome::Transport,
            want_bound_after: "b",
        },
        RebindCase {
            name: "quota: transport error keeps binding",
            rebind: RebindOn::Quota,
            outcome: Outcome::Transport,
            want_bound_after: "a",
        },
        RebindCase {
            name: "quota: client error keeps binding",
            rebind: RebindOn::Quota,
            outcome: Outcome::ClientError { status: 400 },
            want_bound_after: "a",
        },
    ];
    for c in cases {
        let (r, clk) = router(RoutingConfig {
            session_affinity_ttl: "24h".into(),
            ..aff(c.rebind, true)
        });
        let a = [acct("a"), acct("b")];
        let req = rq_s("m", "codex:s");
        assert_eq!(pick(&r, &req, &a), "a");
        r.report(&req, &"a".into(), &c.outcome);
        // failover attempt for this request
        let retry = RouteRequest {
            exclude: vec!["a".into()],
            ..req.clone()
        };
        let sel = r.select(&retry, &a).unwrap();
        assert_eq!(sel.account, "b", "{}", c.name);
        r.report(&retry, &"b".into(), &Outcome::Success { quota: None });
        // after every cooldown expired, which account is the session bound to?
        clk.advance(Duration::from_secs(13 * 3600));
        assert_eq!(pick(&r, &req, &a), c.want_bound_after, "{}", c.name);
    }
}

#[test]
fn rebind_quota_preserves_binding_while_bound_account_cools_transiently() {
    let (r, _) = router(aff(RebindOn::Quota, true));
    let a = [acct("a"), acct("b")];
    let req = rq_s("m", "codex:s");
    assert_eq!(pick(&r, &req, &a), "a");
    for _ in 0..3 {
        r.report(
            &req,
            &"a".into(),
            &Outcome::ServerError {
                status: 500,
                cooldown: Some(TRANSIENT_COOLDOWN),
            },
        );
    }
    // a is cooling: requests fail over to b but binding stays a
    assert_eq!(pick(&r, &req, &a), "b");
    assert_eq!(pick(&r, &req, &a), "b");
    assert!(r.model_cooling_until(&"a".into(), "m").is_some());
}

#[test]
fn subagent_inherits_parent_binding_by_default_and_isolates_when_disabled() {
    for (subagents, want_same) in [(true, true), (false, false)] {
        let (r, _) = router(aff(RebindOn::Any, subagents));
        let a = [acct("a"), acct("b")];
        let parent = rq_s("m", "codex:root");
        assert_eq!(pick(&r, &parent, &a), "a");
        let mut h = HeaderMap::new();
        h.insert("session-id", "root".parse().unwrap());
        h.insert("thread-id", "child".parse().unwrap());
        h.insert("x-openai-subagent", "collab_spawn".parse().unwrap());
        let child = RouteRequest {
            model: "m".into(),
            session: extract_session(&h, None),
            ..Default::default()
        };
        assert!(child.session.is_subagent);
        assert_eq!(child.session.parent_key.as_deref(), Some("codex:root"));
        let got = pick(&r, &child, &a);
        assert_eq!(got == "a", want_same, "subagents={subagents}");
        // child failure must not unbind the parent
        r.report(
            &child,
            &got.clone(),
            &Outcome::RateLimited {
                retry_after: Some(Duration::from_secs(60)),
                usage_limit: false,
                quota: None,
            },
        );
        if got == "b" {
            assert_eq!(pick(&r, &parent, &a), "a");
        }
    }
}

#[test]
fn fork_inherits_parent_even_when_subagent_affinity_disabled() {
    let (r, _) = router(aff(RebindOn::Any, false));
    let a = [acct("a"), acct("b")];
    assert_eq!(pick(&r, &rq_s("m", "codex:parent-111"), &a), "a");
    let mut h = HeaderMap::new();
    h.insert("session-id", "codex-fork-666".parse().unwrap());
    h.insert(
        "x-codex-turn-metadata",
        r#"{"session_id":"codex-fork-666","forked_from_thread_id":"parent-111"}"#
            .parse()
            .unwrap(),
    );
    let s = extract_session(&h, None);
    assert!(s.is_fork && !s.is_subagent);
    let fork = RouteRequest {
        model: "m".into(),
        session: s,
        ..Default::default()
    };
    assert_eq!(pick(&r, &fork, &a), "a");
    r.report(&fork, &"a".into(), &Outcome::AuthFailed);
    assert_eq!(
        r.affinity_export()
            .iter()
            .flat_map(|b| &b.aliases)
            .collect::<Vec<_>>(),
        vec!["codex::codex:parent-111::m"]
    );
}

#[test]
fn prompt_cache_key_binds_conversation_alias() {
    // CPA: pck primary + conv fallback are bound as aliases, so a later request carrying
    // only the conversation id stays on the same account.
    let (r, _) = router(aff(RebindOn::Any, true));
    let a = [acct("a"), acct("b")];
    let b1 = json!({"prompt_cache_key":"k1","conversation":{"id":"c1"}});
    let s1 = extract_session(&HeaderMap::new(), Some(&b1));
    assert_eq!(s1.parent_key.as_deref(), Some("conv:c1"));
    assert!(!s1.is_subagent);
    assert_eq!(
        pick(
            &r,
            &RouteRequest {
                model: "m".into(),
                session: s1,
                ..Default::default()
            },
            &a
        ),
        "a"
    );
    pick(&r, &rq("m"), &a); // advance rotation
    let s2 = extract_session(&HeaderMap::new(), Some(&json!({"conversation":"c1"})));
    assert_eq!(
        pick(
            &r,
            &RouteRequest {
                model: "m".into(),
                session: s2,
                ..Default::default()
            },
            &a
        ),
        "a"
    );
}

#[test]
fn quota_threshold_for_new_sessions() {
    assert_eq!(RoutingConfig::default().quota_avoid_threshold, 0.0);
    for (threshold, reset, advance, only_hot_account, expected) in [
        // Threshold off still skips a full (100%) account while another has quota.
        (0.0, None, 0, false, "b"),
        (0.99, None, 0, false, "b"),
        (0.99, Some(5), 0, false, "b"),
        (0.99, Some(5), 6, false, "a"),
        (0.99, None, 0, true, "a"),
    ] {
        let (r, clk) = router(RoutingConfig {
            quota_avoid_threshold: threshold,
            session_affinity: true,
            ..cfg(Strategy::FillFirst)
        });
        let hot = QuotaSnapshot {
            primary: Some(ciallopa_core::QuotaWindow {
                used_percent: 100.0,
                window_minutes: None,
                resets_at: reset.map(|s| t0() + Duration::from_secs(s)),
            }),
            secondary: None,
            plan: None,
        };
        r.report(
            &rq("m"),
            &"a".into(),
            &Outcome::Success { quota: Some(hot) },
        );
        clk.advance(Duration::from_secs(advance));
        let accounts = if only_hot_account {
            vec![acct("a")]
        } else {
            vec![acct("a"), acct("b")]
        };
        for req in [rq("m"), rq_s("m", "codex:new")] {
            assert_eq!(
                pick(&r, &req, &accounts),
                expected,
                "threshold={threshold} reset={reset:?} advance={advance}"
            );
        }
    }
}

#[test]
fn quota_threshold_keeps_bound_session() {
    let (r, _) = router(RoutingConfig {
        quota_avoid_threshold: 0.99,
        ..aff(RebindOn::Quota, true)
    });
    let a = [acct("a"), acct("b")];
    let bound = rq_s("m", "codex:bound");
    assert_eq!(pick(&r, &bound, &a), "a");
    let hot = QuotaSnapshot {
        primary: Some(ciallopa_core::QuotaWindow {
            used_percent: 99.5,
            window_minutes: Some(300),
            resets_at: Some(t0() + Duration::from_secs(600)),
        }),
        secondary: None,
        plan: None,
    };
    r.report(
        &bound,
        &"a".into(),
        &Outcome::Success {
            quota: Some(hot.clone()),
        },
    );
    assert_eq!(r.quota_snapshot(&"a".into()), Some(hot));
    assert_eq!(pick(&r, &bound, &a), "a", "bound session not moved");
}

#[test]
fn concurrent_select_is_safe() {
    let (r, _) = router(aff(RebindOn::Quota, true));
    let r = Arc::new(r);
    let a: Arc<Vec<Account>> = Arc::new((0..5).map(|i| acct(&format!("a{i}"))).collect());
    let hs: Vec<_> = (0..8)
        .map(|t| {
            let (r, a) = (r.clone(), a.clone());
            std::thread::spawn(move || {
                for i in 0..200 {
                    let req = rq_s("m", &format!("codex:{}", (t * 7 + i) % 13));
                    let s = r.select(&req, &a).unwrap();
                    r.report(&req, &s.account, &Outcome::Success { quota: None });
                }
            })
        })
        .collect();
    for h in hs {
        h.join().unwrap();
    }
}

// ---------------- session extraction ----------------

fn hm(pairs: &[(&str, &str)]) -> HeaderMap {
    let mut h = HeaderMap::new();
    for (k, v) in pairs {
        h.append(
            http::HeaderName::from_bytes(k.as_bytes()).unwrap(),
            http::HeaderValue::from_bytes(v.as_bytes()).unwrap(),
        );
    }
    h
}

#[test]
fn extract_session_table() {
    let long = "a".repeat(257);
    let cases: Vec<(
        &str,
        HeaderMap,
        Option<serde_json::Value>,
        Option<&str>,
        Option<&str>,
    )> = vec![
        // name, headers, body, want key, want parent/fallback
        (
            "codex hyphen header",
            hm(&[("Session-Id", "codex-session")]),
            None,
            Some("codex:codex-session"),
            None,
        ),
        (
            "codex underscore header",
            hm(&[("Session_id", "legacy-codex-session")]),
            None,
            Some("codex:legacy-codex-session"),
            None,
        ),
        (
            "codex thread only",
            hm(&[("Thread-Id", "t1")]),
            None,
            Some("codex:t1"),
            None,
        ),
        (
            "codex turn metadata session",
            hm(&[("X-Codex-Turn-Metadata", r#"{"session_id":"m1"}"#)]),
            None,
            Some("codex:m1"),
            None,
        ),
        (
            "codex parent thread",
            hm(&[
                ("Session-Id", "codex-child-555"),
                ("x-codex-parent-thread-id", "codex-parent-111"),
            ]),
            None,
            Some("codex:codex-child-555"),
            Some("codex:codex-parent-111"),
        ),
        (
            "codex fork",
            hm(&[
                ("Session-Id", "codex-fork-666"),
                (
                    "X-Codex-Turn-Metadata",
                    r#"{"session_id":"codex-fork-666","forked_from_thread_id":"codex-parent-111","request_kind":"turn"}"#,
                ),
            ]),
            None,
            Some("codex:codex-fork-666"),
            Some("codex:codex-parent-111"),
        ),
        (
            "codex multi-agent v2",
            hm(&[
                ("Session-Id", "codex-root-001"),
                ("Thread-Id", "codex-sub-thread-002"),
                (
                    "X-Codex-Turn-Metadata",
                    r#"{"session_id":"codex-root-001","thread_id":"codex-sub-thread-002","agent_name":"/root/check_readme","parent_thread_id":"codex-root-001","subagent_kind":"thread_spawn"}"#,
                ),
            ]),
            None,
            Some("codex:codex-root-001:agent:check_readme"),
            Some("codex:codex-root-001"),
        ),
        (
            "codex fork sid+tid",
            hm(&[
                ("Session-Id", "parent-thread-00"),
                ("Thread-Id", "child-thread-01"),
                (
                    "X-Codex-Turn-Metadata",
                    r#"{"session_id":"parent-thread-00","thread_id":"child-thread-01","forked_from_thread_id":"parent-thread-00"}"#,
                ),
            ]),
            None,
            Some("codex:child-thread-01"),
            Some("codex:parent-thread-00"),
        ),
        (
            "codex header + body fork",
            hm(&[("Session-Id", "parent-sess-uuid")]),
            Some(
                json!({"thread_id":"child-thread-uuid","metadata":{"forked_from_thread_id":"parent-sess-uuid"}}),
            ),
            Some("codex:child-thread-uuid"),
            Some("codex:parent-sess-uuid"),
        ),
        (
            "codex beats x-session-id and pck",
            hm(&[("Session-Id", "codex-session"), ("X-Session-Id", "generic")]),
            Some(json!({"prompt_cache_key":"p"})),
            Some("codex:codex-session"),
            None,
        ),
        (
            "x-session-id beats affinity",
            hm(&[
                ("X-Session-Id", "generic-session"),
                ("X-Session-Affinity", "aff"),
            ]),
            None,
            Some("header:generic-session"),
            None,
        ),
        (
            "opencode affinity",
            hm(&[("X-Session-Affinity", "ses_opencode")]),
            None,
            Some("affinity:ses_opencode"),
            None,
        ),
        (
            "pi slot",
            hm(&[("X-Slot-Session-Id", "s1")]),
            None,
            Some("slot:s1"),
            None,
        ),
        (
            "client request id beats body",
            hm(&[("X-Client-Request-Id", "client-session")]),
            Some(json!({"prompt_cache_key":"p","conversation":{"id":"c"}})),
            Some("clientreq:client-session"),
            None,
        ),
        (
            "prompt cache key",
            HeaderMap::new(),
            Some(json!({"prompt_cache_key":"prompt-session"})),
            Some("pck:prompt-session"),
            None,
        ),
        (
            "pck beats conversation, conv becomes fallback",
            HeaderMap::new(),
            Some(
                json!({"conversation":{"id":"conversation-session"},"prompt_cache_key":"shared-cache-bucket"}),
            ),
            Some("pck:shared-cache-bucket"),
            Some("conv:conversation-session"),
        ),
        (
            "conversation object",
            HeaderMap::new(),
            Some(json!({"conversation":{"id":"conv-object"}})),
            Some("conv:conv-object"),
            None,
        ),
        (
            "conversation string",
            HeaderMap::new(),
            Some(json!({"conversation":"conv-string"})),
            Some("conv:conv-string"),
            None,
        ),
        (
            "legacy conversation_id",
            HeaderMap::new(),
            Some(json!({"conversation_id":"conv-12345"})),
            Some("conv:conv-12345"),
            None,
        ),
        (
            "metadata.user_id",
            HeaderMap::new(),
            Some(json!({"metadata":{"user_id":"user_abc123"}})),
            Some("user:user_abc123"),
            None,
        ),
        (
            "body thread fork",
            HeaderMap::new(),
            Some(json!({"thread_id":"child-thread-01","forked_from_thread_id":"parent-thread-00"})),
            Some("thread:child-thread-01"),
            Some("thread:parent-thread-00"),
        ),
        (
            "nested request session",
            HeaderMap::new(),
            Some(json!({"request":{"session_id":"nested"}})),
            Some("session:nested"),
            None,
        ),
        (
            "no metadata",
            HeaderMap::new(),
            Some(json!({"model":"x"})),
            None,
            None,
        ),
        ("empty", HeaderMap::new(), None, None, None),
        (
            "whitespace rejected",
            hm(&[("X-Session-Id", "   ")]),
            None,
            None,
            None,
        ),
        (
            "control char rejected",
            hm(&[("Session-Id", "bad\tsession")]),
            None,
            None,
            None,
        ),
        (
            "too long rejected",
            hm(&[("X-Client-Request-Id", &long)]),
            None,
            None,
            None,
        ),
        (
            "invalid stronger falls through",
            hm(&[("X-Session-Id", "bad\tx"), ("X-Session-Affinity", "ok")]),
            None,
            Some("affinity:ok"),
            None,
        ),
        (
            "invalid pck falls to conversation",
            HeaderMap::new(),
            Some(json!({"prompt_cache_key":"   ","conversation":{"id":"valid-conversation"}})),
            Some("conv:valid-conversation"),
            None,
        ),
        (
            "message hash short",
            HeaderMap::new(),
            Some(
                json!({"messages":[{"role":"system","content":"You are helpful"},{"role":"user","content":"Hello"}]}),
            ),
            Some("msg:db09d768eef0153d"),
            None,
        ),
        (
            "message hash full + short fallback",
            HeaderMap::new(),
            Some(
                json!({"messages":[{"role":"system","content":"You are helpful"},{"role":"user","content":[{"type":"text","text":"Hello"}]},{"role":"assistant","content":"Hi there"}]}),
            ),
            Some("msg:a57ba910c8152040"),
            Some("msg:db09d768eef0153d"),
        ),
        (
            "responses api hash",
            HeaderMap::new(),
            Some(
                json!({"instructions":"You are helpful","input":[{"type":"reasoning"},{"role":"user","content":[{"type":"input_text","text":"Hello"}]}]}),
            ),
            Some("msg:db09d768eef0153d"),
            None,
        ),
        (
            "gemini hash",
            HeaderMap::new(),
            Some(json!({"contents":[{"role":"user","parts":[{"text":"Hello"}]}]})),
            Some("msg:8d89bea5dd55f36f"),
            None,
        ),
    ];
    for (name, h, b, key, parent) in cases {
        let s = extract_session(&h, b.as_ref());
        assert_eq!(s.key.as_deref(), key, "{name}");
        assert_eq!(s.parent_key.as_deref(), parent, "{name}");
    }
}

#[test]
fn extract_session_flags() {
    let fork = extract_session(
        &hm(&[
            ("Session-Id", "f"),
            ("X-Codex-Turn-Metadata", r#"{"forked_from_thread_id":"p"}"#),
        ]),
        None,
    );
    assert!(fork.is_fork && !fork.is_subagent);
    let sub = extract_session(
        &hm(&[("Session-Id", "c"), ("x-codex-parent-thread-id", "p")]),
        None,
    );
    assert!(sub.is_subagent && !sub.is_fork);
    let sub0 = extract_session(
        &hm(&[("Session-Id", "c"), ("X-Openai-Subagent", "false")]),
        None,
    );
    assert!(!sub0.is_subagent);
    let pck = extract_session(
        &HeaderMap::new(),
        Some(&json!({"prompt_cache_key":"k","conversation":"c"})),
    );
    assert!(
        !pck.is_subagent,
        "pck/conv fallback is an alias, not a parent"
    );
}

#[test]
fn bound_session_identity_safety() {
    assert_eq!(bound_session_identity("short"), "short");
    let long = format!("codex:{}", "é".repeat(200));
    let b = bound_session_identity(&long);
    assert!(b.len() <= 255, "{}", b.len());
    assert!(b.contains('#'));
    assert_eq!(b, bound_session_identity(&long));
    assert_ne!(b, bound_session_identity(&format!("{long}x")));
    let mut h = HeaderMap::new();
    h.insert("session-id", "x".repeat(250).parse().unwrap());
    let k = extract_session(&h, None).key.unwrap();
    assert!(k.len() <= 256 && k.starts_with("codex:x"));
}

#[test]
fn hierarchy_helpers() {
    use session::{is_hierarchy_parent, is_subagent_session};
    assert!(is_subagent_session("codex:s:agent:x", ""));
    assert!(is_subagent_session("codex:c", "codex:p"));
    assert!(!is_subagent_session("pck:k", "conv:c"));
    assert!(is_hierarchy_parent("a", "b"));
    assert!(!is_hierarchy_parent("a:1", "b"));
}

// ---------------- quota parsing ----------------

fn hg<'a>(h: &'a HeaderMap, k: &str) -> &'a str {
    h.get(k).map(|v| v.to_str().unwrap()).unwrap_or("")
}

#[test]
fn quota_event_headers_table() {
    let cases: Vec<(&str, &str, Vec<(&str, &str)>, Vec<&str>)> = vec![
        (
            "active limit",
            r#"{"type":"codex.rate_limits","plan_type":"pro","metered_limit_name":"codex_bengalfox","rate_limits":{"primary":{"used_percent":2,"window_minutes":10080,"reset_at":1782951970},"secondary":null}}"#,
            vec![
                ("X-Codex-Active-Limit", "codex_bengalfox"),
                ("X-Codex-Primary-Used-Percent", "2"),
                ("X-Codex-Primary-Window-Minutes", "10080"),
                ("X-Codex-Primary-Reset-At", "1782951970"),
                ("X-Codex-Plan-Type", "pro"),
            ],
            vec![],
        ),
        (
            "additional + credits",
            r#"{"type":"codex.rate_limits","plan_type":"pro","rate_limits":{"allowed":true,"limit_reached":false,"primary":{"used_percent":48,"window_minutes":10080,"reset_after_seconds":523210,"reset_at":1786677299},"secondary":null},"additional_rate_limits":{"GPT-5.3-Codex-Spark":{"allowed":true,"limit_reached":false,"primary":{"used_percent":3,"window_minutes":300,"reset_after_seconds":10148,"reset_at":1787231961},"secondary":{"used_percent":63,"window_minutes":10080,"reset_after_seconds":75420,"reset_at":1787290791}}},"credits":{"has_credits":false,"unlimited":false,"balance":"0"}}"#,
            vec![
                ("X-Codex-Primary-Used-Percent", "48"),
                ("X-Codex-Primary-Reset-After-Seconds", "523210"),
                (
                    "X-Codex-Additional-GPT-5.3-Codex-Spark-Limit-Name",
                    "GPT-5.3-Codex-Spark",
                ),
                (
                    "X-Codex-Additional-GPT-5.3-Codex-Spark-Primary-Used-Percent",
                    "3",
                ),
                (
                    "X-Codex-Additional-GPT-5.3-Codex-Spark-Secondary-Used-Percent",
                    "63",
                ),
                ("X-Codex-Credits-Has-Credits", "false"),
                ("X-Codex-Credits-Unlimited", "false"),
                ("X-Codex-Credits-Balance", "0"),
            ],
            vec![],
        ),
        (
            "error frame",
            r#"{"type":"error","status_code":429,"headers":{"X-Codex-Primary-Used-Percent":"100","X-Codex-Primary-Window-Minutes":"10080","X-Codex-Primary-Reset-After-Seconds":"437380","X-Codex-Credits-Balance":"0","X-Codex-Turn-State":"must-not","Set-Cookie":"must-not"}}"#,
            vec![
                ("X-Codex-Primary-Used-Percent", "100"),
                ("X-Codex-Primary-Reset-After-Seconds", "437380"),
                ("X-Codex-Credits-Balance", "0"),
            ],
            vec!["Set-Cookie", "X-Codex-Turn-State"],
        ),
        (
            "safe error headers",
            r#"{"type":"error","headers":{"X-Ratelimit-Remaining-Requests":"7","Retry-After":"60","X-Codex-Primary-Over-Secondary-Limit-Percent":"0","X-Codex-Turn-State":"secret","Authorization":"Bearer secret"}}"#,
            vec![
                ("X-Ratelimit-Remaining-Requests", "7"),
                ("Retry-After", "60"),
                ("X-Codex-Primary-Over-Secondary-Limit-Percent", "0"),
            ],
            vec!["X-Codex-Turn-State", "Authorization"],
        ),
        (
            "no invented active limit; partial windows",
            r#"{"type":"codex.rate_limits","rate_limits":{"primary":{"used_percent":42,"window_minutes":300},"secondary":{"used_percent":17,"window_minutes":10080,"reset_after_seconds":60}}}"#,
            vec![("X-Codex-Secondary-Used-Percent", "17")],
            vec!["X-Codex-Primary-Used-Percent", "X-Codex-Active-Limit"],
        ),
        (
            "array + camelCase",
            r#"{"type":"codex.rate_limits","planType":"pro","meteredLimitName":"premium","rateLimit":{"allowed":true,"limitReached":false,"primary":{"usedPercent":71,"windowMinutes":10080,"resetAfterSeconds":60}},"additionalRateLimits":[{"limitName":"GPT-5.3-Codex-Spark","rateLimit":{"primary":{"usedPercent":13,"windowMinutes":300,"resetAt":1787399817},"secondary":{"usedPercent":51,"windowMinutes":10080,"resetAfterSeconds":120}}}]}"#,
            vec![
                ("X-Codex-Active-Limit", "premium"),
                ("X-Codex-Plan-Type", "pro"),
                ("X-Codex-Primary-Used-Percent", "71"),
                (
                    "X-Codex-Additional-GPT-5.3-Codex-Spark-Primary-Used-Percent",
                    "13",
                ),
                (
                    "X-Codex-Additional-GPT-5.3-Codex-Spark-Secondary-Reset-After-Seconds",
                    "120",
                ),
            ],
            vec![],
        ),
        (
            "invalid active limit keeps windows",
            r#"{"type":"codex.rate_limits","metered_limit_name":"bad limit","rate_limits":{"primary":{"used_percent":1,"window_minutes":300,"reset_after_seconds":60}}}"#,
            vec![("X-Codex-Primary-Used-Percent", "1")],
            vec!["X-Codex-Active-Limit"],
        ),
        (
            "production event",
            r#"{"type":"codex.rate_limits","plan_type":"pro","rate_limits":{"allowed":true,"limit_reached":false,"primary":{"used_percent":81,"window_minutes":10080,"reset_after_seconds":137160,"reset_at":1787588999},"secondary":null},"code_review_rate_limits":{"primary":{"used_percent":4,"window_minutes":300,"reset_after_seconds":900}},"additional_rate_limits":{"GPT-5.3-Codex-Spark":{"allowed":true,"limit_reached":false,"primary":{"used_percent":0,"window_minutes":300,"reset_after_seconds":18000}}},"credits":{"has_credits":false,"unlimited":false,"balance":"0"},"promo":null}"#,
            vec![
                ("X-Codex-Primary-Reset-At", "1787588999"),
                ("X-Codex-Code-Review-Primary-Used-Percent", "4"),
                (
                    "X-Codex-Additional-Gpt-5.3-Codex-Spark-Primary-Used-Percent",
                    "0",
                ),
            ],
            vec!["X-Codex-Secondary-Used-Percent"],
        ),
    ];
    for (name, payload, want, absent) in cases {
        let h =
            parse_quota_event_headers(payload.as_bytes()).unwrap_or_else(|| panic!("{name}: none"));
        let event = serde_json::from_str(payload).unwrap();
        assert_eq!(
            parse_quota_event_headers_value(&event).as_ref(),
            Some(&h),
            "{name}"
        );
        for (k, v) in want {
            assert_eq!(hg(&h, k), v, "{name}: {k}");
        }
        for k in absent {
            assert!(h.get(k).is_none(), "{name}: {k} leaked");
        }
    }
}

#[test]
fn quota_event_headers_rejects() {
    let big = "x".repeat(4096);
    for p in [
        String::new(),
        r#"{"type":"response.completed"}"#.into(),
        r#"{"type":"response.output_text.delta","delta":"hello"}"#.into(),
        format!(r#"{{"sequence_number":7,"type":"response.output_text.delta","delta":"{big}"}}"#),
        r#"{"type":"codex.rate_limits","rate_limits":{"primary":{"used_percent":101,"window_minutes":300,"reset_after_seconds":60}}}"#.into(),
        r#"{"type":"codex.rate_limits","rate_limits":{"primary":{"used_percent":42}}}"#.into(),
    ] {
        assert!(parse_quota_event_headers(p.as_bytes()).is_none(), "{p}");
        if let Ok(event) = serde_json::from_str(&p) {
            assert!(parse_quota_event_headers_value(&event).is_none(), "{p}");
        }
    }
    let large = format!(
        r#"{{"type":"codex.rate_limits","rate_limits":{{"primary":{{"used_percent":42,"window_minutes":10080,"reset_after_seconds":3600}}}},"padding":"{big}"}}"#
    );
    assert_eq!(
        hg(
            &parse_quota_event_headers(large.as_bytes()).unwrap(),
            "x-codex-primary-used-percent"
        ),
        "42"
    );
    let evil = r#"{"type":"codex.rate_limits","additional_rate_limits":[{"limit_name":"evil\r\nX-Injected: 1","primary":{"used_percent":3,"window_minutes":300,"reset_after_seconds":60}}]}"#;
    let h = parse_quota_event_headers(evil.as_bytes()).unwrap();
    assert!(h
        .iter()
        .all(|(_, v)| !v.to_str().unwrap_or("").contains(['\r', '\n'])));
}

#[test]
fn parse_quota_snapshot_from_headers() {
    let h = hm(&[
        ("x-codex-primary-used-percent", "42.5"),
        ("x-codex-primary-window-minutes", "300"),
        ("x-codex-primary-reset-after-seconds", "60"),
        ("x-codex-secondary-used-percent", "17"),
        ("x-codex-secondary-window-minutes", "10080"),
        ("x-codex-secondary-reset-at", "1700003600"),
    ]);
    let q = parse_quota_at(&h, t0()).unwrap();
    let p = q.primary.unwrap();
    assert_eq!(
        (p.used_percent, p.window_minutes, p.resets_at),
        (42.5, Some(300), Some(t0() + Duration::from_secs(60)))
    );
    assert_eq!(
        q.secondary.unwrap().resets_at,
        Some(t0() + Duration::from_secs(3600))
    );
    assert!(parse_quota_at(&HeaderMap::new(), t0()).is_none());
    assert!(parse_quota_at(&hm(&[("x-codex-primary-used-percent", "150")]), t0()).is_none());
    // event frame → headers → snapshot
    let ev = parse_quota_event_headers(br#"{"type":"codex.rate_limits","rate_limits":{"primary":{"used_percent":99,"window_minutes":300,"reset_after_seconds":10}}}"#).unwrap();
    assert_eq!(
        parse_quota_at(&ev, t0())
            .unwrap()
            .primary
            .unwrap()
            .used_percent,
        99.0
    );
}

#[test]
fn parse_codex_retry_after_layouts() {
    let now = t0();
    let cases: [(&str, &str, Option<u64>); 8] = [
        (
            "relative reset",
            r#"{"type":"usage_limit_reached","resets_in_seconds":3600}"#,
            Some(3600),
        ),
        (
            "absolute reset wins",
            r#"{"type":"usage_limit_reached","resets_at":1700000300,"resets_in_seconds":1}"#,
            Some(300),
        ),
        (
            "expired absolute falls back",
            r#"{"type":"usage_limit_reached","resets_at":1699999940,"resets_in_seconds":77}"#,
            Some(77),
        ),
        (
            "type trimmed/case-insensitive",
            r#"{"type":" USAGE_LIMIT_REACHED ","resets_in_seconds":30}"#,
            Some(30),
        ),
        ("missing reset", r#"{"type":"usage_limit_reached"}"#, None),
        (
            "expired reset",
            r#"{"type":"usage_limit_reached","resets_at":1699999940}"#,
            None,
        ),
        (
            "nonpositive reset",
            r#"{"type":"usage_limit_reached","resets_at":0,"resets_in_seconds":-1}"#,
            None,
        ),
        (
            "transient limit",
            r#"{"type":"rate_limit_error","resets_in_seconds":30}"#,
            None,
        ),
    ];
    for layout in ["nested", "top-level"] {
        for (name, body, want) in cases {
            let body = if layout == "nested" {
                format!(r#"{{"error":{body}}}"#)
            } else {
                body.to_string()
            };
            assert_eq!(
                parse_codex_retry_after(429, body.as_bytes(), now),
                want.map(Duration::from_secs),
                "{layout}/{name}"
            );
        }
    }
    assert_eq!(
        parse_codex_retry_after(
            500,
            br#"{"type":"usage_limit_reached","resets_in_seconds":3}"#,
            now
        ),
        None
    );
    assert!(is_usage_limit(
        br#"{"error":{"type":"usage_limit_reached"}}"#
    ));
    assert!(is_usage_limit(
        br#"{"error":{"code":"subscription_sharing_usage_limit_exceeded","resets_in_seconds":120}}"#
    ));
    assert!(is_usage_limit(
        br#"{"type":"response.failed","response":{"error":{"code":"subscription_sharing_usage_limit_exceeded"}}}"#
    ));
    assert_eq!(
        parse_codex_retry_after(
            429,
            br#"{"error":{"code":"subscription_sharing_usage_limit_exceeded","resets_in_seconds":120}}"#,
            now
        ),
        Some(Duration::from_secs(120))
    );
    assert_eq!(
        parse_codex_retry_after(
            429,
            br#"{"error":{"type":"subscription_sharing_usage_limit_exceeded","resets_at":1700000300,"resets_in_seconds":1}}"#,
            now
        ),
        Some(Duration::from_secs(300))
    );
    assert!(!is_usage_limit(
        br#"{"error":{"type":"rate_limit_exceeded"}}"#
    ));
}

#[test]
fn retry_after_429_precedence_and_cap() {
    let now = t0();
    assert_eq!(
        retry_after_for_429(&hm(&[("retry-after", "999999")]), b"{}", now),
        Some(quota::MAX_HEADER_RETRY_AFTER)
    );
    // body reset wins over header
    let h = hm(&[("retry-after", "5")]);
    assert_eq!(
        retry_after_for_429(
            &h,
            br#"{"error":{"type":"usage_limit_reached","resets_in_seconds":60}}"#,
            now
        ),
        Some(Duration::from_secs(60))
    );
    assert_eq!(
        retry_after_for_429(&h, b"{}", now),
        Some(Duration::from_secs(5))
    );
}

#[test]
fn quota_reset_outside_clock_range_keeps_usage_without_a_deadline() {
    for value in ["1e100", "1e19"] {
        let h = hm(&[
            ("x-codex-primary-used-percent", "50"),
            ("x-codex-primary-reset-after-seconds", value),
        ]);
        let q = parse_quota_at(&h, t0()).unwrap().primary.unwrap();
        assert_eq!(q.used_percent, 50.0);
        assert_eq!(q.resets_at, None);
    }
    assert_eq!(
        parse_codex_retry_after(
            429,
            br#"{"error":{"type":"usage_limit_reached","resets_in_seconds":1e100}}"#,
            t0(),
        ),
        None,
    );
}

#[test]
fn cloudflare_challenge_detection() {
    for (s, want) in [
        ("<html>Just a moment...</html> cloudflare", true),
        ("/cdn-cgi/challenge-platform/h/b", true),
        ("cf-mitigated: challenge", true),
        ("plain forbidden", false),
    ] {
        assert_eq!(is_cloudflare_challenge(s), want, "{s}");
    }
}

#[test]
fn canonical_model_key_strips_thinking_suffix() {
    for (i, o) in [
        ("gpt-5", "gpt-5"),
        (" gpt-5(high) ", "gpt-5"),
        ("(x)", "(x)"),
        ("a(b", "a(b"),
    ] {
        assert_eq!(canonical_model_key(i), o);
    }
}

#[test]
fn overload_streak_backoff_and_reset() {
    let (r, clk) = router(cfg(Strategy::FillFirst));
    let a: AccountId = "a".into();
    let ov = |cool| Outcome::Overloaded {
        streak: 2,
        base: Duration::from_secs(120),
        max: Duration::from_secs(300),
        cool,
        retry_after: None,
    };
    let left = |r: &CpaRouter| {
        r.model_cooling_until(&a, "m")
            .and_then(|t| {
                t.duration_since(t0() + Duration::from_millis(clk.0.load(Ordering::SeqCst)))
                    .ok()
            })
            .map(|d| d.as_secs())
    };
    // Last usable account (cool = false): counted, never cooled.
    for _ in 0..5 {
        r.report(&rq("m"), &a, &ov(false));
    }
    assert_eq!(r.model_cooling_until(&a, "m"), None);
    r.content_ok(&a, "m(high)");
    r.report(&rq("m"), &a, &ov(true));
    assert_eq!(r.model_cooling_until(&a, "m"), None, "below streak");
    r.report(&rq("m"), &a, &ov(true));
    assert_eq!(left(&r), Some(120));
    assert_eq!(r.cooling_reason(&a), None);
    assert_eq!(r.model_cooldowns(&a)[0].reason, ErrKind::Overloaded);
    // Not quota: selection error is not flagged as quota exhaustion.
    match r.select(&rq("m"), &[acct("a")]) {
        Err(RouteError::AllCoolingDown { quota, .. }) => assert!(!quota),
        x => panic!("{x:?}"),
    }
    clk.advance(Duration::from_secs(121));
    r.report(&rq("m"), &a, &Outcome::Success { quota: None });
    r.content_ok(&a, "n");
    r.report(&rq("m"), &a, &ov(true));
    r.report(&rq("m"), &a, &ov(true));
    assert_eq!(left(&r), Some(240));
    clk.0.fetch_add(241_000, Ordering::SeqCst);
    r.report(&rq("m"), &a, &ov(true));
    r.report(&rq("m"), &a, &ov(true));
    assert_eq!(left(&r), Some(300), "capped");
    // Delivered content resets the backoff level.
    clk.0.fetch_add(301_000, Ordering::SeqCst);
    r.content_ok(&a, "m(high)");
    r.report(&rq("m"), &a, &ov(true));
    r.report(&rq("m"), &a, &ov(true));
    assert_eq!(left(&r), Some(120));
    r.note_attempt(&a);
    let (att, n) = r.overload_stats(&a);
    assert_eq!((att, n), (1, 13));
}

/// `Retry-After` on an overload only lengthens a cooldown the streak triggers, capped at `max`;
/// it never cools below the streak nor the last usable account.
#[test]
fn overload_retry_after_extends_streak_cooldown_up_to_max() {
    let (r, clk) = router(cfg(Strategy::FillFirst));
    let a: AccountId = "a".into();
    let ov = |cool, ra: u64| Outcome::Overloaded {
        streak: 2,
        base: Duration::from_secs(120),
        max: Duration::from_secs(300),
        cool,
        retry_after: Some(Duration::from_secs(ra)),
    };
    let left = |r: &CpaRouter| {
        r.model_cooling_until(&a, "m")
            .and_then(|t| {
                t.duration_since(t0() + Duration::from_millis(clk.0.load(Ordering::SeqCst)))
                    .ok()
            })
            .map(|d| d.as_secs())
    };
    // Last usable account: never cooled, however long the advice.
    for _ in 0..3 {
        r.report(&rq("m"), &a, &ov(false, 3600));
    }
    assert_eq!(r.model_cooling_until(&a, "m"), None);
    r.content_ok(&a, "m");
    // One overload with long advice stays below the streak.
    r.report(&rq("m"), &a, &ov(true, 200));
    assert_eq!(
        r.model_cooling_until(&a, "m"),
        None,
        "advice does not skip the streak"
    );
    r.report(&rq("m"), &a, &ov(true, 200));
    assert_eq!(left(&r), Some(200), "advice beyond the step lengthens it");
    clk.0.fetch_add(201_000, Ordering::SeqCst);
    // Next level step is 240 s; shorter advice keeps the step.
    r.report(&rq("m"), &a, &ov(true, 5));
    r.report(&rq("m"), &a, &ov(true, 5));
    assert_eq!(left(&r), Some(240), "shorter advice keeps the step");
    clk.0.fetch_add(241_000, Ordering::SeqCst);
    r.content_ok(&a, "m");
    r.report(&rq("m"), &a, &ov(true, 3600));
    r.report(&rq("m"), &a, &ov(true, 3600));
    assert_eq!(left(&r), Some(300), "capped at max");
}

#[test]
fn stale_inflight_success_keeps_newer_cooldown() {
    let (r, clk) = router(RoutingConfig::default());
    let a: AccountId = "a".into();
    let mut inflight = rq("m");
    inflight.attempt_at = Some(t0());
    clk.advance(Duration::from_secs(1));
    r.report(
        &rq("m"),
        &a,
        &Outcome::RateLimited {
            retry_after: Some(Duration::from_secs(3600)),
            usage_limit: true,
            quota: None,
        },
    );
    clk.advance(Duration::from_secs(1));
    r.report(&inflight, &a, &Outcome::Success { quota: None });
    assert!(
        r.cooling_reason(&a).is_some(),
        "stale success must not clear"
    );
    let mut fresh = rq("m");
    fresh.attempt_at = Some(t0() + Duration::from_secs(3));
    clk.advance(Duration::from_secs(2));
    r.report(&fresh, &a, &Outcome::Success { quota: None });
    assert!(r.cooling_reason(&a).is_none(), "newer success clears");
}

#[test]
fn success_without_attempt_time_still_clears_cooldown() {
    let (r, clk) = router(RoutingConfig::default());
    let a: AccountId = "a".into();
    r.report(
        &rq("m"),
        &a,
        &Outcome::RateLimited {
            retry_after: Some(Duration::from_secs(3600)),
            usage_limit: true,
            quota: None,
        },
    );
    clk.advance(Duration::from_secs(1));
    r.report(&rq("m"), &a, &Outcome::Success { quota: None });
    assert!(r.cooling_reason(&a).is_none());
}

fn full_window(used: f64) -> QuotaSnapshot {
    QuotaSnapshot {
        primary: Some(ciallopa_core::QuotaWindow {
            used_percent: used,
            window_minutes: Some(10080),
            resets_at: Some(t0() + Duration::from_secs(86_400)),
        }),
        secondary: None,
        plan: None,
    }
}

fn mark(r: &CpaRouter, id: &str, used: f64) {
    r.report(
        &rq("m"),
        &id.into(),
        &Outcome::Success {
            quota: Some(full_window(used)),
        },
    );
}

#[test]
fn full_account_is_last_resort_for_new_sessions() {
    // Threshold off (default): a window at 100% still serves from purchased credits, so the
    // upstream never says "limit reached"; other accounts with quota go first.
    let (r, _) = router(aff(RebindOn::Quota, true));
    let a = [acct("a"), acct("b")];
    mark(&r, "a", 100.0);
    assert_eq!(pick(&r, &rq("m"), &a), "b");
    assert_eq!(pick(&r, &rq_s("m", "codex:new"), &a), "b");
    // Every account full: credits are the last resort, nothing is refused.
    mark(&r, "b", 100.0);
    assert_eq!(pick(&r, &rq_s("m", "codex:other"), &a), "a");
}

#[test]
fn bound_session_moves_off_a_full_account() {
    let (r, _) = router(aff(RebindOn::Quota, true));
    let a = [acct("a"), acct("b")];
    let bound = rq_s("m", "codex:bound");
    assert_eq!(pick(&r, &bound, &a), "a");
    mark(&r, "a", 100.0);
    let s = r.select(&bound, &a).unwrap();
    assert_eq!((s.account.as_str(), s.from_binding), ("b", false));
    // The binding moved with it, and stays when the old account recovers.
    mark(&r, "a", 10.0);
    let s = r.select(&bound, &a).unwrap();
    assert_eq!((s.account.as_str(), s.from_binding), ("b", true));
}

#[test]
fn bound_session_stays_when_every_account_is_full() {
    let (r, _) = router(aff(RebindOn::Quota, true));
    let a = [acct("a"), acct("b")];
    let bound = rq_s("m", "codex:bound");
    assert_eq!(pick(&r, &bound, &a), "a");
    mark(&r, "a", 100.0);
    mark(&r, "b", 100.0);
    let s = r.select(&bound, &a).unwrap();
    assert_eq!((s.account.as_str(), s.from_binding), ("a", true));
}

#[test]
fn threshold_falls_back_to_accounts_below_full() {
    // Everything is over the threshold: still prefer the one that is not full.
    let (r, _) = router(RoutingConfig {
        quota_avoid_threshold: 0.9,
        ..cfg(Strategy::FillFirst)
    });
    let a = [acct("a"), acct("b")];
    mark(&r, "a", 100.0);
    mark(&r, "b", 95.0);
    assert_eq!(pick(&r, &rq("m"), &a), "b");
}

#[test]
fn prefer_other_only_when_another_account_has_quota() {
    let (r, _) = router(aff(RebindOn::Quota, true));
    let a = [acct("a"), acct("b")];
    let m = rq("m");
    assert!(!r.prefer_other(&m, &"a".into(), &a), "nothing known");
    mark(&r, "a", 100.0);
    assert!(r.prefer_other(&m, &"a".into(), &a));
    assert!(!r.prefer_other(&m, &"b".into(), &a));
    let b_off = [
        acct("a"),
        Account {
            disabled: true,
            ..acct("b")
        },
    ];
    assert!(
        !r.prefer_other(&m, &"a".into(), &b_off),
        "only disabled others"
    );
    let b_excluded = RouteRequest {
        exclude: vec!["b".into()],
        ..rq("m")
    };
    assert!(
        !r.prefer_other(&b_excluded, &"a".into(), &a),
        "the only account with quota is excluded"
    );
    r.report(
        &rq("m"),
        &"b".into(),
        &Outcome::RateLimited {
            retry_after: Some(Duration::from_secs(60)),
            usage_limit: true,
            quota: None,
        },
    );
    assert!(!r.prefer_other(&m, &"a".into(), &a), "b cooling down");
}

#[test]
fn prefer_other_ignores_accounts_weighted_round_robin_never_picks() {
    let (r, _) = router(cfg(Strategy::WeightedRoundRobin));
    mark(&r, "a", 100.0);
    assert!(!r.prefer_other(&rq("m"), &"a".into(), &[acct("a"), acct_w("b", 0)]));
    assert!(r.prefer_other(&rq("m"), &"a".into(), &[acct("a"), acct_w("b", 1)]));
}

#[test]
fn usable_other_follows_select_eligibility() {
    let a: AccountId = "a".into();
    let (r, _) = router(cfg(Strategy::WeightedRoundRobin));
    assert!(!r.usable_other(&rq("m"), &a, &[acct("a"), acct_w("b", 0)]));
    assert!(r.usable_other(&rq("m"), &a, &[acct("a"), acct_w("b", 1)]));
    // Without weighted round robin, a zero weight does not matter (as in `select`).
    let (r, _) = router(cfg(Strategy::RoundRobin));
    assert!(r.usable_other(&rq("m"), &a, &[acct("a"), acct_w("b", 0)]));
    let accounts = [acct("a"), acct("b")];
    assert!(!r.usable_other(&rq("m"), &a, &[acct("a")]), "only itself");
    let b_excluded = RouteRequest {
        exclude: vec!["b".into()],
        ..rq("m")
    };
    assert!(!r.usable_other(&b_excluded, &a, &accounts));
    // A cooldown for another model does not count; one for this model or the account does.
    r.report(
        &rq("other"),
        &"b".into(),
        &Outcome::NotFound {
            retry_after: None,
            cooldown: Duration::from_secs(60),
        },
    );
    assert!(r.usable_other(&rq("m"), &a, &accounts));
    assert!(!r.usable_other(&rq("other"), &a, &accounts));
    r.report(&rq("m"), &"b".into(), &Outcome::AuthFailed);
    assert!(!r.usable_other(&rq("m"), &a, &accounts));
}

#[test]
fn usable_other_has_no_side_effects() {
    let (r, _) = router(cfg(Strategy::RoundRobin));
    let a = [acct("a"), acct("b"), acct("c")];
    assert_eq!(pick(&r, &rq("m"), &a), "a");
    for _ in 0..3 {
        assert!(r.usable_other(&rq("m"), &"a".into(), &a));
        assert!(!r.prefer_other(&rq("m"), &"a".into(), &a));
    }
    assert_eq!(pick(&r, &rq("m"), &a), "b", "rotation unchanged");
}

/// `usable_other(req, cur, A)` is exactly whether `select` succeeds with `cur` also excluded.
#[test]
fn usable_other_agrees_with_select() {
    #[derive(Clone, Copy, Debug)]
    enum Cool {
        None,
        Model,
        OtherModel,
        Account,
        Expired,
    }
    const COOLS: [Cool; 5] = [
        Cool::None,
        Cool::Model,
        Cool::OtherModel,
        Cool::Account,
        Cool::Expired,
    ];
    let cur: AccountId = "a".into();
    for strategy in [
        Strategy::RoundRobin,
        Strategy::WeightedRoundRobin,
        Strategy::FillFirst,
    ] {
        // Per other account: disabled, weight, cooldown, excluded.
        for case in 0..(2 * 2 * COOLS.len() * 2).pow(2) {
            let (r, clk) = router(cfg(strategy));
            let mut accounts = vec![acct("a")];
            let mut exclude = vec![];
            let mut rest = case;
            for id in ["b", "c"] {
                let mut digit = |n: usize| {
                    let d = rest % n;
                    rest /= n;
                    d
                };
                let (disabled, weight, cool, excluded) = (
                    digit(2) == 1,
                    digit(2) as i64,
                    COOLS[digit(COOLS.len())],
                    digit(2) == 1,
                );
                accounts.push(Account {
                    disabled,
                    ..acct_w(id, weight)
                });
                if excluded {
                    exclude.push(id.into());
                }
                let not_found = |model: &str, secs| {
                    r.report(
                        &rq(model),
                        &id.into(),
                        &Outcome::NotFound {
                            retry_after: None,
                            cooldown: Duration::from_secs(secs),
                        },
                    )
                };
                match cool {
                    Cool::None => {}
                    Cool::Model => not_found("m", 600),
                    Cool::OtherModel => not_found("x", 600),
                    Cool::Account => r.report(&rq("m"), &id.into(), &Outcome::AuthFailed),
                    Cool::Expired => not_found("m", 1),
                }
            }
            clk.advance(Duration::from_secs(2));
            let req = RouteRequest {
                exclude: exclude.clone(),
                ..rq("m")
            };
            let mut with_cur = req.clone();
            with_cur.exclude.push(cur.clone());
            assert_eq!(
                r.usable_other(&req, &cur, &accounts),
                r.select(&with_cur, &accounts).is_ok(),
                "{strategy:?} {accounts:?} exclude={exclude:?}"
            );
        }
    }
}

#[test]
fn model_unsupported_stays_per_model_and_clears_on_plan_upgrade() {
    let (r, _) = router(RoutingConfig {
        strategy: Strategy::FillFirst,
        quota_avoid_threshold: 0.85,
        ..aff(RebindOn::Quota, true)
    });
    let mut a = acct("a");
    a.plan_type = Some("plus".into());
    let mut b = acct("b");
    b.plan_type = Some("pro".into());
    let accounts = [a.clone(), b.clone()];
    let bound_sol = rq_s("gpt-6.2-sol", "codex:t1");
    let bound_mini = rq_s("gpt-5.2-mini", "codex:t1");

    assert_eq!(pick(&r, &bound_sol, &accounts), "a");
    assert_eq!(pick(&r, &bound_mini, &accounts), "a");

    // Observing `plan=free` does NOT globally banish `a`: usable models keep routing to `a`.
    r.observe_plan(&a.id, "Free");
    assert!(!r.prefer_other(&bound_mini, &a.id, &accounts));
    assert_eq!(pick(&r, &rq("gpt-5.2-mini"), &accounts), "a");

    // Cooling `(a, gpt-6.2-sol)` with ModelUnsupported moves only `gpt-6.2-sol` to `b`;
    // other usable models (cold and bound) continue trying `a`.
    r.report(
        &bound_sol,
        &a.id,
        &Outcome::ModelUnsupported { retry_after: None },
    );
    assert!(r.model_cooling_until(&a.id, "gpt-6.2-sol").is_some());
    assert!(r.model_cooling_until(&a.id, "gpt-5.2-mini").is_none());
    assert_eq!(pick(&r, &bound_sol, &accounts), "b");
    assert_eq!(pick(&r, &rq("gpt-6.2-sol"), &accounts), "b");
    assert_eq!(pick(&r, &bound_mini, &accounts), "a");
    assert_eq!(pick(&r, &rq("gpt-5.2-mini"), &accounts), "a");

    // A non-ModelUnsupported cooldown on another model survives plan upgrade.
    r.report(
        &rq("gpt-5.2-mini"),
        &a.id,
        &Outcome::RateLimited {
            retry_after: Some(Duration::from_secs(60)),
            usage_limit: false,
            quota: None,
        },
    );

    // Renewal (`free` -> `plus`) immediately clears ModelUnsupported cooldowns on `a`,
    // while keeping unrelated rate-limit cooldowns intact.
    r.observe_plan(&a.id, "plus");
    assert!(r.model_cooling_until(&a.id, "gpt-6.2-sol").is_none());
    assert!(r.model_cooling_until(&a.id, "gpt-5.2-mini").is_some());
    assert_eq!(pick(&r, &rq("gpt-6.2-sol"), &accounts), "a");

    // Empty model key (used by WS handshake) is never polluted by ModelUnsupported.
    r.report(
        &rq(""),
        &a.id,
        &Outcome::ModelUnsupported { retry_after: None },
    );
    assert!(r.model_cooling_until(&a.id, "").is_none());
}

#[test]
fn cold_pick_prefers_observed_support_but_falls_back_to_the_full_pool() {
    let (r, _) = router(cfg(Strategy::FillFirst));
    let mut accounts = ["a", "b", "c", "d"]
        .map(|id| Account {
            plan_type: Some("free".into()),
            ..acct_p(id, 10)
        })
        .to_vec();
    let pro = Account {
        plan_type: Some("pro".into()),
        ..acct("pro")
    };
    accounts.push(pro.clone());
    let model = rq("gpt-5.4(high)");

    assert_eq!(pick(&r, &model, &accounts), "a", "no directories yet");
    for a in &accounts[..4] {
        r.observe_models(&a.id, ["gpt-5.2-mini".into()].into());
    }
    r.observe_models(&pro.id, [" gpt-5.4 ".into(), " ".into()].into());
    assert_eq!(pick(&r, &model, &accounts), "pro");
    assert_eq!(pick(&r, &rq("hidden"), &accounts), "a");
    assert_eq!(pick(&r, &rq(""), &accounts), "a");

    r.report(
        &model,
        &pro.id,
        &Outcome::ModelUnsupported { retry_after: None },
    );
    assert_eq!(pick(&r, &model, &accounts), "a", "known support is cooling");
}

#[test]
fn observed_models_do_not_override_a_live_session_binding() {
    let (r, _) = router(aff(RebindOn::Quota, true));
    let accounts = [acct_p("a", 10), acct("b")];
    let bound = rq_s("m", "existing");
    assert_eq!(pick(&r, &bound, &accounts), "a");
    r.observe_models(&accounts[1].id, ["m".into()].into());
    let selection = r.select(&bound, &accounts).unwrap();
    assert!(selection.from_binding);
    assert_eq!(selection.account, "a");
    assert_eq!(pick(&r, &rq("m"), &accounts), "b");
}

#[test]
fn plan_changes_and_manual_resets_invalidate_observed_models() {
    let (r, _) = router(cfg(Strategy::FillFirst));
    let accounts = [acct_p("a", 10), acct("b")];
    let id = &accounts[1].id;
    let req = rq("m");
    let observe_models = || r.observe_models(id, ["m".into()].into());
    let selected = || pick(&r, &req, &accounts);
    let report_plan = |plan: &str, rate_limited: bool| {
        let quota = Some(QuotaSnapshot {
            plan: Some(plan.into()),
            ..Default::default()
        });
        let outcome = if rate_limited {
            Outcome::RateLimited {
                retry_after: Some(Duration::from_secs(60)),
                usage_limit: false,
                quota,
            }
        } else {
            Outcome::Success { quota }
        };
        r.report(&rq("other"), id, &outcome);
    };

    assert_eq!(r.plan_generation(), 0);
    observe_models();
    r.observe_plan(id, " ");
    assert_eq!(r.plan_generation(), 0);
    assert_eq!(selected(), "b");
    r.observe_plan(id, " Free ");
    assert_eq!(r.observed_plan(id).as_deref(), Some("free"));
    assert_eq!(r.plan_generation(), 1);
    assert_eq!(selected(), "a");

    observe_models();
    r.observe_plan(id, "FREE");
    report_plan("FREE", false);
    assert_eq!(r.plan_generation(), 1);
    assert_eq!(selected(), "b");
    report_plan("plus", false);
    assert_eq!(r.observed_plan(id).as_deref(), Some("plus"));
    assert_eq!(r.plan_generation(), 2);
    assert_eq!(selected(), "a");

    observe_models();
    report_plan("pro", true);
    assert_eq!(r.observed_plan(id).as_deref(), Some("pro"));
    assert_eq!(r.plan_generation(), 3);
    assert_eq!(selected(), "a");
    observe_models();
    assert!(r.clear_cooldown(id));
    assert_eq!(r.observed_plan(id), None);
    assert_eq!(r.plan_generation(), 4);
    assert_eq!(selected(), "a");

    observe_models();
    r.clear_cooldown(id);
    assert_eq!(r.plan_generation(), 5, "model catalog alone invalidates");
    assert_eq!(selected(), "a");
    r.observe_plan(id, "free");
    r.clear_cooldown(id);
    assert_eq!(r.plan_generation(), 7, "plan alone invalidates");
    assert!(!r.clear_cooldown(id));
    assert_eq!(r.plan_generation(), 7);

    observe_models();
    assert_eq!(selected(), "b");
    r.forget_account(id);
    assert_eq!(selected(), "a");
}

#[test]
fn hard_cooling_is_account_level_and_only_for_live_hard_failures() {
    let (r, clk) = router(RoutingConfig::default());
    let req = rq("m");
    let short = Duration::from_secs(60);
    for (name, outcome) in [
        ("auth", Outcome::AuthFailed),
        (
            "payment",
            Outcome::PaymentRequired {
                deactivated: false,
                cooldown: short,
            },
        ),
        (
            "workspace",
            Outcome::PaymentRequired {
                deactivated: true,
                cooldown: short,
            },
        ),
    ] {
        let id = name.into();
        r.report(&req, &id, &outcome);
        r.report(
            &req,
            &id,
            &Outcome::ModelUnsupported {
                retry_after: Some(AUTH_COOLDOWN * 2),
            },
        );
        let expected = match name {
            "auth" => "auth",
            "payment" => "payment_required",
            _ => "workspace_deactivated",
        };
        assert_eq!(r.cooling_reason(&id), Some(expected));
        assert!(r.is_hard_cooling(&id), "{name}");
    }
    clk.advance(AUTH_COOLDOWN);
    for name in ["auth", "payment", "workspace"] {
        assert!(!r.is_hard_cooling(&name.into()), "{name} expired");
    }
    for (name, outcome, reason) in [
        (
            "usage",
            Outcome::RateLimited {
                retry_after: Some(short),
                usage_limit: true,
                quota: None,
            },
            "usage_limit",
        ),
        (
            "quota",
            Outcome::RateLimited {
                retry_after: Some(short),
                usage_limit: false,
                quota: None,
            },
            "rate_limited",
        ),
        (
            "overload",
            Outcome::Overloaded {
                streak: 1,
                base: short,
                max: short,
                cool: true,
                retry_after: None,
            },
            "overloaded",
        ),
        (
            "transient",
            Outcome::ServerError {
                status: 502,
                cooldown: Some(short),
            },
            "transient",
        ),
    ] {
        let id = name.into();
        for _ in 0..TRANSIENT_STREAK {
            r.report(&req, &id, &outcome);
        }
        let scoped = matches!(name, "quota" | "transient" | "overload");
        assert_eq!(r.cooling_reason(&id), (!scoped).then_some(reason));
        if scoped {
            assert_eq!(r.model_cooldowns(&id)[0].reason.as_str(), reason);
        }
        assert!(!r.is_hard_cooling(&id), "{name}");
    }
}

#[test]
fn parse_plan_from_headers_and_rate_limits_event() {
    let h = hm(&[("x-codex-plan-type", "Free")]);
    assert_eq!(parse_plan(&h).as_deref(), Some("free"));
    let q = parse_quota_at(&h, t0()).unwrap();
    assert_eq!(q.plan.as_deref(), Some("free"));
    assert!(q.primary.is_none() && q.secondary.is_none());

    let ev = parse_quota_event_headers(
        br#"{"type":"codex.rate_limits","plan_type":"free","rate_limits":null}"#,
    )
    .unwrap();
    let q2 = parse_quota_at(&ev, t0()).unwrap();
    assert_eq!(q2.plan.as_deref(), Some("free"));
}

fn limited(label: &str, share: u8) -> RouteRequest {
    RouteRequest {
        client_key_label: Some(label.into()),
        quota_share_percent: Some(share),
        ..rq_s("m", label)
    }
}

fn cycle(pct: f64) -> QuotaSnapshot {
    QuotaSnapshot {
        primary: Some(ciallopa_core::QuotaWindow {
            window_minutes: Some(10080),
            resets_at: Some(t0() + Duration::from_secs(3600)),
            used_percent: pct,
        }),
        ..Default::default()
    }
}

fn burn(r: &CpaRouter, id: &AccountId, pct: f64) {
    r.observe_quota(id, &cycle(0.0), t0());
    r.record_key_usage(id, "rin", 100., t0());
    r.observe_quota(id, &cycle(pct), t0());
}

fn external(other: f64) -> ExternalCreditsUpdate {
    ExternalCreditsUpdate {
        baseline_started_ms: ms(t0()),
        resets_at_ms: ms(t0()) + 3_600_000,
        other,
        by_key: BTreeMap::new(),
    }
}

#[test]
fn external_counts_only_weights_that_have_settled_at_least_once() {
    let id = &"a".to_owned();
    let (r, _) = router(RoutingConfig::default());
    r.observe_quota(id, &cycle(0.), t0());
    r.observe_quota_for_attempt(id, &cycle(40.), t0(), Some(1));
    r.record_key_usage_with_id(id, "other", 300., t0(), Some(2));
    r.record_key_usage_with_id(id, "rin", 100., t0(), Some(1));
    let b = &r.cycle_share_baselines()[id];
    // Both are pending the next interval, but rin already settled 40 points.
    assert_eq!(b.interval_weights, b.key_credits);
    assert_eq!(b.unsettled_weight, Some(300.));
    let s = r
        .set_external_credits(id, external(100.), None, ms(t0()))
        .unwrap();
    assert_eq!(s.keys[1].used_pct, 20.);
    assert_eq!(s.unattributed_pct, 20.);
    r.observe_quota(id, &cycle(44.), t0());
    let b = &r.cycle_share_baselines()[id];
    assert_eq!(b.unsettled_weight, Some(0.));
    assert_eq!(b.settled_pct["rin"], 41.);
    assert_eq!(r.cycle_share_snapshot(id).unwrap().keys[1].used_pct, 21.);

    let r = dense_local_cycle([12.; 5]);
    let at = (r.clock)();
    r.observe_quota_for_attempt(id, &cycle(6.), at, Some(3));
    r.record_key_usage_with_id(id, "rin", 10., at, Some(3));
    let b = &r.cycle_share_baselines()[id];
    assert!(b.interval_weights.is_empty());
    assert_eq!(b.unsettled_weight, Some(0.));
}

#[test]
fn external_integer_cap_is_not_rounded_below_the_limit() {
    let id = &"a".to_owned();
    let (r, _) = router(RoutingConfig::default());
    r.observe_quota(id, &cycle(0.), t0());
    r.record_key_usage(id, "rin", 42., t0());
    r.observe_quota(id, &cycle(50.), t0());
    let mut update = external(0.);
    update.by_key.insert("illya".into(), 58.);
    let s = r.set_external_credits(id, update, None, ms(t0())).unwrap();
    assert_eq!(s.keys[0].used_pct, 29.);
    assert!(r.key_share_exhausted(&limited("illya", 29), id));
}

#[test]
fn external_uses_unattributed_growth_before_reducing_settlements() {
    let id = &"a".to_owned();
    let (r, _) = router(RoutingConfig::default());
    r.observe_quota(id, &cycle(0.), t0());
    r.record_key_usage(id, "rin", 4000., t0());
    r.observe_quota(id, &cycle(42.), t0());
    r.observe_quota(id, &cycle(50.), t0());
    r.observe_quota_for_attempt(id, &cycle(55.), t0(), Some(1));
    let s = r
        .set_external_credits(id, external(100.), None, ms(t0()))
        .unwrap();
    assert_eq!((s.keys[0].used_pct, s.unattributed_pct), (42., 8.));
    let s = r
        .set_external_credits(id, external(6000.), None, ms(t0()))
        .unwrap();
    assert_eq!((s.keys[0].used_pct, s.unattributed_pct), (20., 30.));
    assert_eq!(r.cycle_share_baselines()[id].pending_attempt_id, Some(1));
}

#[test]
fn external_retry_keeps_fit_and_generation_and_clear_matches_unedited_router() {
    let id = &"a".to_owned();
    let (r, _) = router(RoutingConfig::default());
    let (control, _) = router(RoutingConfig::default());
    for router in [&r, &control] {
        router.observe_quota(id, &cycle(0.), t0());
        router.record_key_usage(id, "rin", 4000., t0());
        router.observe_quota(id, &cycle(50.), t0());
    }
    let fit = Some(ExternalFit {
        local_credits: 4000.,
        delta_pct: 50.,
    });
    r.set_external_credits(id, external(6000.), fit, ms(t0()))
        .unwrap();
    r.set_external_credits(id, external(7500.), fit, ms(t0()))
        .unwrap();
    for router in [&r, &control] {
        for n in 1..=6 {
            let at = t0() + Duration::from_millis(n);
            router.record_key_usage_with_id(id, "illya", 30., at, Some(n as i64));
            router.observe_quota(id, &cycle(50. + n as f64), at);
        }
        let at = t0() + Duration::from_millis(7);
        router.observe_quota_for_attempt(id, &cycle(61.), at, Some(7));
        router.record_key_usage_with_id(id, "rin", 10., at, Some(8));
    }
    let before = r.cycle_share_baselines();
    let generation = r.cycle_share_generation();
    let mut retry = external(7500.);
    retry.by_key.insert("illya".into(), 0.);
    r.set_external_credits(id, retry, None, ms(t0()) + 10)
        .unwrap();
    assert_eq!(r.cycle_share_generation(), generation);
    assert_eq!(r.cycle_share_baselines(), before);
    let mut native = before;
    native.get_mut(id).unwrap().external = None;
    assert_eq!(native, control.cycle_share_baselines());
    for _ in 0..2 {
        r.set_external_credits(id, external(0.), None, ms(t0()) + 20)
            .unwrap();
        assert_eq!(r.cycle_share_generation(), generation + 1);
        assert_eq!(r.cycle_share_baselines(), control.cycle_share_baselines());
        assert_eq!(r.cycle_share_snapshot(id), control.cycle_share_snapshot(id));
    }
}

#[test]
fn legacy_external_credits_distinguish_unsettled_weights_from_pending_owners() {
    let accounts = [acct("a")];
    let id = &accounts[0].id;
    let start = ms(t0());
    for (lag, slope, credits, stored, unsettled) in [
        (1, None, 4100., None, 100.),
        (0, Some(80.), 4100., None, 100.),
        // Without a slope the same completion can settle a pending increase
        // and remain in the interval. Its 100 credits already count in 4000.
        (0, None, 4000., None, 0.),
        // A later plateau advances the cursor. Preserve an explicit zero.
        (1, None, 4000., Some(0.), 0.),
    ] {
        let (r, _) = router(RoutingConfig::default());
        let mut checkpoint = json!({
            "window_minutes": 10080, "resets_at_ms": start + 3_600_000,
            "baseline_used_pct": 0., "baseline_started_ms": start, "fresh_reset": false,
            "high_water_pct": 50., "settled_pct": {"rin": 50.}, "ref_slope": slope,
            "key_credits": {"rin": credits}, "key_credits_complete": true,
            "interval_weights": {"rin": 100.}, "settled_at_ms": start, "checkpoint_at_ms": start + lag
        });
        if let Some(weight) = stored {
            checkpoint["unsettled_weight"] = json!(weight);
        }
        r.hydrate_cycle_share(
            id,
            CycleShareHydration {
                baseline: serde_json::from_value(checkpoint).unwrap(),
                quota: Some((cycle(50.), t0())),
                ..Default::default()
            },
        );
        let mut update = external(0.);
        update.by_key.insert("illya".into(), 6000.);
        let s = r
            .set_external_credits(id, update, None, start + lag)
            .unwrap();
        assert_eq!(s.keys[0].used_pct, 30., "{s:?}");
        assert_eq!(
            r.select(&limited("illya", 30), &accounts),
            Err(RouteError::KeyQuotaShareExhausted)
        );
        assert_eq!(
            json!(r.cycle_share_baselines()[id])["unsettled_weight"],
            unsettled
        );
    }
}

#[test]
fn legacy_external_credits_infer_same_tick_clean_step_and_cross_key_intervals() {
    let accounts = [acct("a")];
    let id = &accounts[0].id;
    let start = ms(t0());

    // Case 1: Normal same-attempt_at forwarding without a learned slope yet.
    // Header settles previous interval (populating recent_clean_steps) and
    // completion records new interval weight at the exact same attempt_at.
    let (live, _) = router(RoutingConfig::default());
    live.observe_quota(id, &cycle(0.), t0());
    live.record_key_usage(id, "rin", 3800., t0());
    live.observe_quota(id, &cycle(49.), t0() + Duration::from_secs(1));
    live.record_key_usage(id, "rin", 200., t0() + Duration::from_secs(1));
    let at = t0() + Duration::from_secs(2);
    live.observe_quota_for_attempt(id, &cycle(50.), at, Some(10));
    live.record_key_usage_with_id(id, "rin", 100., at, Some(10));
    let mut legacy = serde_json::to_value(&live.cycle_share_baselines()[id]).unwrap();
    legacy.as_object_mut().unwrap().remove("unsettled_weight");
    assert!(!live.cycle_share_baselines()[id]
        .recent_clean_steps
        .is_empty());

    let (restored, _) = router(RoutingConfig::default());
    restored.hydrate_cycle_share(
        id,
        CycleShareHydration {
            baseline: serde_json::from_value(legacy).unwrap(),
            quota: Some((cycle(50.), at)),
            ..Default::default()
        },
    );
    assert_eq!(
        restored.cycle_share_baselines()[id].unsettled_weight,
        Some(100.)
    );
    let mut update = external(0.);
    update.by_key.insert("illya".into(), 6000.);
    let s = restored
        .set_external_credits(id, update, None, ms(at))
        .unwrap();
    assert_eq!(s.keys[0].used_pct, 30.);
    assert_eq!(
        restored.select(&limited("illya", 30), &accounts),
        Err(RouteError::KeyQuotaShareExhausted)
    );

    // Case 2: Cross-key unsettled interval weight on the same settlement tick
    // (recent_clean_steps empty, ref_slope None) where tail key has settled_pct == 0.
    let (cross, _) = router(RoutingConfig::default());
    let cross_cp = json!({
        "window_minutes": 10080, "resets_at_ms": start + 3_600_000,
        "baseline_used_pct": 0., "baseline_started_ms": start, "fresh_reset": false,
        "high_water_pct": 50., "settled_pct": {"rin": 50.}, "ref_slope": null,
        "key_credits": {"rin": 4000., "other": 100.}, "key_credits_complete": true,
        "interval_weights": {"other": 100.}, "settled_at_ms": start, "checkpoint_at_ms": start
    });
    cross.hydrate_cycle_share(
        id,
        CycleShareHydration {
            baseline: serde_json::from_value(cross_cp).unwrap(),
            quota: Some((cycle(50.), t0())),
            ..Default::default()
        },
    );
    assert_eq!(
        cross.cycle_share_baselines()[id].unsettled_weight,
        Some(100.)
    );
    let mut update = external(0.);
    update.by_key.insert("illya".into(), 6000.);
    let s = cross.set_external_credits(id, update, None, start).unwrap();
    assert_eq!(s.keys[0].used_pct, 30.);
    assert_eq!(
        cross.select(&limited("illya", 30), &accounts),
        Err(RouteError::KeyQuotaShareExhausted)
    );
}

#[test]
fn hydrate_with_saved_last_used_pct_ignores_stale_pre_cursor_sql_snapshot() {
    let accounts = [acct("a")];
    let id = &accounts[0].id;
    let t1 = t0() + Duration::from_secs(1);
    let t2 = t0() + Duration::from_secs(2);

    let (live, _) = router(RoutingConfig::default());
    live.observe_quota(id, &cycle(0.), t0());
    live.record_key_usage(id, "rin", 100., t0());
    live.observe_quota(id, &cycle(5.), t1);
    // Simulate a retried/overloaded attempt that observed 15% in memory while
    // SQLite quota_obs retained only the earlier 5% row at t1.
    live.observe_quota(id, &cycle(15.), t2);
    live.set_external_credits(id, external(100.), None, ms(t2))
        .unwrap();
    let before = live.cycle_share_snapshot(id).unwrap();
    assert_eq!(before.current_used_pct, 15.);
    assert_eq!(
        live.select(&limited("rin", 4), &accounts),
        Err(RouteError::KeyQuotaShareExhausted)
    );

    let (restored, _) = router(RoutingConfig::default());
    restored.hydrate_cycle_share(
        id,
        CycleShareHydration {
            baseline: live.cycle_share_baselines()[id].clone(),
            quota: Some((cycle(5.), t1)),
            ..Default::default()
        },
    );
    let after = restored.cycle_share_snapshot(id).unwrap();
    assert_eq!(after.current_used_pct, 15.);
    assert_eq!(after.keys, before.keys);
    assert_eq!(after.external, before.external);
    assert_eq!(
        restored.select(&limited("rin", 4), &accounts),
        Err(RouteError::KeyQuotaShareExhausted)
    );
}

#[test]
fn external_does_not_reduce_incomplete_v2_or_survive_a_reset() {
    let (r, _) = router(RoutingConfig::default());
    let id = &"a".to_owned();
    let baseline: CycleShareBaseline = serde_json::from_value(json!({
        "window_minutes": 10080, "resets_at_ms": ms(t0()) + 3_600_000,
        "baseline_used_pct": 0., "baseline_started_ms": ms(t0()), "fresh_reset": false,
        "high_water_pct": 42., "settled_pct": {"rin": 42., "ghost": 0.},
        "checkpoint_at_ms": ms(t0())
    }))
    .unwrap();
    assert!(baseline.unsettled_weight.is_none() && baseline.external.is_none());
    r.hydrate_cycle_share(
        id,
        CycleShareHydration {
            baseline,
            quota: Some((cycle(42.), t0())),
            ..Default::default()
        },
    );
    let s = r
        .set_external_credits(id, external(6000.), None, ms(t0()))
        .unwrap();
    assert_eq!(r.cycle_share_baselines()[id].unsettled_weight, Some(0.));
    assert_eq!(s.keys.len(), 1);
    assert_eq!(s.keys[0].used_pct, 42.);
    r.reset_account_quota(id, t0());
    assert!(r.cycle_share_baselines()[id].external.is_none());
    assert_eq!(
        r.set_external_credits(id, external(1.), None, ms(t0())),
        Err(ExternalCreditsError::NoLiveCycle)
    );
}

#[test]
fn long_window_requires_future_reset_and_more_than_a_day() {
    let mut q = cycle(100.);
    for minutes in [Some(10080), Some(43200)] {
        q.primary.as_mut().unwrap().window_minutes = minutes;
        assert_eq!(long_window(&q, t0()), q.primary.as_ref());
    }
    q.secondary = cycle(50.).primary;
    q.primary.as_mut().unwrap().window_minutes = Some(300);
    assert_eq!(long_window(&q, t0()), q.secondary.as_ref());
    for reset in [Some(t0()), Some(t0() - Duration::from_secs(1)), None] {
        q.secondary.as_mut().unwrap().resets_at = reset;
        assert!(long_window(&q, t0()).is_none());
    }
    q.secondary = None;
    for minutes in [Some(300), Some(1440), None] {
        q.primary.as_mut().unwrap().window_minutes = minutes;
        assert!(long_window(&q, t0()).is_none());
    }
}

#[test]
fn cycle_share_generation_tracks_changes_only() {
    let (r, _) = router(RoutingConfig::default());
    let id = &acct("a").id;
    let initial = r.cycle_share_generation();
    assert_ne!(initial, 0);
    r.record_key_usage(id, "rin", 1., t0());
    r.observe_plan(id, "plus");
    assert_eq!(r.cycle_share_generation(), initial);

    let quota = cycle(10.);
    r.observe_quota(id, &quota, t0());
    let observed = r.cycle_share_generation();
    assert!(observed > initial);
    r.observe_quota(id, &quota, t0());
    r.observe_quota(id, &cycle(30.), t0() - Duration::from_secs(1));
    r.record_key_usage(id, "rin", 0., t0());
    assert_eq!(r.cycle_share_generation(), observed);

    r.record_key_usage(id, "rin", 1., t0());
    let recorded = r.cycle_share_generation();
    assert!(recorded > observed);

    let req = RouteRequest {
        attempt_at: Some(t0()),
        ..rq("m")
    };
    let success = Outcome::Success {
        quota: Some(cycle(12.)),
    };
    r.report(&req, id, &success);
    let reported = r.cycle_share_generation();
    assert!(reported > recorded);
    r.report(&req, id, &success);
    assert_eq!(r.cycle_share_generation(), reported);

    r.observe_plan(id, "pro");
    let changed_plan = r.cycle_share_generation();
    assert!(changed_plan > reported);

    let reset_at = t0() + Duration::from_secs(1);
    r.reset_account_quota(id, reset_at);
    let reset = r.cycle_share_generation();
    assert!(reset > changed_plan);
    r.reset_account_quota(id, reset_at);
    assert_eq!(r.cycle_share_generation(), reset);

    let restored = r.cycle_share_baselines().remove(id).unwrap();
    r.forget_account(id);
    let removed = r.cycle_share_generation();
    assert!(removed > reset);
    r.forget_account(id);
    assert_eq!(r.cycle_share_generation(), removed);

    r.hydrate_cycle_share(
        id,
        CycleShareHydration {
            baseline: restored.clone(),
            ..Default::default()
        },
    );
    let hydrated = r.cycle_share_generation();
    assert!(hydrated > removed);
    r.hydrate_cycle_share(
        id,
        CycleShareHydration {
            baseline: restored,
            ..Default::default()
        },
    );
    assert_eq!(r.cycle_share_generation(), hydrated);
}

#[test]
fn cycle_share_exact_boundary_fresh_and_partial_then_expired() {
    let accounts = [acct("a")];
    let id = &accounts[0].id;
    let req = limited("rin", 50);
    for (base, cap) in [(0., 50.), (20., 60.)] {
        let (r, clk) = router(RoutingConfig::default());
        r.observe_quota(id, &cycle(base), t0());
        r.record_key_usage(id, "rin", 10., t0());
        r.observe_quota(id, &cycle(cap - 0.1), t0());
        assert_eq!(pick(&r, &req, &accounts), "a");
        r.record_key_usage(id, "rin", 1., t0());
        r.observe_quota(id, &cycle(cap), t0());
        let snap = r.cycle_share_snapshot(id).unwrap();
        assert_eq!(snap.baseline_used_pct, base);
        assert_eq!(snap.distributable_pct, 100. - base);
        assert_eq!(snap.keys[0].used_pct, cap - base);
        assert_eq!(snap.keys[0].credits, 11.);
        assert_eq!(
            r.select(&req, &accounts),
            Err(RouteError::KeyQuotaShareExhausted)
        );
        assert_eq!(pick(&r, &rq_s("m", "illya"), &accounts), "a");
        clk.advance(Duration::from_secs(3600));
        assert!(r.cycle_share_snapshot(id).is_none());
        assert_eq!(pick(&r, &req, &accounts), "a");
        let mut new = cycle(2.);
        new.primary.as_mut().unwrap().resets_at = Some(t0() + Duration::from_secs(3660));
        r.observe_quota(id, &new, (r.clock)());
        let snap = r.cycle_share_snapshot(id).unwrap();
        assert_eq!(snap.baseline_used_pct, 0.);
        assert!(snap.keys.is_empty());
        r.record_key_usage(id, "rin", 3., (r.clock)());
        assert_eq!(r.cycle_share_snapshot(id).unwrap().keys[0].credits, 3.);
    }
}

#[test]
fn unlimited_contributes_weight_but_only_unlimited_can_spend_credits() {
    let (r, _) = router(RoutingConfig::default());
    let accounts = [acct("a")];
    let id = &accounts[0].id;
    r.observe_quota(id, &cycle(0.), t0());
    r.record_key_usage(id, "illya", 12000., t0());
    r.observe_quota(id, &cycle(60.), t0());
    assert_eq!(pick(&r, &limited("rin", 50), &accounts), "a");
    r.record_key_usage(id, "rin", 8000., t0());
    r.observe_quota(id, &cycle(99.9), t0());
    assert_eq!(pick(&r, &limited("rin", 50), &accounts), "a");
    r.observe_quota(id, &cycle(100.), t0());
    assert_eq!(
        r.select(&limited("rin", 100), &accounts),
        Err(RouteError::KeyQuotaShareExhausted)
    );
    assert_eq!(pick(&r, &rq("m"), &accounts), "a");
    assert!(r.cooling_until(id).is_none());
}

#[test]
fn weighted_keys_are_independent_and_survive_hydration() {
    let (r, _) = router(RoutingConfig::default());
    let id = &"a".to_owned();
    r.observe_quota(id, &cycle(20.), t0());
    r.record_key_usage(id, "rin", 2000., t0());
    r.record_key_usage(id, "rin", 1000., t0());
    r.record_key_usage(id, "illya", 1000., t0());
    for invalid in [-1., 0., f64::NAN, f64::INFINITY] {
        r.record_key_usage(id, "bad", invalid, t0());
    }
    let live = r.cycle_share_snapshot(id).unwrap();
    assert_eq!(live.keys.len(), 2);
    assert_eq!((live.keys[0].used_pct, live.keys[0].credits), (0., 1000.));
    assert_eq!((live.keys[1].used_pct, live.keys[1].credits), (0., 3000.));
    r.observe_quota(id, &cycle(60.), t0());
    let snap = r.cycle_share_snapshot(id).unwrap();
    assert_eq!(snap.keys.len(), 2);
    assert_eq!(snap.keys[0].used_pct, 10.);
    assert_eq!(snap.keys[1].weight_share, 0.75);
    assert_eq!(snap.keys[1].used_pct, 30.);
    assert_eq!((snap.keys[0].credits, snap.keys[1].credits), (1000., 3000.));
    let (restored, _) = router(RoutingConfig::default());
    restored.hydrate_cycle_share(
        id,
        CycleShareHydration {
            baseline: r.cycle_share_baselines().remove(id).unwrap(),
            quota: Some((cycle(60.), t0())),
            ..Default::default()
        },
    );
    assert_eq!(restored.cycle_share_snapshot(id), Some(snap));
    assert!(!restored.key_share_exhausted(&limited("rin", 40), id));
    assert!(restored.key_share_exhausted(&limited("rin", 30), id));
    assert!(!restored.key_share_exhausted(&limited("illya", 30), id));
    restored.record_key_usage(id, "bot2", 4000., t0());
    restored.observe_quota(id, &cycle(80.), t0());
    let snap = restored.cycle_share_snapshot(id).unwrap();
    assert_eq!(snap.keys[0].used_pct, 20.);
    assert_eq!(snap.keys[1].used_pct, 10.);
    assert_eq!(snap.keys[2].used_pct, 30.);
    assert!(!restored.key_share_exhausted(&limited("bot2", 30), id));
    assert!(restored.key_share_exhausted(&limited("rin", 30), id));
    assert!(!restored.key_share_exhausted(&limited("rin", 40), id));
}

#[test]
fn card_reset_keeps_post_reset_weights_and_rejects_stale_reports() {
    let (r, clk) = router(RoutingConfig::default());
    let id = &"a".to_owned();
    burn(&r, id, 70.);
    let limit = Outcome::RateLimited {
        retry_after: None,
        usage_limit: true,
        quota: Some(cycle(70.)),
    };
    let mut req = limited("rin", 50);
    req.attempt_at = Some(t0());
    r.report(&req, id, &limit);
    r.report(
        &rq("other"),
        id,
        &Outcome::ModelUnsupported { retry_after: None },
    );
    clk.advance(Duration::from_secs(1));
    let at = (r.clock)();
    r.reset_account_quota(id, at);
    assert!(r.cycle_share_baselines()[id].fresh_reset);
    r.report(&req, id, &limit);
    r.observe_quota(id, &cycle(70.), t0());
    r.record_key_usage(id, "late", 90., t0());
    assert!(r.quota_snapshot(id).is_none());
    assert!(r.cycle_share_snapshot(id).is_none());
    assert!(r.model_cooling_until(id, "m").is_none());
    assert!(r.model_cooling_until(id, "other").is_some());
    assert_eq!(pick(&r, &req, &[acct(id)]), "a");
    r.record_key_usage(id, "rin", 10., at);
    clk.advance(Duration::from_secs(1));
    r.observe_quota(id, &cycle(2.), (r.clock)());
    req.attempt_at = Some(at);
    r.report(&req, id, &limit);
    let snap = r.cycle_share_snapshot(id).unwrap();
    assert_eq!((snap.baseline_used_pct, snap.current_used_pct), (0., 2.));
    assert_eq!(snap.baseline_started_ms, ms(at));
    assert_eq!(snap.keys.len(), 1);
    assert_eq!(snap.keys[0].used_pct, 2.);
    assert!(r.model_cooling_until(id, "m").is_none());
}

#[test]
fn later_old_window_does_not_charge_or_restart_cycle_share() {
    let (r, _) = router(RoutingConfig::default());
    let id = &"a".to_owned();
    let at = |n| t0() + Duration::from_secs(n);
    let r2 = at(3600);
    let mut old = cycle(61.);
    old.primary.as_mut().unwrap().resets_at = Some(at(1800));
    r.observe_quota(id, &cycle(0.), at(0));
    r.record_key_usage(id, "k1", 1., at(0));
    r.observe_quota(id, &cycle(2.), at(1));
    assert_eq!(r.cycle_share_baselines()[id].settled_pct["k1"], 2.);
    r.record_key_usage(id, "k1", 1., at(1));
    r.observe_quota(id, &old, at(2));
    let b = &r.cycle_share_baselines()[id];
    assert_eq!(
        (b.resets_at_ms, b.high_water_pct, b.settled_pct["k1"]),
        (ms(r2), 2., 2.)
    );
    assert!(!r.key_share_exhausted(&limited("k1", 50), id));
    r.observe_quota(id, &cycle(3.), at(3));
    assert_eq!(r.cycle_share_baselines()[id].settled_pct["k1"], 3.);

    let window = old.primary.as_mut().unwrap();
    window.window_minutes = Some(43200);
    window.used_percent = 0.;
    r.observe_quota(id, &old, at(4));
    let b = &r.cycle_share_baselines()[id];
    assert_eq!(b.window_minutes, 43200);
    assert!(b.settled_pct.is_empty());
}

#[test]
fn cycle_rollover_early_reset_and_plan_change() {
    let id = &"a".to_owned();
    for (pct, shift) in [(72., 121), (0., 0), (4., 0)] {
        let (r, _) = router(RoutingConfig::default());
        burn(&r, id, 70.);
        let at = t0() + Duration::from_secs(1);
        let mut q = cycle(pct);
        q.plan = Some("plus".into());
        q.primary.as_mut().unwrap().resets_at = Some(t0() + Duration::from_secs(3600 + shift));
        r.observe_quota(id, &q, at);
        r.observe_quota(id, &cycle(70.), t0());
        r.record_key_usage(id, "late", 100., t0());
        let snap = r.cycle_share_snapshot(id).unwrap();
        assert_eq!(snap.baseline_used_pct, 0.);
        assert_eq!(snap.current_used_pct, pct);
        assert!(snap.keys.is_empty());
        r.observe_quota(
            id,
            &QuotaSnapshot {
                plan: Some("free".into()),
                ..Default::default()
            },
            at,
        );
        assert!(r.cycle_share_baselines().is_empty());
        assert!(r.quota_snapshot(id).is_none());
    }
}

#[test]
fn share_mixed_pool_model_and_wait_precedence() {
    let accounts = [acct_p("pro", 10), acct("free")];
    let [pro, free] = &accounts;
    let req = limited("rin", 50);
    let (r, _) = router(RoutingConfig::default());
    burn(&r, &pro.id, 70.);
    assert_eq!(pick(&r, &req, &accounts), "free");
    r.report(
        &req,
        &free.id,
        &Outcome::ModelUnsupported { retry_after: None },
    );
    assert_eq!(
        r.select(&req, &accounts),
        Err(RouteError::KeyQuotaShareExhausted)
    );
    r.clear_cooldown(&free.id);
    let cool = |account: &Account, secs| {
        r.report(
            &req,
            &account.id,
            &Outcome::NotFound {
                retry_after: None,
                cooldown: Duration::from_secs(secs),
            },
        )
    };
    cool(pro, 1);
    cool(free, 5);
    assert_eq!(
        r.select(&req, &accounts),
        Err(RouteError::AllCoolingDown {
            retry_after: Duration::from_secs(5),
            quota: false,
            reason: ErrKind::NotFound
        })
    );
    burn(&r, &free.id, 50.);
    assert_eq!(
        r.select(&req, &accounts),
        Err(RouteError::KeyQuotaShareExhausted)
    );
}

#[test]
fn share_rebinds_without_bypassing_parent_limit_or_moving_other_sessions() {
    let (r, _) = router(aff(RebindOn::Quota, true));
    let accounts = [acct_p("a", 5), acct("b")];
    let req = limited("rin", 50);
    let other = rq_s("m", "illya");
    assert_eq!(pick(&r, &req, &accounts), "a");
    assert_eq!(pick(&r, &other, &accounts), "a");
    burn(&r, &accounts[0].id, 50.);
    for is_fork in [false, true] {
        let mut child = limited("rin", 50);
        child.session = SessionInfo {
            key: Some(format!("child-{is_fork}")),
            parent_key: Some("rin".into()),
            is_fork,
            is_subagent: !is_fork,
        };
        assert_eq!(pick(&r, &child, &accounts), "b");
    }
    assert_eq!(pick(&r, &req, &accounts), "b");
    r.reset_account_quota(&accounts[0].id, t0());
    assert_eq!(pick(&r, &req, &accounts), "b");
    assert_eq!(pick(&r, &other, &accounts), "a");
}

#[test]
fn share_filters_both_other_account_queries() {
    let (r, _) = router(RoutingConfig::default());
    let accounts = [acct("a"), acct("b")];
    let id = &accounts[0].id;
    burn(&r, id, 100.);
    burn(&r, &accounts[1].id, 60.);
    r.content_ok(&accounts[1].id, "m");
    for (req, expected) in [(limited("rin", 50), false), (rq("m"), true)] {
        assert_eq!(r.usable_other(&req, id, &accounts), expected);
        assert_eq!(r.prefer_other(&req, id, &accounts), expected);
        assert_eq!(r.has_usable_supporter(&req, id, &accounts), expected);
        assert_eq!(r.has_eligible_supporter(&req, id, &accounts), expected);
    }
}

#[test]
fn pending_reset_hydration_does_not_restore_the_old_window() {
    let id = &"a".to_owned();
    let (r, _) = router(RoutingConfig::default());
    let at = t0() + Duration::from_secs(5);
    r.reset_account_quota(id, at);
    let encoded = serde_json::to_string(&r.cycle_share_baselines()).unwrap();
    let mut baselines: BTreeMap<AccountId, CycleShareBaseline> =
        serde_json::from_str(&encoded).unwrap();
    let (restored, _) = router(RoutingConfig::default());
    restored.hydrate_cycle_share(
        id,
        CycleShareHydration {
            baseline: baselines.remove(id).unwrap(),
            quota: Some((cycle(100.), t0())),
            key_weights: BTreeMap::from([("rin".into(), 200.)]),
            ..Default::default()
        },
    );
    assert!(restored.cycle_share_snapshot(id).is_none());
    assert!(!restored.key_share_exhausted(&limited("rin", 50), id));
    restored.observe_quota(id, &cycle(2.), at);
    let snap = restored.cycle_share_snapshot(id).unwrap();
    assert_eq!(snap.baseline_used_pct, 0.);
    assert_eq!(snap.keys[0].used_pct, 2.);
    assert!(!restored.cycle_share_baselines()[id].fresh_reset);
}

#[test]
fn model_unsupported_does_not_cool_the_account() {
    let (r, _) = router(RoutingConfig::default());
    let id = "free".to_string();
    r.report(
        &rq("gpt-6.3-astra"),
        &id,
        &Outcome::ModelUnsupported { retry_after: None },
    );
    assert_eq!(r.cooling_until(&id), None);
    assert_eq!(r.cooling_reason(&id), None);
    assert!(r.model_cooling_until(&id, "gpt-6.3-astra").is_some());
}

#[test]
fn exhausted_share_stays_settled_while_another_key_accumulates_weight() {
    let (r, _) = router(RoutingConfig::default());
    let id = &"a".to_owned();
    let req = limited("rin", 50);
    r.observe_quota(id, &cycle(4.), t0());
    r.record_key_usage(id, "rin", 1., t0());
    r.observe_quota(id, &cycle(52.), t0());
    assert!(r.key_share_exhausted(&req, id));
    for pct in [52., 51., 53.] {
        r.record_key_usage(id, "illya", 10., t0());
        r.observe_quota(id, &cycle(pct), t0());
        assert!(r.key_share_exhausted(&req, id));
        assert!(!r.key_share_exhausted(&limited("illya", 50), id));
    }
    let snap = r.cycle_share_snapshot(id).unwrap();
    assert_eq!(snap.keys[0].used_pct, 1.);
    assert_eq!(snap.keys[1].used_pct, 48.);
}

#[test]
fn pending_sync_keeps_completion_weight_for_the_next_prelude() {
    let (r, _) = router(RoutingConfig::default());
    let id = &"a".to_owned();
    let at = |n| t0() + Duration::from_millis(n);
    r.observe_quota(id, &cycle(0.), at(0));
    r.observe_quota(id, &cycle(1.), at(1)); // External usage sync.
    r.record_key_usage(id, "rin", 100., at(2));
    assert_eq!(r.cycle_share_snapshot(id).unwrap().keys[0].used_pct, 0.);
    assert_eq!(r.cycle_share_baselines()[id].pending_pct, 0.);
    r.observe_quota(id, &cycle(4.), at(3)); // R2 sees R1's work.
    assert_eq!(r.cycle_share_snapshot(id).unwrap().keys[0].used_pct, 3.);
    r.record_key_usage(id, "illya", 1., at(3));
    r.observe_quota(id, &cycle(5.), at(4));
    assert_eq!(
        r.cycle_share_baselines()[id].settled_pct,
        [("rin".into(), 3.), ("illya".into(), 1.)].into()
    );
    assert_eq!(
        json!(r.cycle_share_snapshot(id).unwrap())["unattributed_pct"],
        1.
    );
}

#[test]
fn cycle_share_rollover_does_not_charge_the_first_request() {
    let (r, clock) = router(RoutingConfig::default());
    let accounts = [acct("a")];
    let id = &accounts[0].id;
    burn(&r, id, 68.);
    clock.advance(Duration::from_secs(3600));
    let mut next = cycle(7.);
    next.primary.as_mut().unwrap().resets_at = Some((r.clock)() + Duration::from_secs(604800));
    r.observe_quota(id, &next, (r.clock)());
    clock.advance(Duration::from_millis(1));
    r.record_key_usage(id, "rin", 1., (r.clock)());
    let share = r.cycle_share_snapshot(id).unwrap();
    assert_eq!(share.baseline_used_pct, 0.);
    assert_eq!(share.current_used_pct, 7.);
    assert_eq!(share.keys[0].credits, 1.);
    assert_eq!(share.keys[0].used_pct, 0.);
    assert_eq!(json!(share)["unattributed_pct"], 7.);
    assert_eq!(pick(&r, &limited("rin", 7), &accounts), "a");
}

#[test]
fn cycle_share_eight_idle_ticks_do_not_exhaust_the_next_key() {
    let (r, _) = router(RoutingConfig::default());
    let accounts = [acct("a")];
    let id = &accounts[0].id;
    burn(&r, id, 42.);
    for n in 1..=8 {
        r.observe_quota(id, &cycle(42. + n as f64), t0() + Duration::from_millis(n));
    }
    r.record_key_usage(id, "rin", 1., t0() + Duration::from_millis(9));
    let share = r.cycle_share_snapshot(id).unwrap();
    assert_eq!(share.current_used_pct, 50.);
    assert_eq!(share.keys[0].used_pct, 42.);
    assert_eq!(json!(share)["unattributed_pct"], 8.);
    assert_eq!(pick(&r, &limited("rin", 50), &accounts), "a");
}

fn dense_local_cycle(weights: impl IntoIterator<Item = f64>) -> CpaRouter {
    let (r, clock) = router(RoutingConfig::default());
    let id = &"a".to_owned();
    r.observe_quota(id, &cycle(0.), t0());
    for (i, weight) in weights.into_iter().enumerate() {
        clock.advance(Duration::from_millis(1));
        r.record_key_usage(id, "rin", weight, (r.clock)());
        clock.advance(Duration::from_millis(1));
        r.observe_quota(id, &cycle((i + 1) as f64), (r.clock)());
    }
    r
}

#[test]
fn cycle_share_mixed_burst_preserves_local_weight_without_charging_the_whole_delta() {
    // The last 20 steps contain only 600 local credits (about 3.3 points).
    // Charging all 20 would take rin exactly to the 50% wall.
    let burst = [10., 20., 30., 40., 50.].into_iter().cycle().take(20);
    let r = dense_local_cycle([180.; 30].into_iter().chain(burst));
    let accounts = [acct("a")];
    let id = &accounts[0].id;
    let share = r.cycle_share_snapshot(id).unwrap();
    let used = share.keys[0].used_pct;
    assert_eq!(share.keys[0].credits, 6000.);
    assert_eq!(share.current_used_pct, 50.);
    assert!(used > 30. && used < 35., "{share:?}");
    let external = json!(share)["unattributed_pct"].as_f64().unwrap();
    assert!(
        external > 15. && (used + external - 50.).abs() < 1e-9,
        "{share:?}"
    );
    assert_eq!(pick(&r, &limited("rin", 50), &accounts), "a");
}

#[test]
fn cycle_share_local_rounding_drift_and_isolated_cost_never_relax_the_cap() {
    let check = |weights: Vec<f64>, pct: u8| {
        let r = dense_local_cycle(weights);
        let id = &"a".to_owned();
        let share = r.cycle_share_snapshot(id).unwrap();
        assert_eq!(share.current_used_pct, f64::from(pct));
        assert_eq!(share.keys[0].used_pct, f64::from(pct), "{share:?}");
        assert!(r.key_share_exhausted(&limited("rin", pct), id), "{share:?}");
    };
    check([268.2, 91.8].repeat(33), 66);
    check([vec![180.; 10], [91.8, 268.2].repeat(33)].concat(), 76);
    check([vec![10.; 65], vec![14.; 15]].concat(), 80);
    let mut isolated = vec![1.; 100];
    isolated[49] = 51.;
    check(isolated, 100);
}

#[test]
fn quota_before_completion_settles_once_to_next_valid_key() {
    let (r, _) = router(RoutingConfig::default());
    let id = &"a".to_owned();
    r.observe_quota(id, &cycle(0.), t0());
    r.observe_quota_for_attempt(id, &cycle(60.), t0(), Some(1));
    r.record_key_usage_with_id(id, "bad", 0., t0(), Some(1));
    r.record_key_usage_with_id(id, "rin", 50., t0(), Some(1));
    assert_eq!(r.cycle_share_baselines()[id].settled_pct["rin"], 60.);
    assert!(r.key_share_exhausted(&limited("rin", 50), id));
    r.record_key_usage(id, "illya", 50., t0());
    assert!(r.key_share_exhausted(&limited("rin", 50), id));
    r.observe_quota(id, &cycle(61.), t0());
    let snap = r.cycle_share_snapshot(id).unwrap();
    assert_eq!(snap.keys[0].used_pct, 0.5);
    assert_eq!(snap.keys[1].used_pct, 60.5);
}

#[test]
fn pending_quota_ignores_same_ms_and_earlier_inflight_completions() {
    let id = &"a".to_owned();
    for (other, owner, delay) in [(1, 2, 0), (-1, -2, 1)] {
        let (r, _) = router(RoutingConfig::default());
        let at = t0() + Duration::from_millis(delay);
        r.observe_quota(id, &cycle(20.), t0());
        r.observe_quota_for_attempt(id, &cycle(22.), at, Some(owner));
        r.observe_quota_for_attempt(id, &cycle(28.), at, Some(owner));
        r.record_key_usage_with_id(id, "other", 10., t0(), Some(other));
        let pending = &r.cycle_share_baselines()[id];
        assert_eq!(pending.settled_pct["other"], 0.);
        assert_eq!(pending.pending_attempt_id, Some(owner));
        assert_eq!(pending.pending_pct, 8.);
        assert_eq!(r.cycle_share_snapshot(id).unwrap().unattributed_pct, 0.);
        r.record_key_usage_with_id(id, "owner", 20., at, Some(owner));
        let settled = &r.cycle_share_baselines()[id];
        assert_eq!(settled.settled_pct["owner"], 8.);
        assert_eq!(settled.pending_attempt_id, None);
        assert_eq!(settled.interval_weights.len(), 2);
    }
}

#[test]
fn pending_quota_is_replaced_by_another_attempt_or_a_refresh() {
    let (r, _) = router(RoutingConfig::default());
    let id = &"a".to_owned();
    r.observe_quota(id, &cycle(10.), t0());
    r.observe_quota_for_attempt(id, &cycle(12.), t0(), Some(1));
    r.observe_quota_for_attempt(id, &cycle(15.), t0(), Some(2));
    let pending = &r.cycle_share_baselines()[id];
    assert_eq!(
        (pending.pending_attempt_id, pending.pending_pct),
        (Some(2), 3.)
    );
    assert_eq!(r.cycle_share_snapshot(id).unwrap().unattributed_pct, 2.);
    r.observe_quota(id, &cycle(16.), t0());
    r.record_key_usage_with_id(id, "owner", 5., t0(), Some(2));
    let snap = r.cycle_share_snapshot(id).unwrap();
    assert_eq!(snap.unattributed_pct, 6.);
    assert_eq!(snap.keys[0].used_pct, 0.);
}

#[test]
fn unpriced_weights_neither_teach_nor_apply_a_cycle_slope() {
    let r = dense_local_cycle([12.; 5]);
    let id = &"a".to_owned();
    let at = (r.clock)();
    // Five points at 12 credits each establish a lower rate of 10.
    assert_eq!(r.cycle_share_baselines()[id].ref_slope, Some(10.));
    r.record_key_usage_priced(id, "rin", 6., at, Some(1), false);
    assert!(!r.cycle_share_baselines()[id].iw_all_priced);
    r.observe_quota(id, &cycle(6.), at);
    let b = &r.cycle_share_baselines()[id];
    assert_eq!(b.settled_pct["rin"], 6.);
    assert!(b.iw_all_priced && b.recent_clean_steps.is_empty());
    r.observe_quota_for_attempt(id, &cycle(8.), at, Some(2));
    r.record_key_usage_priced(id, "rin", 6., at, Some(2), false);
    let b = &r.cycle_share_baselines()[id];
    assert_eq!(b.settled_pct["rin"], 8.);
    assert_eq!(b.interval_weights["rin"], 6.);
    assert!(!b.iw_all_priced);
    assert_eq!(r.cycle_share_snapshot(id).unwrap().unattributed_pct, 0.);
}

#[test]
fn rate_limited_response_never_reserves_quota_for_a_completion() {
    let (r, _) = router(RoutingConfig::default());
    let id = &"a".to_owned();
    r.observe_quota(id, &cycle(20.), t0());
    r.report(
        &RouteRequest {
            attempt_at: Some(t0()),
            usage_request_id: Some(7),
            ..Default::default()
        },
        id,
        &Outcome::RateLimited {
            retry_after: None,
            usage_limit: true,
            quota: Some(cycle(60.)),
        },
    );
    let b = &r.cycle_share_baselines()[id];
    assert_eq!((b.pending_attempt_id, b.pending_pct), (None, 0.));
    assert_eq!(r.cycle_share_snapshot(id).unwrap().unattributed_pct, 40.);
}

#[test]
fn three_stable_three_point_steps_teach_the_cycle_rate() {
    let (r, _) = router(RoutingConfig::default());
    let id = &"a".to_owned();
    r.observe_quota(id, &cycle(0.), t0());
    for step in 1..=6 {
        r.record_key_usage(id, "rin", 540., t0());
        r.observe_quota(id, &cycle(f64::from(step * 3)), t0());
        let b = &r.cycle_share_baselines()[id];
        assert_eq!(b.ref_slope, (step >= 3).then_some(162.));
        assert!(b.recent_clean_steps.len() <= 2);
    }
    r.record_key_usage(id, "rin", 1., t0());
    r.observe_quota(id, &cycle(21.), t0());
    let share = r.cycle_share_snapshot(id).unwrap();
    assert!((share.keys[0].used_pct - (19. + 1. / 162.)).abs() < 1e-9);
    assert!((share.unattributed_pct - (2. - 1. / 162.)).abs() < 1e-9);
}

#[test]
fn unassigned_growth_and_superseded_pending_clear_rounding_credit() {
    for old in [None, Some(1)] {
        let r = dense_local_cycle([18.; 10]);
        let id = &"a".to_owned();
        let at = (r.clock)();
        assert_eq!(r.cycle_share_baselines()[id].carry_pct, 1.);
        r.observe_quota_for_attempt(id, &cycle(11.), at, old);
        r.observe_quota_for_attempt(id, &cycle(12.), at, Some(2));
        let b = &r.cycle_share_baselines()[id];
        assert_eq!(b.carry_pct, 0.);
        assert!(b.recent_clean_steps.is_empty());
        assert_eq!(r.cycle_share_snapshot(id).unwrap().unattributed_pct, 1.);
    }
}

#[test]
fn abandoning_a_replay_only_releases_its_own_reservation() {
    let r = dense_local_cycle([18.; 10]);
    let id = &"a".to_owned();
    let at = (r.clock)();
    r.observe_quota_for_attempt(id, &cycle(12.), at, Some(2));
    let generation = r.cycle_share_generation();
    r.abandon_quota_attempt(id, 1);
    assert_eq!(r.cycle_share_generation(), generation);
    let before = &r.cycle_share_baselines()[id];
    assert_eq!((before.pending_pct, before.carry_pct), (2., 1.));
    r.abandon_quota_attempt(id, 2);
    assert!(r.cycle_share_generation() > generation);
    let after = &r.cycle_share_baselines()[id];
    assert_eq!((after.pending_pct, after.carry_pct), (0., 0.));
    assert!(after.recent_clean_steps.is_empty());
    assert_eq!(r.cycle_share_snapshot(id).unwrap().unattributed_pct, 2.);
    // The retry can still claim its own quota under the same persisted row ID.
    r.observe_quota_for_attempt(id, &cycle(13.), at, Some(2));
    r.record_key_usage_with_id(id, "rin", 18., at, Some(2));
    let snap = r.cycle_share_snapshot(id).unwrap();
    assert_eq!((snap.keys[0].used_pct, snap.unattributed_pct), (11., 2.));
}

#[test]
fn priced_pending_uses_the_reference_once_and_keeps_all_credits() {
    let r = dense_local_cycle([12.; 5]);
    let id = &"a".to_owned();
    let at = (r.clock)();
    r.record_key_usage(id, "rin", 60., at);
    r.observe_quota(id, &cycle(10.), at);
    assert_eq!(r.cycle_share_baselines()[id].carry_pct, 1.);
    r.observe_quota_for_attempt(id, &cycle(12.), at, Some(7));
    r.record_key_usage_with_id(id, "rin", 5., at, Some(7));
    let b = &r.cycle_share_baselines()[id];
    assert_eq!(b.settled_pct["rin"], 11.5);
    assert_eq!(b.key_credits["rin"], 125.);
    assert!(b.interval_weights.is_empty());
    assert_eq!(b.recent_clean_steps, [(2., 5.)]);
    assert_eq!((b.pending_pct, b.carry_pct), (0., 0.));
    assert_eq!(r.cycle_share_snapshot(id).unwrap().unattributed_pct, 0.5);
}

#[test]
fn legacy_v2_pending_without_an_attempt_is_unattributed_on_restore() {
    let (r, _) = router(RoutingConfig::default());
    let id = &"a".to_owned();
    let baseline: CycleShareBaseline = serde_json::from_value(json!({
        "window_minutes": 10080, "resets_at_ms": ms(t0()) + 3_600_000,
        "baseline_used_pct": 20., "baseline_started_ms": ms(t0()), "fresh_reset": false,
        "high_water_pct": 40., "settled_pct": {"rin": 12.}, "pending_pct": 8.,
        "checkpoint_at_ms": ms(t0()), "checkpoint_usage_count": 1,
        "checkpoint_usage_ids": [1]
    }))
    .unwrap();
    assert!(baseline.iw_all_priced);
    r.hydrate_cycle_share(
        id,
        CycleShareHydration {
            baseline,
            quota: Some((cycle(40.), t0())),
            ..Default::default()
        },
    );
    let b = &r.cycle_share_baselines()[id];
    assert_eq!((b.pending_pct, b.pending_attempt_id), (0., None));
    assert_eq!(b.checkpoint_usage_ids, [1]);
    r.record_key_usage(id, "rin", 1., t0());
    let snap = r.cycle_share_snapshot(id).unwrap();
    assert_eq!(snap.keys[0].used_pct, 12.);
    assert_eq!(snap.unattributed_pct, 8.);
}

#[test]
fn cycle_reference_survives_a_checkpoint_but_not_a_rollover() {
    let r = dense_local_cycle([14.; 10]);
    let id = &"a".to_owned();
    let at = (r.clock)();
    r.record_key_usage_priced(id, "rin", 6., at, Some(1), false);
    let b = &r.cycle_share_baselines()[id];
    assert_eq!(b.recent_clean_steps.len(), 5);
    assert_eq!(b.carry_pct, 1.);
    assert!(b.ref_slope.is_some() && !b.iw_all_priced);

    let (restored, _) = router(RoutingConfig::default());
    restored.hydrate_cycle_share(
        id,
        CycleShareHydration {
            baseline: serde_json::from_value(json!(b)).unwrap(),
            quota: Some((cycle(10.), at)),
            ..Default::default()
        },
    );
    assert_eq!(&restored.cycle_share_baselines()[id], b);
    restored.observe_quota(id, &cycle(13.), at);
    assert_eq!(
        restored.cycle_share_snapshot(id).unwrap().keys[0].used_pct,
        13.
    );

    let mut next = cycle(7.);
    next.primary.as_mut().unwrap().resets_at = Some(at + Duration::from_secs(604800));
    restored.observe_quota_for_attempt(id, &next, at, Some(2));
    let b = &restored.cycle_share_baselines()[id];
    assert_eq!((b.ref_slope, b.carry_pct), (None, 0.));
    assert!(b.recent_clean_steps.is_empty() && b.iw_all_priced);
    assert_eq!((b.pending_attempt_id, b.pending_pct), (Some(2), 7.));
    restored.record_key_usage_with_id(id, "rin", 1., at, Some(2));
    let snap = restored.cycle_share_snapshot(id).unwrap();
    assert_eq!((snap.keys[0].used_pct, snap.keys[0].credits), (7., 1.));
    assert_eq!(snap.unattributed_pct, 0.);
}

#[test]
fn seven_percent_budget_is_exhausted_at_exactly_seven_points() {
    let (r, _) = router(RoutingConfig::default());
    let id = &"a".to_owned();
    burn(&r, id, 7.);
    assert!(r.key_share_exhausted(&limited("rin", 7), id));
    assert!(!r.key_share_exhausted(&limited("rin", 8), id));
}

fn short_window(pct: f64) -> QuotaSnapshot {
    QuotaSnapshot {
        plan: Some("plus".into()),
        primary: Some(ciallopa_core::QuotaWindow {
            used_percent: pct,
            window_minutes: Some(300),
            resets_at: Some(t0() + Duration::from_secs(60)),
        }),
        ..Default::default()
    }
}

#[test]
fn full_short_window_blocks_only_capped_keys_until_expiry() {
    let (r, clk) = router(aff(RebindOn::Quota, true));
    let accounts = [acct_p("a", 5), acct("b")];
    let id = &accounts[0].id;
    assert_eq!(pick(&r, &limited("rin", 50), &accounts), "a");
    let mut quota = short_window(100.);
    quota.secondary = cycle(30.).primary;
    r.observe_quota(id, &quota, t0());
    assert!(r.has_full_window(id));
    for share in [50, 100] {
        let req = limited("rin", share);
        assert!(r.key_share_exhausted(&req, id));
        assert!(!r.usable_other(&req, &accounts[1].id, &accounts));
        assert_eq!(pick(&r, &req, &accounts), "b");
        assert_eq!(
            r.select(&req, &accounts[..1]),
            Err(RouteError::KeyQuotaShareExhausted)
        );
    }
    assert!(r.cooling_until(id).is_none());
    assert_eq!(pick(&r, &rq("m"), &accounts[..1]), "a");
    clk.advance(Duration::from_secs(60));
    assert!(!r.has_full_window(id));
    assert_eq!(pick(&r, &limited("rin", 50), &accounts[..1]), "a");
}

#[test]
fn partial_same_plan_quota_preserves_each_live_window_and_settled_share() {
    let (r, _) = router(RoutingConfig::default());
    let id = &"a".to_owned();
    let mut q = short_window(10.);
    q.secondary = cycle(0.).primary;
    r.observe_quota(id, &q, t0());
    r.record_key_usage(id, "rin", 1., t0());
    q.primary = None;
    q.secondary = cycle(60.).primary;
    r.observe_quota(id, &q, t0() + Duration::from_secs(1));
    assert_eq!(
        r.quota_snapshot(id).unwrap().primary,
        short_window(10.).primary
    );
    let before = r.cycle_share_snapshot(id).unwrap();
    r.observe_quota(id, &short_window(20.), t0() + Duration::from_secs(2));
    assert_eq!(r.cycle_share_snapshot(id), Some(before));
    assert!(r.key_share_exhausted(&limited("rin", 50), id));
    assert!(!r.key_share_exhausted(&limited("rin", 100), id));
    r.observe_plan(id, "pro");
    assert!(r.quota_snapshot(id).is_none());
    assert!(r.cycle_share_snapshot(id).is_none());
}

#[test]
fn handshake_prefers_recent_model_binding_over_empty_and_inherits_if_enabled() {
    let (r, _) = router(aff(RebindOn::Any, false));
    let accounts = [acct_p("plus", 5), acct_p("pro", 3)];
    let handshake = rq_s("", "s");
    assert_eq!(pick(&r, &handshake, &accounts), "plus");
    assert_eq!(pick(&r, &rq_s("sol", "s"), &accounts[1..]), "pro");
    assert!(!r
        .affinity_export()
        .iter()
        .any(|b| b.account == "plus" && b.aliases.contains(&"codex::s::".to_owned())));
    assert_eq!(pick(&r, &rq_s("luna", "s"), &accounts), "plus");
    r.report(
        &rq_s("sol", "s"),
        &accounts[1].id,
        &Outcome::Success { quota: None },
    );
    // Simulate a stale binding restored from a previous release.
    r.lock().cache.set("codex::s::", "plus", t0());
    let selected = r.select(&handshake, &accounts).unwrap();
    assert!(selected.from_binding);
    assert_eq!(selected.account, "pro");
    let mut child = rq_s("", "child");
    child.session.parent_key = Some("s".into());
    child.session.is_subagent = true;
    assert_eq!(pick(&r, &child, &accounts), "plus");
    child.session.is_subagent = false;
    child.session.is_fork = true;
    assert_eq!(pick(&r, &child, &accounts), "pro");
}

#[test]
fn handshake_hint_is_per_key_soft_and_preserves_priority() {
    let (r, clk) = router(aff(RebindOn::Any, true));
    let accounts = [acct_p("plus", 5), acct_p("pro", 3), acct_p("other", 1)];
    let request = |key: &str, model: &str, session: &str| RouteRequest {
        client_key_label: Some(key.into()),
        ..rq_s(model, session)
    };
    let turn = request("rin", "sol(high)", "first");
    let unsupported = Outcome::ModelUnsupported {
        retry_after: Some(Duration::from_secs(10)),
    };
    assert_eq!(pick(&r, &request("rin", "", "first"), &accounts), "plus");
    assert_eq!(pick(&r, &turn, &accounts[1..]), "pro");
    r.report(&turn, &accounts[0].id, &unsupported);
    assert_eq!(pick(&r, &request("rin", "", "new"), &accounts), "pro");
    assert_eq!(
        pick(&r, &request("illya", "luna", "second"), &accounts),
        "plus"
    );
    assert_eq!(
        pick(&r, &request("illya", "", "another"), &accounts),
        "plus"
    );
    for a in &accounts[1..] {
        r.report(&turn, &a.id, &unsupported);
    }
    assert_eq!(pick(&r, &request("rin", "", "fallback"), &accounts), "plus");
    clk.advance(Duration::from_secs(10));
    assert_eq!(pick(&r, &request("rin", "", "expired"), &accounts), "plus");
}

#[test]
fn hydrate_legacy_baseline_then_replay_each_interval_in_order() {
    let (r, _) = router(RoutingConfig::default());
    let id = &"a".to_owned();
    let baseline = serde_json::from_value(json!({
        "window_minutes": 10080,
        "resets_at_ms": ms(t0()) + 3_600_000,
        "baseline_used_pct": 20.,
        "baseline_started_ms": ms(t0()),
        "fresh_reset": false
    }))
    .unwrap();
    let at = t0() + Duration::from_millis(1);
    r.hydrate_cycle_share(
        id,
        CycleShareHydration {
            baseline,
            events: vec![
                CycleShareEvent::Quota {
                    quota: cycle(20.),
                    at: t0(),
                    attempt_id: None,
                },
                CycleShareEvent::Usage {
                    request_id: None,
                    label: "rin".into(),
                    weight: 3.,
                    priced: true,
                    sent_at: t0(),
                },
                CycleShareEvent::Quota {
                    quota: cycle(60.),
                    at,
                    attempt_id: None,
                },
                CycleShareEvent::Usage {
                    request_id: None,
                    label: "illya".into(),
                    weight: 1.,
                    priced: true,
                    sent_at: at,
                },
                CycleShareEvent::Quota {
                    quota: cycle(61.),
                    at: at + Duration::from_millis(1),
                    attempt_id: None,
                },
            ],
            ..Default::default()
        },
    );
    let snap = r.cycle_share_snapshot(id).unwrap();
    assert_eq!(snap.keys[0].used_pct, 1.);
    assert_eq!(snap.keys[1].used_pct, 40.);
    assert!(r.key_share_exhausted(&limited("rin", 50), id));
}

#[test]
fn checkpoint_between_headers_and_completion_accepts_same_attempt_once() {
    let (r, _) = router(RoutingConfig::default());
    let id = &"a".to_owned();
    let at = t0() + Duration::from_millis(1);
    r.observe_quota(id, &cycle(0.), t0());
    r.observe_quota_for_attempt(id, &cycle(60.), at, Some(1));
    let completion = || CycleShareEvent::Usage {
        request_id: Some(1),
        label: "rin".into(),
        weight: 50.,
        priced: true,
        sent_at: at,
    };
    let restore = |source: &CpaRouter, events| {
        let (restored, _) = router(RoutingConfig::default());
        let wire = serde_json::to_string(&source.cycle_share_baselines()[id]).unwrap();
        restored.hydrate_cycle_share(
            id,
            CycleShareHydration {
                baseline: serde_json::from_str(&wire).unwrap(),
                quota: Some((cycle(60.), at)),
                events,
                ..Default::default()
            },
        );
        restored
    };
    assert_eq!(r.cycle_share_baselines()[id].pending_pct, 60.);
    let settled = restore(&r, vec![completion()]);
    assert!(settled.key_share_exhausted(&limited("rin", 50), id));
    assert_eq!(
        settled.cycle_share_baselines()[id].settled_at_ms,
        Some(ms(at))
    );
    settled.record_key_usage(id, "illya", 10., at);
    let restored = restore(
        &settled,
        vec![
            completion(),
            CycleShareEvent::Usage {
                request_id: None,
                label: "illya".into(),
                weight: 10.,
                priced: true,
                sent_at: at,
            },
            CycleShareEvent::Usage {
                request_id: None,
                label: "other".into(),
                weight: 10.,
                priced: true,
                sent_at: at + Duration::from_millis(1),
            },
            CycleShareEvent::Quota {
                quota: cycle(62.),
                at: at + Duration::from_millis(2),
                attempt_id: None,
            },
        ],
    );
    let snap = restored.cycle_share_snapshot(id).unwrap();
    // The next two points are split 10:10:50 across both sides of the checkpoint.
    assert_eq!(snap.keys[0].used_pct, 2. / 7.);
    assert_eq!(snap.keys[1].used_pct, 2. / 7.);
    assert_eq!(snap.keys[2].used_pct, 60. + 10. / 7.);
    assert_eq!(snap.keys[0].credits, 10.);
    assert_eq!(snap.keys[1].credits, 10.);
    assert_eq!(snap.keys[2].credits, 50.);
}

#[test]
fn checkpoint_without_key_credits_keeps_settled_usage_and_starts_credits_at_zero() {
    let (r, _) = router(RoutingConfig::default());
    let id = &"a".to_owned();
    let baseline: CycleShareBaseline = serde_json::from_value(json!({
        "window_minutes": 10080,
        "resets_at_ms": ms(t0()) + 3_600_000,
        "baseline_used_pct": 0.,
        "baseline_started_ms": ms(t0()),
        "fresh_reset": false,
        "high_water_pct": 20.,
        "settled_pct": {"rin": 20.},
        "interval_weights": {"rin": 50.},
        "checkpoint_at_ms": ms(t0()),
        "checkpoint_usage_count": 1,
    }))
    .unwrap();
    assert!(baseline.key_credits.is_empty());
    r.hydrate_cycle_share(
        id,
        CycleShareHydration {
            baseline,
            quota: Some((cycle(20.), t0())),
            ..Default::default()
        },
    );
    let snap = r.cycle_share_snapshot(id).unwrap();
    assert_eq!((snap.keys[0].used_pct, snap.keys[0].credits), (20., 0.));
    r.record_key_usage(id, "rin", 5., t0());
    assert_eq!(r.cycle_share_snapshot(id).unwrap().keys[0].credits, 5.);

    let usage: ciallopa_core::CycleShareKeyUsage = serde_json::from_value(json!({
        "label": "rin", "weight_share": 1., "used_pct": 20.,
    }))
    .unwrap();
    assert_eq!(usage, snap.keys[0]);
}

#[test]
fn checkpoint_with_known_ids_accepts_remaining_same_ms_completion_once() {
    let (r, _) = router(RoutingConfig::default());
    let id = &"a".to_owned();
    r.observe_quota(id, &cycle(0.), t0());
    r.record_key_usage_with_id(id, "b", 50., t0(), Some(2));
    let (restored, _) = router(RoutingConfig::default());
    restored.hydrate_cycle_share(
        id,
        CycleShareHydration {
            baseline: r.cycle_share_baselines().remove(id).unwrap(),
            quota: Some((cycle(0.), t0())),
            // The loader already omitted the stored completion for B.
            events: vec![CycleShareEvent::Usage {
                request_id: Some(1),
                label: "a".into(),
                weight: 100.,
                priced: true,
                sent_at: t0(),
            }],
            ..Default::default()
        },
    );
    let checkpoint = &restored.cycle_share_baselines()[id];
    assert_eq!(checkpoint.checkpoint_usage_ids, [2, 1]);
    assert_eq!(checkpoint.checkpoint_usage_count, 2);
    restored.observe_quota(id, &cycle(3.), t0() + Duration::from_millis(1));
    let next = &restored.cycle_share_baselines()[id];
    assert!(next.checkpoint_usage_ids.is_empty());
    assert_eq!(
        next.settled_pct,
        [("a".into(), 2.), ("b".into(), 1.)].into()
    );
}

#[test]
fn short_only_update_cannot_displace_a_long_primary_cycle() {
    let (r, _) = router(RoutingConfig::default());
    let id = &"a".to_owned();
    burn(&r, id, 60.);
    r.observe_quota(id, &short_window(10.), t0() + Duration::from_secs(1));
    assert!(r.key_share_exhausted(&limited("rin", 50), id));
    assert_eq!(r.cycle_share_snapshot(id).unwrap().current_used_pct, 60.);
}

#[test]
fn successful_named_turn_without_a_new_dial_updates_empty_affinity() {
    let (r, _) = router(aff(RebindOn::Any, true));
    let accounts = [acct_p("plus", 5), acct_p("pro", 3)];
    let handshake = rq_s("", "session");
    assert_eq!(pick(&r, &handshake, &accounts), "plus");
    r.report(
        &rq_s("sol", "session"),
        &accounts[1].id,
        &Outcome::Success { quota: None },
    );
    assert_eq!(pick(&r, &handshake, &accounts), "pro");
}

#[test]
fn unchanged_or_corrected_quota_keeps_the_whole_open_interval() {
    let (r, _) = router(RoutingConfig::default());
    let id = &"a".to_owned();
    r.observe_quota(id, &cycle(20.), t0());
    r.record_key_usage(id, "rin", 3., t0());
    r.observe_quota(id, &cycle(20.), t0());
    r.observe_quota(id, &cycle(19.), t0());
    r.record_key_usage(id, "illya", 1., t0());
    r.observe_quota(id, &cycle(24.), t0());
    let snap = r.cycle_share_snapshot(id).unwrap();
    assert_eq!(snap.keys[0].used_pct, 1.);
    assert_eq!(snap.keys[1].used_pct, 3.);
}

#[test]
fn handshake_hint_from_unsupported_report_is_bounded_and_expires_with_cooldown() {
    let (r, clk) = router(cfg(Strategy::FillFirst));
    let accounts = [acct_p("plus", 5), acct_p("pro", 3)];
    let turn = limited("rin", 100);
    for i in 0..MAX_KEYS {
        let ephemeral = limited(&i.to_string(), 100);
        r.select(&ephemeral, &accounts).unwrap();
    }
    r.report(
        &turn,
        &accounts[0].id,
        &Outcome::ModelUnsupported {
            retry_after: Some(Duration::from_secs(10)),
        },
    );
    let handshake = RouteRequest {
        model: String::new(),
        ..turn
    };
    assert_eq!(pick(&r, &handshake, &accounts), "pro");
    assert!(r.lock().last_models.len() <= MAX_KEYS);
    clk.advance(Duration::from_secs(10));
    assert_eq!(pick(&r, &handshake, &accounts), "plus");
}

#[test]
fn overload_isolated_by_canonical_model() {
    let (r, _) = router(cfg(Strategy::FillFirst));
    let id = acct("a").id;
    let busy = Outcome::Overloaded {
        streak: 2,
        base: Duration::from_secs(120),
        max: Duration::from_secs(300),
        cool: true,
        retry_after: None,
    };
    r.report(&rq("m(high)"), &id, &busy);
    r.report(&rq("m"), &id, &Outcome::Success { quota: None });
    r.content_ok(&id, "n");
    r.report(&rq("n"), &id, &busy);
    assert_eq!(
        r.cooling_until(&id),
        None,
        "second report crossed model boundary"
    );
    r.report(&rq("m"), &id, &busy);
    assert_eq!(
        r.model_cooling_until(&id, "m"),
        Some(t0() + Duration::from_secs(120))
    );
    assert_eq!(r.model_cooling_until(&id, "n"), None);
}

#[test]
fn positive_evidence_is_soft_and_obeys_eligibility_and_plan_changes() {
    let (r, clk) = router(cfg(Strategy::WeightedRoundRobin));
    let mut accounts = [acct_p("a", 10), acct("b")];
    let id = "b".to_string();
    let current = "a".to_string();
    let mut req = rq("m(high)");
    r.observe_plan(&id, "plus");
    r.content_ok(&id, "m");
    assert_eq!(
        pick(&r, &req, &accounts),
        "a",
        "output history must not reorder cold selection"
    );
    assert!(r.has_usable_supporter(&req, &current, &accounts));
    accounts[1].disabled = true;
    assert!(!r.has_eligible_supporter(&req, &current, &accounts));
    accounts[1].disabled = false;
    accounts[1].weight = 0;
    assert!(!r.has_eligible_supporter(&req, &current, &accounts));
    accounts[1].weight = 1;
    req.exclude.push(id.clone());
    assert!(r.has_eligible_supporter(&req, &current, &accounts));
    assert!(!r.has_usable_supporter(&req, &current, &accounts));
    req.exclude.clear();
    r.report(&req, &id, &Outcome::AuthFailed);
    assert!(!r.has_usable_supporter(&req, &current, &accounts));
    assert!(r.has_eligible_supporter(&req, &current, &accounts));
    r.report(
        &req,
        &id,
        &Outcome::ModelUnsupported {
            retry_after: Some(Duration::from_secs(10)),
        },
    );
    assert!(!r.has_eligible_supporter(&req, &current, &accounts));
    clk.advance(Duration::from_secs(10));
    assert!(r.has_eligible_supporter(&req, &current, &accounts));
    r.observe_plan(&id, "free");
    assert!(!r.is_known_supporter(&id, "m"));
    r.content_ok(&id, "m");
    r.clear_cooldown(&id);
    assert!(!r.is_known_supporter(&id, "m"));
}

#[test]
fn unsupported_models_do_not_set_recovery_time_or_quota_flag() {
    let accounts = [acct("a"), acct("b")];
    for (delay, usage_limit) in [(60, true), (86400, true), (120, false)] {
        let (r, _) = router(cfg(Strategy::FillFirst));
        let req = rq("m");
        r.report(
            &req,
            &accounts[0].id,
            &Outcome::ModelUnsupported { retry_after: None },
        );
        let retry_after = Duration::from_secs(delay);
        r.report(
            &req,
            &accounts[1].id,
            &Outcome::RateLimited {
                retry_after: Some(retry_after),
                usage_limit,
                quota: None,
            },
        );
        assert_eq!(
            r.select(&req, &accounts),
            Err(RouteError::AllCoolingDown {
                retry_after,
                quota: usage_limit,
                reason: if usage_limit {
                    ErrKind::UsageLimit
                } else {
                    ErrKind::RateLimited
                }
            })
        );
    }
}

#[test]
fn handshake_skips_hinted_capacity_blocks_and_falls_back_when_all_blocked() {
    let (r, _) = router(cfg(Strategy::FillFirst));
    let accounts = [acct("a"), acct("b")];
    let req = limited("rin", 100);
    let handshake = RouteRequest {
        model: String::new(),
        ..req.clone()
    };
    assert_eq!(pick(&r, &req, &accounts), "a");
    let busy = Outcome::Overloaded {
        streak: 1,
        base: Duration::from_secs(120),
        max: Duration::from_secs(600),
        cool: true,
        retry_after: None,
    };
    r.report(&req, &accounts[0].id, &busy);
    assert_eq!(pick(&r, &handshake, &accounts), "b");
    r.report(
        &req,
        &accounts[1].id,
        &Outcome::RateLimited {
            usage_limit: false,
            retry_after: None,
            quota: None,
        },
    );
    assert_eq!(pick(&r, &handshake, &accounts), "a");
    r.report(&handshake, &accounts[0].id, &busy);
    assert_eq!(r.cooling_reason(&accounts[0].id), Some("overloaded"));
    assert_eq!(pick(&r, &handshake, &accounts), "b");
}

#[test]
fn model_output_resets_handshake_overload_streak() {
    let (r, _) = router(cfg(Strategy::FillFirst));
    let a = "a".into();
    let overload = Outcome::Overloaded {
        streak: 2,
        base: Duration::from_secs(120),
        max: Duration::from_secs(300),
        cool: true,
        retry_after: None,
    };
    r.report(&rq(""), &a, &overload);
    r.content_ok(&a, "m");
    r.report(&rq(""), &a, &overload);
    assert_eq!(r.cooling_until(&a), None);
}

// ---------------- TDD red phase (P1-3): named metered-limit windows ----------------

/// `codex.rate_limits` with the account's long window at `pct`; `extra` adds limit fields.
fn rate_limits_event(extra: &str, pct: u32, reached: bool) -> String {
    format!(
        r#"{{"type":"codex.rate_limits","plan_type":"pro"{extra},"rate_limits":{{"allowed":{allowed},"limit_reached":{reached},"primary":{{"used_percent":{pct},"window_minutes":10080,"reset_after_seconds":3600}},"secondary":null}},"credits":{{"has_credits":false,"unlimited":false,"balance":"0"}}}}"#,
        allowed = !reached
    )
}

/// The production path for an event: event headers, then the routing snapshot.
fn observe_event(r: &CpaRouter, id: &AccountId, payload: &str, at: SystemTime) {
    if let Some(h) = parse_quota_event_headers(payload.as_bytes()) {
        if let Some(q) = parse_quota_at(&h, t0()) {
            r.observe_quota(id, &q, at);
        }
    }
}

fn base_used(r: &CpaRouter, id: &AccountId) -> f64 {
    r.quota_snapshot(id)
        .and_then(|q| q.primary)
        .map(|w| w.used_percent)
        .unwrap_or(f64::NAN)
}

/// A window of a named metered limit (`metered_limit_name` / `limit_id` other than the
/// base `codex`) describes that limit only. Arriving between base events it must not
/// replace the account's base windows, mark the account full, or move the cycle-share
/// baseline (which would charge the key shares for usage they did not cause).
#[test]
fn named_metered_limit_windows_do_not_overwrite_base_quota() {
    let named = [
        r#","metered_limit_name":"codex_bengalfox""#,
        r#","limit_id":"codex_bengalfox""#,
        r#","metered_limit_name":"codex_bengalfox","limit_id":"codex_bengalfox""#,
    ];
    let base = [
        "",
        r#","metered_limit_name":"codex""#,
        r#","limit_id":"codex""#,
    ];
    for b in base {
        for n in named {
            let case = format!("base {b:?} named {n:?}");
            let (r, _) = router(RoutingConfig::default());
            let id: AccountId = "a".into();
            observe_event(&r, &id, &rate_limits_event(b, 20, false), t0());
            r.record_key_usage(&id, "rin", 1.0, t0());
            assert_eq!(base_used(&r, &id), 20.0, "{case}");

            let at = t0() + Duration::from_secs(1);
            observe_event(&r, &id, &rate_limits_event(n, 99, true), at);
            assert_eq!(base_used(&r, &id), 20.0, "{case}: base window replaced");
            assert!(!r.has_full_window(&id), "{case}");
            let snap = r.cycle_share_snapshot(&id).unwrap();
            assert_eq!(snap.current_used_pct, 20.0, "{case}");
            assert_eq!(snap.baseline_used_pct, 20.0, "{case}");
            assert!(!r.key_share_exhausted(&limited("rin", 25), &id), "{case}");

            // The base window keeps updating the account and its cycle.
            let at = t0() + Duration::from_secs(2);
            observe_event(&r, &id, &rate_limits_event(b, 35, false), at);
            assert_eq!(base_used(&r, &id), 35.0, "{case}");
            let snap = r.cycle_share_snapshot(&id).unwrap();
            assert_eq!(snap.current_used_pct, 35.0, "{case}");
            assert_eq!(snap.baseline_used_pct, 20.0, "{case}");
            assert!(!r.key_share_exhausted(&limited("rin", 25), &id), "{case}");
        }
    }
}

/// Guard: base events (no limit name, or the base `codex` limit) update the account as
/// before, including a full window.
#[test]
fn base_rate_limit_windows_still_update_quota_and_cycle() {
    for b in ["", r#","metered_limit_name":"codex""#] {
        let (r, _) = router(RoutingConfig::default());
        let id: AccountId = "a".into();
        observe_event(&r, &id, &rate_limits_event(b, 20, false), t0());
        assert_eq!(base_used(&r, &id), 20.0, "{b}");
        let at = t0() + Duration::from_secs(1);
        observe_event(&r, &id, &rate_limits_event(b, 100, true), at);
        assert_eq!(base_used(&r, &id), 100.0, "{b}");
        assert!(r.has_full_window(&id), "{b}");
        assert_eq!(
            r.cycle_share_snapshot(&id).unwrap().current_used_pct,
            100.0,
            "{b}"
        );
    }
}

fn allow(mut req: RouteRequest, ids: &[&str]) -> RouteRequest {
    req.allowed_accounts = Some(ids.iter().map(|s| s.to_string()).collect::<Vec<_>>().into());
    req
}

#[test]
fn allowlist_scopes_every_strategy() {
    let pool = [acct("a1"), acct("a2"), acct("a3")];
    for strategy in [
        Strategy::FillFirst,
        Strategy::RoundRobin,
        Strategy::WeightedRoundRobin,
    ] {
        let (r, _) = router(cfg(strategy));
        let req = allow(rq("m"), &["a2"]);
        for _ in 0..100 {
            assert_eq!(pick(&r, &req, &pool), "a2", "{strategy:?}");
        }
        let ghost = allow(rq("m"), &["ghost"]);
        assert_eq!(r.select(&ghost, &pool), Err(RouteError::NoAccounts));
    }
}

#[test]
fn allowlist_scopes_supporter_and_alternative_checks() {
    let (r, _) = router(cfg(Strategy::FillFirst));
    let pool = [acct("a1"), acct("a2"), acct("a3")];
    r.observe_models(&"a1".into(), HashSet::from(["m".to_string()]));
    let req = allow(rq("m"), &["a2", "a3"]);
    assert!(r.has_eligible_supporter(&rq("m"), &"a3".into(), &pool));
    assert!(!r.has_eligible_supporter(&req, &"a3".into(), &pool));
    assert!(!r.has_usable_supporter(&req, &"a3".into(), &pool));
    let only = allow(rq("m"), &["a2"]);
    assert!(!r.usable_other(&only, &"a2".into(), &pool));
    assert!(r.usable_other(&rq("m"), &"a2".into(), &pool));
    assert!(!r.prefer_other(&only, &"a2".into(), &pool));
}

#[test]
fn bound_session_rebinds_at_once_when_its_account_leaves_the_allowlist() {
    let (r, _) = router(aff(RebindOn::Quota, true));
    let pool = [acct("a1"), acct("a2")];
    let req = rq_s("m", "codex:s");
    assert_eq!(pick(&r, &req, &pool), "a1");
    let narrowed = allow(req.clone(), &["a2"]);
    let sel = r.select(&narrowed, &pool).unwrap();
    assert_eq!(sel.account, "a2");
    assert!(!sel.from_binding);
    // The binding moved: an unrestricted request now follows it to a2.
    assert_eq!(pick(&r, &req, &pool), "a2");
    // Inside the scope a transient cooldown still preserves the binding (quota rebind).
    let both = allow(req.clone(), &["a1", "a2"]);
    for _ in 0..3 {
        r.report(
            &both,
            &"a2".into(),
            &Outcome::ServerError {
                status: 500,
                cooldown: Some(TRANSIENT_COOLDOWN),
            },
        );
    }
    assert_eq!(pick(&r, &both, &pool), "a1");
    assert_eq!(pick(&r, &allow(req, &["a1", "a2"]), &pool), "a1");
}

#[test]
fn all_cooling_is_computed_over_the_allowlist_only() {
    let (r, _) = router(cfg(Strategy::FillFirst));
    let pool = [acct("a1"), acct("a2")];
    let req = allow(rq("m"), &["a2"]);
    for _ in 0..3 {
        r.report(
            &req,
            &"a2".into(),
            &Outcome::ServerError {
                status: 500,
                cooldown: Some(TRANSIENT_COOLDOWN),
            },
        );
    }
    assert!(matches!(
        r.select(&req, &pool),
        Err(RouteError::AllCoolingDown { .. })
    ));
    assert_eq!(pick(&r, &rq("m"), &pool), "a1");
}
