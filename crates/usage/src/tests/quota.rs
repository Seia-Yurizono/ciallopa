use super::*;

#[tokio::test]
async fn keys_instances_quota_and_cost() {
    let d = tempfile::tempdir().unwrap();
    let r = Recorder::open_as(&cfg(d.path()), "host-a").unwrap();
    let t0 = now_ms() - 60_000;
    let reset = now_ms() / 1000 + 3600;
    // 10 requests, % unchanged for pairs (only changes create quota_obs rows); jitter in reset
    for i in 0..10 {
        let key = if i % 2 == 0 { "laptop" } else { "ci" };
        qrec(
            &r,
            t0 + i * 10,
            "a",
            key,
            100,
            10.0 + (i / 2) as f64 * 2.0,
            reset + (i % 3),
        );
    }
    // other account: tiny delta → insufficient data
    qrec(&r, t0, "b", "laptop", 10, 1.0, reset);
    qrec(&r, t0 + 1, "b", "laptop", 10, 2.0, reset);
    r.flush_blocking().unwrap();

    let c = crate::schema::open_ro(&d.path().join("u.db")).unwrap();
    let obs: i64 = c
        .query_row("SELECT count(*) FROM quota_obs", [], |x| x.get(0))
        .unwrap();
    assert_eq!(obs, 5 + 2, "rows only on change (reset jitter tolerated)");

    let rows = r
        .recent(RecentQuery {
            limit: 100,
            filters: Filters {
                key: vec!["ci".into()],
                ..Default::default()
            },
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(rows.len(), 5);
    assert!(rows
        .iter()
        .all(|x| x.key.as_deref() == Some("ci") && x.instance.as_deref() == Some("host-a")));
    assert_eq!(rows[0].primary_used_pct, Some(18.0));
    assert_eq!(rows[0].cost_usd, None, "no price table → no cost");

    let s = r
        .summary(SummaryQuery {
            from_ms: t0 - 1,
            to_ms: now_ms(),
            group_by: vec![Dim::Key, Dim::Instance],
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(s.groups.len(), 2);
    let lap = s
        .groups
        .iter()
        .find(|g| g.group["key"].as_deref() == Some("laptop"))
        .unwrap();
    assert_eq!(lap.count, 7);
    assert_eq!(lap.group["instance"].as_deref(), Some("host-a"));

    // estimate: first obs at %10 (req 0) .. last at %18 (req 8): reqs 0..8 → 8 requests
    let q = r.quota().await.unwrap();
    let a = q.iter().find(|x| x.account == "a").unwrap();
    assert_eq!(a.plan.as_deref(), Some("plus"));
    assert_eq!(a.primary.used_pct, Some(18.0));
    let e = &a.primary.estimate;
    assert_eq!(e.confidence, Some("unpriced"));
    assert_eq!(e.requests, Some(8));
    assert_eq!(a.secondary.estimate.status, "no_window");
    let b = q.iter().find(|x| x.account == "b").unwrap();
    assert_eq!(b.primary.estimate.status, "insufficient_data");

    // cost hook
    let pt = PriceTable::parse("[[model]]\nmodel=\"m\"\nin=1.0\ncache=0.1\nout=10.0\n").unwrap();
    r.set_prices(pt);
    let rows = r
        .recent(RecentQuery {
            limit: 1,
            ..Default::default()
        })
        .await
        .unwrap();
    let want = (500.0 * 1.0 + 500.0 * 0.1 + 10.0 * 10.0) / 1e6;
    assert!((rows[0].cost_usd.unwrap() - want).abs() < 1e-12);
    let s = r
        .summary(SummaryQuery {
            from_ms: t0 - 1,
            to_ms: now_ms(),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(s.total.cost_usd.unwrap() > 0.0);
    r.shutdown();
}

/// Output-only requests: gpt-6.1-sol is 250 credits and 25 USD per 1M output tokens, so a
/// priced request costs exactly 0.1 USD per credit.
const RATE: f64 = 0.1;
const OUT_TOKENS: i64 = 40_000;
const PRICES: &str = "[[model]]\nmodel=\"gpt-6.1-sol\"\nin=5.0\ncache=0.5\nout=25.0\n\
     [[model]]\nmodel=\"no-credits\"\nin=1000.0\ncache=1000.0\nout=1000.0\n";

#[tokio::test]
async fn external_fit_uses_send_time_and_excludes_unobserved_tail_and_unpriced_growth() {
    use ciallopa_core::{ExternalCredits, ExternalFit};

    let dir = tempfile::tempdir().unwrap();
    let r = Recorder::open(&cfg(dir.path())).unwrap();
    r.set_prices(PriceTable::parse(PRICES).unwrap());
    let start = now_ms() - 30_000;
    let reset = now_ms() / 1000 + 3600;
    let obs = |pct| QuotaObs {
        s_pct: Some(pct),
        s_reset: Some(reset),
        s_window_min: Some(10080),
        ..Default::default()
    };
    let spend = |ms, model: &str, output| {
        let mut row = Record::new(r.ids.next_at(ms), Transport::Sse, "responses");
        row.account = Some("a".into());
        row.model = Some(model.into());
        row.output_tokens = Some(output);
        row.status = 200;
        assert!(r.record_blocking(row));
    };
    assert!(r.observe_quota_with_id_at(
        r.ids.next_at(start - 1000),
        "a",
        "manual",
        obs(20.),
        Some(start)
    ));
    spend(start + 1, "gpt-6.1-sol", OUT_TOKENS);
    assert!(r.observe_quota_with_id(r.ids.next_at(start + 2), "a", "manual", obs(30.)));
    spend(start + 3, "gpt-6.1-sol", OUT_TOKENS);
    assert!(r.observe_quota_with_id(r.ids.next_at(start + 4), "a", "manual", obs(30.)));
    r.flush_blocking().unwrap();
    let fit = r
        .open_cycle_fit_snapshot("a", start, reset * 1000 + 120_000)
        .await
        .unwrap();
    assert_eq!(
        fit,
        Some(ExternalFit {
            local_credits: 10.,
            delta_pct: 10.
        })
    );
    for (baseline, end) in [(start + 1, reset * 1000), (start, reset * 1000 - 120_001)] {
        assert_eq!(
            r.open_cycle_fit_snapshot("a", baseline, end).await.unwrap(),
            None
        );
    }
    let external = ExternalCredits {
        other: 90.,
        by_key: Default::default(),
        as_of_ms: start + 5,
        adjustment_pct: Default::default(),
        fit,
    };
    let read = || {
        let c = crate::schema::open_ro(r.path()).unwrap();
        let id = crate::filter::label_id(&c, "a").unwrap().unwrap();
        let mut cache = crate::cycles::Read::for_recorder(&r);
        let data = cache.load(&c, id, [None, Some(Some(reset))]).unwrap();
        let e = crate::quota::estimate(&data[1], Some(&external));
        cache.publish();
        e
    };
    let e = read();
    assert_eq!((e.credits_used, e.total_credits), (Some(20.), Some(110.)));
    assert_eq!(
        (e.capacity_credits, e.remaining_credits),
        (Some(1000.), Some(690.))
    );
    assert_eq!((e.capacity_api_usd, e.capacity_api_lo), (Some(100.), None));
    assert_eq!(e.api_cost_usd, Some(2.));
    spend(start + 6, "codex-auto-review", 500_000);
    r.flush_blocking().unwrap();
    let e = read();
    assert_eq!(e.confidence, Some("unpriced"));
    assert_eq!((e.capacity_credits, e.remaining_credits), (None, None));
    assert_eq!((e.capacity_lo, e.capacity_api_lo), (Some(110.), Some(11.)));
    r.shutdown();
}

/// Ten 10-credit requests on a 100-credit window, preceded by one request per extra (model, output tokens).
async fn weekly_estimate(prices: Option<&str>, extra: &[(&str, i64)]) -> Estimate {
    // The extras come first at 0%, so they sit inside the cycle without adding an observation.
    let extras = extra
        .iter()
        .map(|&(model, output)| (model, "responses", 0, output, 0));
    let rows = (0..10).map(|i| ("gpt-6.1-sol", "responses", 0, OUT_TOKENS, i * 10));
    cycle_estimate(prices, "pro", extras.chain(rows)).await
}

/// One weekly cycle of (model, endpoint, input tokens, output tokens, used %) requests.
async fn cycle_estimate<'a>(
    prices: Option<&str>,
    plan: &str,
    rows: impl IntoIterator<Item = (&'a str, &'static str, i64, i64, u8)>,
) -> Estimate {
    let d = tempfile::tempdir().unwrap();
    let r = Recorder::open_as(&cfg(d.path()), "host-a").unwrap();
    if let Some(p) = prices {
        r.set_prices(crate::prices::PriceTable::parse(p).unwrap());
    }
    let reset = now_ms() / 1000 + 3600;
    let t0 = now_ms() - 3_600_000;
    for (i, (model, endpoint, input, output, pct)) in rows.into_iter().enumerate() {
        let mut x = Record::new(r.ids.next_at(t0 + i as i64 * 1000), Transport::Ws, endpoint);
        x.account = Some("a".into());
        x.model = Some(model.into());
        x.status = 200;
        x.input_tokens = Some(input);
        x.output_tokens = Some(output);
        x.quota = Some(QuotaObs {
            plan: Some(plan.into()),
            p_pct: Some(pct.into()),
            p_reset: Some(reset),
            p_window_min: Some(10080),
            ..Default::default()
        });
        assert!(r.record_blocking(x));
    }
    r.flush_blocking().unwrap();
    let q = r.quota().await.unwrap();
    r.shutdown();
    q[0].primary.estimate.clone()
}

#[tokio::test]
async fn prewarm_does_not_spend_cycle_capacity() {
    let model = "gpt-6.2-sol";
    let e = cycle_estimate(
        None,
        "pro",
        [
            (model, "responses", 100_000, 0, 0),
            (model, PREWARM_ENDPOINT, 1_000_000, 0, 0),
            (model, "responses", 100_000, 0, 5),
            (model, "responses", 100_000, 0, 10),
        ],
    )
    .await;
    assert_eq!(
        (e.credits_used, e.capacity_credits),
        (Some(15.), Some(100.))
    );
}

#[tokio::test]
async fn free_cycle_dominated_by_auto_review_only_reports_known_credits() {
    // Only unpriced reviews between 1–4% and 6–9%. Luna alone suggests 2.32 credits.
    let rows = [1, 2, 3, 4, 6, 7, 8, 9].map(|pct| {
        let (model, input) = if pct == 4 {
            ("gpt-6-luna", 74_240)
        } else {
            ("codex-auto-review", 950_000)
        };
        (model, "responses", input, 0, pct)
    });
    let e = cycle_estimate(None, "free", rows).await;
    assert_eq!(e.credits_used, Some(0.1856));
    assert_eq!(e.confidence, Some("unpriced"), "{e:?}");
    assert!(!e.coverage_gap, "{e:?}");
    assert_eq!((e.capacity_credits, e.capacity_hi), (None, None));
    assert_eq!(e.capacity_lo, e.credits_used);
}

async fn dense_week_with_flat_tail(endpoint: &'static str) -> Estimate {
    let rows = (0..=38).map(|pct| {
        if (30..38).contains(&pct) {
            ("no-credits", endpoint, 1000, 0, pct)
        } else {
            ("gpt-6.1-sol", "responses", 0, OUT_TOKENS, pct)
        }
    });
    cycle_estimate(None, "pro", rows).await
}

#[tokio::test]
async fn dense_unpriced_steps_do_not_imply_external_usage() {
    // Keep the unpriced weight below the 10% cutoff so the dense estimator
    // actually runs. The eight flat steps still have local request records.
    let e = dense_week_with_flat_tail("responses").await;
    assert_eq!(e.delta_pct, Some(38.), "{e:?}");
    assert_eq!(e.credits_used, Some(310.), "{e:?}");
    assert!(e.capacity_credits.is_some(), "{e:?}");
    assert!(!e.coverage_gap, "{e:?}");
}

#[tokio::test]
async fn dense_zero_spend_steps_expose_external_usage() {
    // The same observations during prewarm have no billable local requests.
    let e = dense_week_with_flat_tail(PREWARM_ENDPOINT).await;
    assert_eq!(e.delta_pct, Some(38.), "{e:?}");
    assert_eq!(e.credits_used, Some(310.), "{e:?}");
    assert!(e.coverage_gap, "{e:?}");
    assert_eq!(e.confidence, Some("fallback"));
    assert_eq!(e.capacity_lo, e.credits_used);
}

#[tokio::test]
async fn short_cycle_with_unpriced_usage_keeps_known_credits_as_lower_bound() {
    // A 2-point span is too short to fit a slope; unpriced usage still dominates.
    let rows = [
        ("gpt-6-luna", "responses", 30_000, 0, 0),
        ("codex-auto-review", "responses", 10_000, 0, 2),
    ];
    let e = cycle_estimate(None, "free", rows).await;
    assert_eq!(e.confidence, Some("unpriced"), "{e:?}");
    assert!(!e.coverage_gap, "{e:?}");
    assert_eq!((e.capacity_credits, e.capacity_hi), (None, None));
    assert_eq!(e.capacity_lo, Some(0.075));
    assert_eq!(e.capacity_lo, e.credits_used);
}

#[tokio::test]
async fn unpriced_included_usage_withholds_capacity() {
    let d = tempfile::tempdir().unwrap();
    let r = Recorder::open_as(&cfg(d.path()), "host-a").unwrap();
    r.set_prices(PriceTable::parse(PRICES).unwrap());
    let now = now_ms();
    let send = |account: &str, model: &str, pct, output| {
        let mut x = Record::new(r.ids.next_at(now - 1000), Transport::Ws, "responses");
        x.account = Some(account.into());
        x.model = Some(model.into());
        x.status = 200;
        x.output_tokens = Some(output);
        x.quota = Some(QuotaObs {
            p_pct: Some(pct),
            p_reset: Some(now / 1000 + 3600),
            p_window_min: Some(10080),
            ..Default::default()
        });
        assert!(r.record_blocking(x));
    };
    // 36,000 output tokens cost 9 credits. 5,000 unrated tokens
    // weigh 1 credit, exactly 10% of the combined weight.
    for (account, tokens) in [("threshold", 5000), ("dominant", 500_000), ("minor", 4999)] {
        send(account, "gpt-6.1-sol", 0.0, 36_000);
        send(account, "codex-auto-review", 10.0, tokens);
        send(account, "codex-auto-review", 10.0, 0);
    }
    send("only", "codex-auto-review", 0.0, 5000);
    send("only", "codex-auto-review", 10.0, 5000);
    r.flush_blocking().unwrap();
    let rows = r.quota().await.unwrap();
    let estimate = |name| {
        &rows
            .iter()
            .find(|q| q.account == name)
            .unwrap()
            .primary
            .estimate
    };
    for name in ["dominant", "threshold", "only"] {
        let e = estimate(name);
        let lo = (name != "only").then_some(9.0);
        assert_eq!(e.confidence, Some("unpriced"), "{name}: {e:?}");
        assert_eq!((e.capacity_credits, e.remaining_credits), (None, None));
        assert_eq!((e.capacity_lo, e.capacity_hi), (lo, None));
        assert!(!e.coverage_gap);
        assert_eq!(e.capacity_api_usd, None);
        assert_eq!(e.capacity_api_lo, lo.map(|u| u * RATE));
    }
    let e = estimate("minor");
    assert_eq!(e.confidence, Some("ok"));
    assert_eq!(e.capacity_credits, Some(90.0));
    r.shutdown();
}

#[tokio::test]
async fn capacity_is_priced_at_the_cycle_average_rate() {
    let e = weekly_estimate(Some(PRICES), &[]).await;
    let cap = e.capacity_credits.expect("credit capacity");
    let usd = e.capacity_api_usd.expect("priced capacity");
    assert!((cap - 100.0).abs() < 5.0, "{e:?}");
    assert!((usd - cap * RATE).abs() < 1e-9, "{e:?}");
    assert_eq!(e.capacity_api_lo, None, "{e:?}");
}

#[tokio::test]
async fn requests_missing_credits_or_usd_do_not_skew_the_rate() {
    // `no-credits` is priced (1000 USD/1M) without credits; gpt-5.6-luna has credits but no price.
    let e = weekly_estimate(
        Some(PRICES),
        &[("no-credits", 1000), ("gpt-5.6-luna", OUT_TOKENS)],
    )
    .await;
    let (cap, usd) = (e.capacity_credits.unwrap(), e.capacity_api_usd.unwrap());
    assert!((usd - cap * RATE).abs() < 1e-9, "{e:?}");
}

#[tokio::test]
async fn capacity_has_no_api_price_without_a_paired_request() {
    // No price table at all, and a table that prices only a model without credits.
    let only_no_credits = "[[model]]\nmodel=\"no-credits\"\nin=1.0\nout=1.0\n";
    for prices in [None, Some(only_no_credits)] {
        let e = weekly_estimate(prices, &[("no-credits", 1000)]).await;
        assert!(e.capacity_credits.is_some(), "{e:?}");
        assert_eq!(
            (e.capacity_api_usd, e.capacity_api_lo),
            (None, None),
            "{e:?}"
        );
    }
}

#[test]
fn lower_bound_only_capacity_writes_capacity_api_lo() {
    let mut e = crate::quota::empty_estimate("ok");
    e.capacity_lo = Some(380.0);
    crate::quota::price_capacity(&mut e, 0.04);
    assert_eq!(e.capacity_api_lo, Some(380.0 * 0.04));
    assert_eq!(e.capacity_api_usd, None);

    e.capacity_credits = Some(420.0);
    crate::quota::price_capacity(&mut e, 0.04);
    assert_eq!(e.capacity_api_usd, Some(420.0 * 0.04));
}
