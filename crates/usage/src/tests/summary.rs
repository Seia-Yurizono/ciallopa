use super::*;

#[tokio::test]
async fn roundtrip_dedupe_summary_purge() {
    let d = tempfile::tempdir().unwrap();
    let r = Recorder::open(&cfg(d.path())).unwrap();
    let t0 = now_ms() - 10_000;
    let id = rec(&r, t0, "a", "m1", 100, 1100, 50);
    for i in 0..9 {
        rec(&r, t0 + i, "a", "m1", 200 + i as u32 * 10, 2000, 100);
    }
    rec(&r, t0, "b", "m2", 300, 1300, 0);
    // duplicate id is ignored
    let mut dup = Record::new(id, Transport::Ws, "responses");
    dup.status = 500;
    r.record(dup);
    let mut e = Record::new(r.ids.next_at(t0), Transport::Ws, "responses");
    e.account = Some("b".into());
    e.model = Some("m2".into());
    e.status = 200;
    e.error = Some("usage_limit".into());
    r.record(e);
    r.flush_blocking().unwrap();
    let st = r.stats();
    assert_eq!(st.written, 13);
    assert_eq!(st.dropped, 0);

    let rows = r
        .recent(RecentQuery {
            limit: 100,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(rows.len(), 12, "duplicate ignored");
    assert!(rows.windows(2).all(|w| w[0].ts_ms >= w[1].ts_ms));
    let first = rows
        .iter()
        .find(|x| x.request_id == format!("{id:016x}"))
        .unwrap();
    assert_eq!(first.status, 200);
    assert_eq!(first.reasoning_effort.as_deref(), Some("low"));
    assert_eq!(first.tps, Some(50.0)); // 50 tok / 1.0 s
    let errs = r
        .recent(RecentQuery {
            limit: 10,
            errors_only: true,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(errs.len(), 1);
    assert_eq!(errs[0].error.as_deref(), Some("usage_limit"));
    let by = r
        .recent(RecentQuery {
            limit: 10,
            filters: Filters {
                account: vec!["b".into()],
                ..Default::default()
            },
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(by.len(), 2);
    assert!(r
        .recent(RecentQuery {
            limit: 10,
            filters: Filters {
                account: vec!["nobody".into()],
                ..Default::default()
            },
            ..Default::default()
        })
        .await
        .unwrap()
        .is_empty());

    let s = r
        .summary(SummaryQuery {
            from_ms: t0 - 1,
            to_ms: now_ms(),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(s.total.count, 12);
    assert_eq!(s.total.errors, 1);
    let a = s
        .groups
        .iter()
        .find(|g| g.group["account"].as_deref() == Some("a"))
        .unwrap();
    assert_eq!(a.count, 10);
    assert_eq!(a.ttft_p50_ms, Some(230)); // 100,200..280 → 5th of 10
    assert!(a.ttft_p90_ms.unwrap().abs_diff(270) * 100 < 270);
    assert!(a.duration_p90_ms.unwrap().abs_diff(2000) * 100 < 2000);
    assert_eq!(a.output_tokens, 950);
    assert_eq!(a.cached_tokens, 40);
    assert!(a.tps.unwrap() > 50.0);
    // time range excludes everything
    let none = r
        .summary(SummaryQuery {
            from_ms: 0,
            to_ms: t0 - 1,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(none.total.count, 0);

    r.shutdown();
    // purge: everything older than "now" (direct store call, chunked)
    let mut c = crate::schema::open_rw(&d.path().join("u.db")).unwrap();
    let mut n = 0;
    loop {
        let k = crate::write::purge_step(&mut c, now_ms(), 5)
            .unwrap()
            .removed;
        n += k;
        if k < 5 {
            break;
        }
    }
    assert_eq!(n, 12);
}

#[tokio::test]
async fn cost_tier_cache_write_unknown_and_grouping() {
    let d = tempfile::tempdir().unwrap();
    let r = Recorder::open_as(&cfg(d.path()), "h1").unwrap();
    r.set_prices(
        PriceTable::parse("[[model]]\nmodel=\"m\"\nin=2.0\ncache=0.2\nwrite=2.5\nout=12.0\n")
            .unwrap(),
    );
    let t0 = now_ms() - 1000;
    let mk = |model: &str, key: &str, tier: Option<&str>| {
        let mut x = Record::new(r.ids.next_at(t0), Transport::Sse, "responses");
        x.account = Some("a".into());
        x.model = Some(model.into());
        x.key = Some(key.into());
        x.status = 200;
        x.input_tokens = Some(1000);
        x.cached_tokens = Some(500);
        x.cache_write_tokens = Some(100);
        x.output_tokens = Some(100);
        x.reasoning_tokens = Some(60);
        x.service_tier = tier.map(str::to_string);
        x.thread_id = Some("th-1".into());
        x.turn_id = Some("tu-1".into());
        x
    };
    assert!(r.record(mk("m", "k1", None)));
    assert!(r.record(mk("m", "k2", Some("priority"))));
    assert!(r.record(mk("zz", "k2", Some("flex"))));
    let mut e = Record::new(r.ids.next_at(t0), Transport::Sse, "responses");
    e.model = Some("zz".into());
    e.status = 502;
    assert!(r.record(e)); // no tokens: neither priced nor unknown
    r.flush_blocking().unwrap();
    let base = (400.0 * 2.0 + 500.0 * 0.2 + 100.0 * 2.5 + 100.0 * 12.0) / 1e6;
    let rows = r
        .recent(RecentQuery {
            limit: 10,
            ..Default::default()
        })
        .await
        .unwrap();
    let by = |k: &str, m: &str| {
        rows.iter()
            .find(|x| x.key.as_deref() == Some(k) && x.model.as_deref() == Some(m))
            .unwrap()
    };
    let a = by("k1", "m");
    assert!((a.cost_usd.unwrap() - base).abs() < 1e-12);
    assert_eq!(
        (a.thread_id.as_deref(), a.turn_id.as_deref()),
        (Some("th-1"), Some("tu-1"))
    );
    assert_eq!(a.cache_write_tokens, Some(100));
    assert!(
        (by("k2", "m").cost_usd.unwrap() - base * 2.0).abs() < 1e-12,
        "fast ×2"
    );
    let z = by("k2", "zz");
    assert_eq!((z.cost_usd, z.price_status), (None, "unknown_price"));
    assert_eq!(
        rows.iter().find(|x| x.status == 502).unwrap().price_status,
        "no_tokens"
    );

    let s = r
        .summary(SummaryQuery {
            group_by: vec![Dim::Key],
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(s.total.unknown_price, 1);
    assert!((s.total.cost_usd.unwrap() - base * 3.0).abs() < 1e-12);
    assert_eq!(s.unknown_price_models, vec!["zz (flex)".to_string()]);
    let k2 = s
        .groups
        .iter()
        .find(|g| g.group["key"].as_deref() == Some("k2"))
        .unwrap();
    assert_eq!(k2.unknown_price, 1);
    assert!((k2.cost_usd.unwrap() - base * 2.0).abs() < 1e-12);
    let s = r
        .summary(SummaryQuery {
            group_by: vec![Dim::Tier],
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(s
        .groups
        .iter()
        .any(|g| g.group["service_tier"].as_deref() == Some("priority")));
    // ignored ⇒ exact 0 with status "ignored": totals stay exact (no ≥), hint gone
    let mut t = r.prices().as_ref().clone();
    t.edit("zz", &crate::prices::Edit::Ignore).unwrap();
    r.set_prices(t);
    let rows = r
        .recent(RecentQuery {
            limit: 10,
            ..Default::default()
        })
        .await
        .unwrap();
    let z = rows
        .iter()
        .find(|x| x.model.as_deref() == Some("zz") && x.status != 502)
        .unwrap();
    assert_eq!((z.cost_usd, z.price_status), (Some(0.0), "ignored"));
    let s = r
        .summary(SummaryQuery {
            group_by: vec![Dim::Key],
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(s.total.unknown_price, 0);
    assert!(s.unknown_price_models.is_empty());
    assert!((s.total.cost_usd.unwrap() - base * 3.0).abs() < 1e-12);
    // nothing priced ⇒ null, never 0
    r.set_prices(PriceTable::default());
    let s = r.summary(SummaryQuery::default()).await.unwrap();
    assert_eq!((s.total.cost_usd, s.total.unknown_price), (None, 3));
    r.shutdown();
}

#[tokio::test]
async fn credits_use_served_model_and_tier_and_merge_token_samples() {
    let d = tempfile::tempdir().unwrap();
    let r = Recorder::open(&cfg(d.path())).unwrap();
    r.set_prices(
        PriceTable::parse("[[model]]\nmodel = 'requested'\nin = 2.0\nout = 1.0\n").unwrap(),
    );
    let now = now_ms();
    let record = |key: &str, model: &str, endpoint| {
        let mut row = Record::new(r.ids.next_at(now), Transport::Sse, endpoint);
        row.status = 200;
        row.key = Some(key.into());
        row.model = Some(model.into());
        row
    };
    let mut known = record("known", "requested", "responses");
    known.resp_model = Some("gpt-6.2-sol-2026-11-30".into());
    known.service_tier = Some("priority".into());
    known.input_tokens = Some(1_000_000);
    known.cached_tokens = Some(200_000);
    known.output_tokens = Some(100_000);
    assert!(r.record(known));

    let mut unsupported_tier = record("unknown", "gpt-6.2-astra-law", "responses");
    unsupported_tier.service_tier = Some("priority".into());
    unsupported_tier.input_tokens = Some(1_000_000);
    assert!(r.record(unsupported_tier));
    let mut unsupported_model = record("unknown", "gpt-6.2-sol", "responses");
    unsupported_model.resp_model = Some("unlisted".into());
    unsupported_model.output_tokens = Some(100);
    assert!(r.record(unsupported_model));

    let mut no_usage = record("empty", "gpt-6.2-sol", "responses");
    no_usage.cached_tokens = Some(10_000);
    assert!(r.record(no_usage));
    assert!(r.record(record("empty", "unlisted", "responses")));
    let mut explicit_zero = record("zero", "gpt-6.2-sol", "responses");
    explicit_zero.input_tokens = Some(0);
    assert!(r.record(explicit_zero));

    let mut prewarm = record("warm", "gpt-6.2-sol", "prewarm");
    prewarm.output_tokens = Some(100_000);
    assert!(r.record(prewarm));
    r.flush_blocking().unwrap();

    let q = SummaryQuery {
        group_by: vec![Dim::Key],
        ..Default::default()
    };
    let s = r.summary(q.clone()).await.unwrap();
    let group = |key: &str| {
        s.groups
            .iter()
            .find(|g| g.group["key"].as_deref() == Some(key))
            .unwrap()
    };
    // GPT-6.2 Sol priority: 800k fresh, 200k cached and 100k output cost 131 credits.
    let known = group("known");
    assert_eq!((known.credits, known.unknown_credits), (Some(131.0), 0));
    assert!((known.cost_usd.unwrap() - 4.2).abs() < 1e-12);
    for (key, credits, unknown) in [
        ("unknown", None, 2),
        ("empty", None, 0),
        ("zero", Some(0.0), 0),
        ("warm", Some(25.0), 0),
    ] {
        let g = group(key);
        assert_eq!((g.credits, g.unknown_credits), (credits, unknown), "{key}");
    }
    assert_eq!((group("warm").count, group("warm").prewarm_count), (0, 1));
    assert_eq!((s.total.credits, s.total.unknown_credits), (Some(156.0), 2));
    let s = r
        .summary(SummaryQuery {
            exclude_prewarm: true,
            total_only: true,
            ..q
        })
        .await
        .unwrap();
    assert_eq!((s.total.credits, s.total.unknown_credits), (Some(131.0), 2));
    r.shutdown();
}

#[tokio::test]
async fn day_buckets_with_tz() {
    let d = tempfile::tempdir().unwrap();
    let r = Recorder::open_as(
        &UsageConfig {
            retention_days: 0,
            ..cfg(d.path())
        },
        "h",
    )
    .unwrap();
    r.set_prices(PriceTable::parse("[[model]]\nmodel=\"m\"\nin=1.0\nout=1.0\n").unwrap());
    let day = 86_400_000i64;
    let base = 1_735_689_600_000i64; // 00:00 UTC three days ago
                                     // 23:30 UTC (day 0), 00:30 UTC (day 1), 01:30 UTC (day 1)
    for (off, model) in [
        (23 * 3_600_000 + 1_800_000, "m"),
        (day + 1_800_000, "m"),
        (day + 5_400_000, "zz"),
    ] {
        let mut x = Record::new(r.ids.next_at(base + off), Transport::Sse, "responses");
        x.model = Some(model.into());
        x.status = 200;
        x.input_tokens = Some(1_000_000);
        x.output_tokens = Some(10);
        assert!(r.record(x));
    }
    r.flush_blocking().unwrap();
    let q = |tz| SummaryQuery {
        from_ms: base,
        to_ms: now_ms(),
        bucket_day: Some(tz),
        ..Default::default()
    };
    let b = r.summary(q(0)).await.unwrap().buckets.unwrap();
    assert_eq!(b.len(), 2);
    assert_eq!((b[0].count, b[1].count), (1, 2));
    assert_eq!(b[0].start_ms, base);
    assert!((b[1].cost_usd.unwrap() - 1.00001).abs() < 1e-9);
    assert_eq!(b[1].unknown_price, 1);
    assert_eq!(b[0].day, "2025-01-01");
    // UTC+8: all three fall on the same local day
    let b8 = r.summary(q(480)).await.unwrap().buckets.unwrap();
    assert_eq!(b8.len(), 1);
    assert_eq!(b8[0].count, 3);
    assert_eq!(b8[0].start_ms, base + day - 480 * 60_000);
    assert!(r
        .summary(SummaryQuery::default())
        .await
        .unwrap()
        .buckets
        .is_none());
    r.shutdown();
}

#[tokio::test]
async fn outcome_matrix_agrees_across_records_filters_groups_and_buckets() {
    let d = tempfile::tempdir().unwrap();
    let r = Recorder::open_as(
        &UsageConfig {
            retention_days: 0,
            ..cfg(d.path())
        },
        "h",
    )
    .unwrap();
    let base = now_ms() / 3_600_000 * 3_600_000 - 7_200_000;
    let mut cases = Vec::new();
    let samples = [
        (
            Transport::Sse,
            Some(100),
            1100,
            Some(100),
            Some(20),
            Some(50),
        ),
        (Transport::Sse, None, 1000, Some(200), Some(40), None),
        (
            Transport::Http,
            Some(50),
            1050,
            Some(100),
            Some(10),
            Some(0),
        ),
        (Transport::Sse, Some(200), 400, None, None, None),
        (Transport::Sse, Some(300), 500, None, None, None),
        (Transport::Ws, Some(400), 1400, Some(10), Some(2), Some(0)),
        (Transport::Ws, Some(10), 20, Some(1000), Some(0), Some(1000)),
        (
            Transport::Ws,
            Some(200),
            2200,
            Some(300),
            Some(60),
            Some(150),
        ),
    ];
    for (i, (transport, ttft, duration, input, output, cached)) in samples.into_iter().enumerate() {
        let mut row = Record::new(r.ids.next_at(base), transport, "responses");
        row.status = 200;
        row.ttft_ms = ttft;
        row.duration_ms = duration;
        row.input_tokens = input;
        row.output_tokens = output;
        row.cached_tokens = cached;
        let expected = match i {
            3 => {
                row.error = Some("upstream_error_event".into());
                row.err_source = Some("stream");
                (
                    Outcome::Failed,
                    Some("stream"),
                    Some("error"),
                    Some("stream"),
                )
            }
            4 => {
                row.error = Some("client_closed".into());
                row.err_source = Some("client");
                (
                    Outcome::Cancelled,
                    None,
                    Some("unfinished"),
                    Some("client_closed"),
                )
            }
            5 => {
                row.incomplete = Some("max_output_tokens".into());
                (
                    Outcome::Incomplete,
                    None,
                    Some("unfinished"),
                    Some("truncated"),
                )
            }
            6 => {
                row.endpoint = PREWARM_ENDPOINT;
                (Outcome::Prewarm, None, None, None)
            }
            _ => (Outcome::Completed, None, None, None),
        };
        cases.push((row, expected));
    }
    // A row for each additional outcome, missing/zero usage, source and tier boundary.
    macro_rules! case {
        ($outcome:ident,$class:expr,$problem:expr,$cause:expr; $($field:ident=$value:expr),* $(,)?) => {{
            let mut row=Record::new(r.ids.next_at(base+3_600_000+cases.len() as i64),Transport::Sse,"responses");
            row.status=200; row.ttft_ms=Some(100); row.duration_ms=1100; row.input_tokens=Some(10); row.output_tokens=Some(100);
            $(row.$field=$value;)*
            cases.push((row,(Outcome::$outcome,$class,$problem,$cause)));
        }};
    }
    case!(Completed,None,None,None; input_tokens=None,output_tokens=None);
    case!(Incomplete,None,Some("unfinished"),Some("truncated"); incomplete=Some("max_output_tokens".into()),input_tokens=None,output_tokens=None);
    case!(Completed,None,None,None; input_tokens=Some(0),output_tokens=Some(0));
    case!(Completed,None,None,None; input_tokens=Some(5),output_tokens=None);
    case!(Unknown,None,Some("unfinished"),Some("unconfirmed"); error=Some("observation_incomplete".into()),err_source=Some("local"),input_tokens=None,output_tokens=None);
    case!(Prewarm,None,None,None; endpoint=PREWARM_ENDPOINT,input_tokens=None,output_tokens=None);
    case!(Prewarm,None,None,None; endpoint=PREWARM_ENDPOINT,error=Some("observation_incomplete".into()),err_source=Some("local"));
    for status in [200, 400] {
        case!(Failed,Some("upstream"),Some("error"),Some("upstream"); status=status,error=Some("observation_incomplete".into()),err_source=Some("upstream"));
    }
    case!(Failed,Some("local"),Some("error"),Some("gateway"); status=500,error=Some("observation_incomplete".into()),err_source=Some("local"));
    case!(Completed,None,None,None; incomplete=Some("interrupted".into()));
    case!(Incomplete,None,Some("unfinished"),Some("content_filter"); incomplete=Some("content_filter".into()));
    case!(Failed,Some("quota"),Some("error"),Some("quota"); status=429,error=Some("usage_limit_reached".into()),err_source=Some("upstream"),upstream_status=Some(429),switches=1,duration_ms=2000);
    case!(Failed,Some("quota"),Some("error"),Some("quota"); status=503,error=Some("all_quota_exhausted".into()),err_source=Some("local"));
    case!(Failed,Some("network"),Some("error"),Some("network"); status=502,error=Some("connect_failed".into()),err_source=Some("network"),ttft_ms=None,duration_ms=4000);
    case!(Failed,Some("stream"),Some("error"),Some("stream"); error=Some("stream_closed".into()),err_source=Some("stream"));
    case!(Failed,Some("upstream"),Some("error"),Some("upstream"); status=500,error=Some("server_error".into()),err_source=Some("upstream"),upstream_status=Some(500));
    case!(Completed,None,None,None; retries=1,req_tier=Some("priority".into()),service_tier=Some("default".into()));
    case!(Completed,None,None,None; req_tier=Some("priority".into()),service_tier=Some("priority".into()),duration_ms=3000);
    for (i, (row, _)) in cases.iter_mut().enumerate() {
        row.account = Some("a".into());
        row.key = Some(format!("case-{i}"));
        assert!(r.record(row.clone()));
    }
    r.flush_blocking().unwrap();
    // Preserve precise latency/cache/throughput arithmetic from the original eight samples.
    let metrics = r
        .summary(SummaryQuery {
            from_ms: base,
            to_ms: base,
            bucket_day: Some(0),
            ..Default::default()
        })
        .await
        .unwrap();
    let t = &metrics.total;
    assert_eq!(
        (
            t.count,
            t.failures,
            t.cancelled,
            t.incomplete,
            t.prewarm_count,
            t.errors
        ),
        (7, 1, 1, 1, 1, 2)
    );
    assert_eq!(
        (t.failure_rate, t.cancel_rate),
        (Some(1.0 / 7.0), Some(1.0 / 7.0))
    );
    assert_eq!(
        (t.stream_ttft_samples, t.duration_samples, t.tps_samples),
        (5, 7, 2)
    );
    assert_eq!(
        (t.stream_ttft_p50_ms, t.stream_ttft_p90_ms),
        (Some(200), Some(400))
    );
    assert!((t.generation_tps.unwrap() - 80.0 / 3.0).abs() < 1e-9);
    assert_eq!(
        (
            t.usage_samples,
            t.cache_samples,
            t.cache_input_tokens,
            t.input_tokens
        ),
        (6, 5, 1510, 1710)
    );
    assert!((t.cache_ratio.unwrap() - 1200.0 / 1510.0).abs() < 1e-9);

    let query = SummaryQuery {
        from_ms: base,
        to_ms: now_ms(),
        group_by: vec![Dim::Key],
        bucket_day: Some(0),
        bucket_hour: true,
        ..Default::default()
    };
    let summary = r.summary(query.clone()).await.unwrap();
    let rows = r
        .recent(RecentQuery {
            limit: 100,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(
        summary.buckets.as_ref().unwrap().len(),
        2,
        "empty hours are omitted"
    );
    for (row, (outcome, class, problem, cause)) in &cases {
        let actual = rows
            .iter()
            .find(|x| x.request_id == format!("{:016x}", row.id))
            .unwrap();
        let group = summary
            .groups
            .iter()
            .find(|g| g.group["key"].as_deref() == row.key.as_deref())
            .unwrap();
        assert_eq!(
            group.usage_samples,
            u64::from(row.input_tokens.is_some() || row.output_tokens.is_some()),
            "missing vs zero usage: {row:?}"
        );
        assert_eq!(
            (
                actual.outcome,
                actual.failure_class,
                actual.problem,
                actual.cause
            ),
            (*outcome, *class, *problem, *cause),
            "{row:?}"
        );
    }
    for outcome in [
        Outcome::Completed,
        Outcome::Failed,
        Outcome::Cancelled,
        Outcome::Incomplete,
        Outcome::Unknown,
        Outcome::Prewarm,
    ] {
        let expected = cases.iter().filter(|(_, e)| e.0 == outcome).count() as u64;
        let q = RecentQuery {
            outcome: Some(outcome),
            limit: 100,
            ..Default::default()
        };
        assert_eq!(
            r.recent_count(q.clone()).await.unwrap(),
            expected,
            "{outcome:?}"
        );
        assert_eq!(r.recent(q).await.unwrap().len() as u64, expected);
    }
    let business = cases
        .iter()
        .filter(|(_, e)| e.0 != Outcome::Prewarm)
        .count() as u64;
    assert_eq!(summary.total.count, business);
    assert_eq!(
        r.recent_count(RecentQuery {
            exclude_prewarm: true,
            ..Default::default()
        })
        .await
        .unwrap(),
        business
    );
    assert_eq!(
        r.recent_count(RecentQuery {
            exclude_prewarm: true,
            outcome: Some(Outcome::Prewarm),
            ..Default::default()
        })
        .await
        .unwrap(),
        0
    );
    let no_usage = cases
        .iter()
        .filter(|(r, e)| {
            matches!(e.0, Outcome::Completed | Outcome::Incomplete)
                && r.input_tokens.is_none()
                && r.output_tokens.is_none()
        })
        .count() as u64;
    assert_eq!(summary.total.no_usage, no_usage);
    let json = serde_json::to_value(&summary).unwrap();
    for (field, outcome) in [
        ("failures", Outcome::Failed),
        ("cancelled", Outcome::Cancelled),
        ("incomplete", Outcome::Incomplete),
        ("unknown", Outcome::Unknown),
        ("prewarm_count", Outcome::Prewarm),
    ] {
        let expected = cases.iter().filter(|(_, e)| e.0 == outcome).count() as u64;
        assert_eq!(json["total"][field], expected, "{field}");
    }

    for field in [
        "count",
        "errors",
        "failures",
        "upstream_failures",
        "cancelled",
        "incomplete",
        "unknown",
        "prewarm_count",
        "usage_samples",
        "input_tokens",
        "output_tokens",
        "cached_tokens",
        "reasoning_tokens",
    ] {
        let sum = |items: &serde_json::Value| {
            items
                .as_array()
                .unwrap()
                .iter()
                .map(|x| x[field].as_i64().unwrap())
                .sum::<i64>()
        };
        assert_eq!(
            sum(&json["groups"]),
            json["total"][field].as_i64().unwrap(),
            "group {field}"
        );
        assert_eq!(
            sum(&json["buckets"]),
            json["total"][field].as_i64().unwrap(),
            "bucket {field}"
        );
    }
    for field in [
        "retried",
        "switched",
        "downgraded",
        "no_usage",
        "cache_samples",
        "cache_input_tokens",
        "tps_samples",
    ] {
        let sum: i64 = json["groups"]
            .as_array()
            .unwrap()
            .iter()
            .map(|x| x[field].as_i64().unwrap())
            .sum();
        assert_eq!(sum, json["total"][field].as_i64().unwrap(), "{field}");
    }
    assert_eq!(
        summary.total.upstream_failure_rate,
        Some(summary.total.upstream_failures as f64 / business as f64)
    );
    let buckets = summary.buckets.as_ref().unwrap();
    for bucket in buckets {
        let mut durations: Vec<_> = cases
            .iter()
            .filter(|(r, e)| {
                e.0 != Outcome::Prewarm && r.ts_ms() >= bucket.start_ms && r.ts_ms() < bucket.end_ms
            })
            .map(|(r, _)| r.duration_ms)
            .collect();
        durations.sort_unstable();
        for (pct, actual) in [
            (0.5, bucket.duration_p50_ms),
            (0.9, bucket.duration_p90_ms),
            (0.99, bucket.duration_p99_ms),
        ] {
            let expected = (!durations.is_empty())
                .then(|| durations[((durations.len() as f64 * pct).ceil() as usize) - 1]);
            match (actual, expected) {
                (Some(a), Some(e)) => assert!(a == e || a.abs_diff(e) * 100 < e, "{a} vs {e}"),
                _ => assert_eq!(actual, expected),
            }
        }
    }
    for class in FAILURE_CLASSES.iter().copied().chain(["bogus"]) {
        let expected = cases.iter().filter(|(_, e)| e.1 == Some(class)).count() as u64;
        assert_eq!(
            r.recent_count(RecentQuery {
                failure_class: Some(class.into()),
                ..Default::default()
            })
            .await
            .unwrap(),
            expected
        );
        assert_eq!(
            r.recent_count(RecentQuery {
                failure_class: Some(class.into()),
                outcome: Some(Outcome::Completed),
                ..Default::default()
            })
            .await
            .unwrap(),
            0
        );
    }
    for exclude_prewarm in [false, true] {
        let s = r
            .summary(SummaryQuery {
                exclude_prewarm,
                total_only: true,
                ..query.clone()
            })
            .await
            .unwrap();
        assert!(s.groups.is_empty());
        assert_eq!(s.total.no_usage, no_usage);
    }
    let empty = r
        .summary(SummaryQuery {
            filters: Filters {
                model: vec!["absent".into()],
                ..Default::default()
            },
            ..query
        })
        .await
        .unwrap();
    assert_eq!(
        (
            empty.total.failure_rate,
            empty.total.cancel_rate,
            empty.total.cache_ratio,
            empty.total.generation_tps
        ),
        (None, None, None, None)
    );
    assert_eq!(empty.total.stream_ttft_p50_ms, None);
    assert_eq!(empty.buckets, Some(vec![]));
    r.shutdown();
}

#[tokio::test]
async fn key_account_cap_filter_counts_only_exact_block_codes_per_key() {
    let d = tempfile::tempdir().unwrap();
    let r = Recorder::open(&cfg(d.path())).unwrap();
    let t = now_ms() - 1000;
    for (key, code, status, endpoint) in [
        ("rin", Some("key_account_cap"), 429, "responses"),
        ("rin", Some("key_account_cap"), 429, "responses"),
        ("rin", Some("key_account_cap"), 429, PREWARM_ENDPOINT),
        ("rin", Some("rate_limit_exceeded"), 429, "responses"),
        ("rin", Some("usage_limit"), 429, "responses"),
        ("bot", Some("key_account_cap"), 429, "responses"),
        ("bot", None, 200, "responses"),
        ("other", Some("rate_limit_exceeded"), 429, PREWARM_ENDPOINT),
    ] {
        let transport = if endpoint == PREWARM_ENDPOINT {
            Transport::Ws
        } else {
            Transport::Http
        };
        let mut row = Record::new(r.ids.next_at(t), transport, endpoint);
        row.status = status;
        row.key = Some(key.to_string());
        row.error = code.map(str::to_string);
        row.err_source = code.map(|e| {
            if e == "key_account_cap" {
                "local"
            } else {
                "upstream"
            }
        });
        assert!(r.record(row));
    }
    r.flush_blocking().unwrap();
    let q = SummaryQuery {
        from_ms: t - 1,
        to_ms: t + 1,
        group_by: vec![Dim::Key],
        bucket_day: Some(0),
        ..Default::default()
    };
    let normal = r.summary(q.clone()).await.unwrap();
    assert_eq!(normal.total.count, 6);
    assert_eq!(normal.total.prewarm_count, 2);
    assert_eq!(normal.total.failures, 5);
    assert_eq!(normal.total.key_cap_count, 4);
    let blocked = SummaryQuery {
        error: Some("key_account_cap".into()),
        ..q
    };
    let s = r.summary(blocked.clone()).await.unwrap();
    assert_eq!(s.total.count, 4);
    assert_eq!(s.total.prewarm_count, 1);
    assert_eq!(s.buckets.as_ref().unwrap()[0].count, 4);
    assert_eq!(
        s.total.failure_classes,
        std::collections::BTreeMap::from([("quota", 4)])
    );
    assert_eq!(s.total.upstream_failures, 0);
    let counts: std::collections::BTreeMap<_, _> = s
        .groups
        .iter()
        .map(|g| (g.group["key"].as_deref().unwrap(), g.count))
        .collect();
    assert_eq!(
        counts,
        std::collections::BTreeMap::from([("bot", 1), ("rin", 3)])
    );
    let business_only = r
        .summary(SummaryQuery {
            exclude_prewarm: true,
            ..blocked
        })
        .await
        .unwrap();
    assert_eq!(business_only.total.count, 3);
    assert_eq!(business_only.total.prewarm_count, 0);
    r.shutdown();
}

#[tokio::test]
async fn rollup_matches_raw_through_reload_late_insert_partial_purge_and_duplicates() {
    let d = tempfile::tempdir().unwrap();
    let r = Recorder::open_as(
        &UsageConfig {
            retention_days: 0,
            batch_size: 7,
            ..cfg(d.path())
        },
        "dev-test",
    )
    .unwrap();
    let hour = crate::rollup::HOUR;
    let base = hour * 600;
    let mk = |ms: i64, i: i64| {
        let mut x = Record::new(
            (ms << SEQ_BITS) + i,
            Transport::Sse,
            if i % 13 == 0 {
                PREWARM_ENDPOINT
            } else {
                "responses"
            },
        );
        x.account = Some("a".into());
        x.key = Some(if i % 2 == 0 { "dev" } else { "dev-test" }.into());
        x.model = Some("gpt-6.2-sol".into());
        x.status = if i % 5 == 0 { 500 } else { 200 };
        x.input_tokens = Some(1000);
        x.cached_tokens = Some(if i % 2 == 0 { 1100 } else { 200 });
        x.output_tokens = Some(i * 2);
        x.cache_write_tokens = Some(10);
        x.ttft_ms = Some(100 + i as u32);
        x.duration_ms = 10_000;
        x
    };
    for i in 0..120 {
        let x = mk(base + i * hour / 40, i);
        r.record_blocking(x.clone());
        r.record_blocking(x);
    }
    r.flush_blocking().unwrap();
    let q = SummaryQuery {
        from_ms: base + hour / 2,
        to_ms: base + hour * 5 / 2,
        bucket_day: Some(480),
        bucket_hour: true,
        group_by: vec![Dim::Account],
        ..Default::default()
    };
    let raw = |q: &SummaryQuery| {
        let c = crate::schema::open_ro(r.path()).unwrap();
        crate::summary::query(
            &c,
            q,
            &r.prices(),
            &mut crate::credits::CreditSnapshot::new(),
            None,
            false,
        )
        .unwrap()
    };
    let expected = raw(&q);
    assert_eq!(expected.total.usage_samples, 81);
    for _ in 0..2 {
        let mut got = r.summary(q.clone()).await.unwrap();
        // Floating-point additions occur in different orders only for monetary totals.
        for (a, b) in std::iter::once((&mut got.total, &expected.total))
            .chain(got.groups.iter_mut().zip(&expected.groups))
        {
            assert!((a.credits.unwrap() - b.credits.unwrap()).abs() < 1e-12);
            a.credits = b.credits;
        }
        assert_eq!(got, expected);
    }
    for rate in [2, 4] {
        r.set_prices(
            PriceTable::parse(&format!(
                "[[model]]\nmodel='gpt-6.2-sol'\nin={rate}.0\ncache=0.25\nout=2.0"
            ))
            .unwrap(),
        );
        for exclude in [true, false] {
            let q = SummaryQuery {
                exclude_prewarm: exclude,
                ..q.clone()
            };
            let g = r.summary(q.clone()).await.unwrap().total;
            let direct = raw(&q).total;
            assert!((g.cost_usd.unwrap() - direct.cost_usd.unwrap()).abs() < 1e-12);
            assert!((g.credits.unwrap() - direct.credits.unwrap()).abs() < 1e-12);
            let u = r
                .account_usage_24h(q.from_ms, q.to_ms, exclude)
                .await
                .unwrap();
            let a = &u["a"];
            assert_eq!(
                (a.requests, a.errors, a.input_tokens, a.output_tokens),
                (g.count, g.errors, g.input_tokens, g.output_tokens)
            );
            assert!((a.cost_usd.unwrap() - g.cost_usd.unwrap()).abs() < 1e-12);
        }
    }
    r.record_blocking(mk(base + hour + 1, 200));
    r.flush_blocking().unwrap();
    assert_eq!(r.summary(q.clone()).await.unwrap().total.usage_samples, 82);
    let scope = r.scope_values(65).await.unwrap();
    assert_eq!(scope[0][0].count, 65);
    assert_eq!(scope[0][0].last_ms, base + 119 * hour / 40);
    assert_eq!(scope[1].iter().map(|x| x.count).sum::<u64>(), 65);
    purge_db(r.path(), base + hour + 2, 17).unwrap();
    assert_eq!(r.summary(q.clone()).await.unwrap().total.usage_samples, 60);
    assert_eq!(r.scope_values(200).await.unwrap()[0][0].count, 79);
    let [accounts, models, keys, instances] =
        r.scope_values_in_range(None, None, None).await.unwrap();
    assert_eq!(accounts[0].count, 79);
    assert_eq!(
        [models, keys, instances],
        r.scope_values(200).await.unwrap()
    );
    let filtered = SummaryQuery {
        filters: Filters {
            instance: vec!["dev".into()],
            exact_instance: true,
            ..Default::default()
        },
        ..q.clone()
    };
    assert_eq!(r.summary(filtered).await.unwrap().total.count, 0);

    // The interior is unchanged, but the last partial hour gained another row
    // at the inclusive upper bound. Moving that bound back must drop both rows.
    r.record_blocking(mk(q.to_ms, 201));
    r.flush_blocking().unwrap();
    assert_eq!(r.summary(q.clone()).await.unwrap().total.usage_samples, 61);
    let shifted = SummaryQuery {
        to_ms: q.to_ms - 1,
        ..q.clone()
    };
    assert_eq!(r.summary(shifted).await.unwrap().total.usage_samples, 59);

    // A long-context rule applies per request, including in the complete hour.
    r.set_prices(
        PriceTable::parse(
            "[[model]]\nmodel='gpt-6.2-sol'\nin=4.0\ncache=0.25\nout=2.0\n\
             long={threshold=900, in_x=2.0, out_x=2.0}",
        )
        .unwrap(),
    );
    let expected = raw(&q).total.cost_usd.unwrap();
    let accounts = r
        .account_usage_24h(q.from_ms, q.to_ms, false)
        .await
        .unwrap();
    assert!((accounts["a"].cost_usd.unwrap() - expected).abs() < 1e-12);
    assert_eq!(r.summary(q).await.unwrap().total.cost_usd, Some(expected));
    r.shutdown();
}

#[tokio::test]
async fn image_rollup_matches_raw_without_reading_requests() {
    use crate::rollup::HOUR;
    use ImageModalityState::{Conflict, Known, UnknownModality};
    let dir = tempfile::tempdir().unwrap();
    let r = Recorder::open(&cfg(dir.path())).unwrap();
    let base = (now_ms() / HOUR - 2) * HOUR;
    let model = "gpt-image-2";
    let prices = PriceTable::parse("[[model]]\nmodel='gpt-image-2'\nin=1\nout=2").unwrap();
    r.set_prices(prices.clone());
    for (i, state) in [
        ImageModalityState::None,
        Known,
        UnknownModality,
        Conflict,
        Known,
        Known,
        Known,
        Known,
    ]
    .into_iter()
    .enumerate()
    {
        let mut row = Record::new(
            (base + i as i64) << SEQ_BITS,
            Transport::Sse,
            if i == 6 {
                PREWARM_ENDPOINT
            } else {
                "responses"
            },
        );
        row.account = Some("acct".into());
        row.model = Some(model.into());
        row.key = Some(if i == 7 { "other" } else { "mine" }.into());
        if i == 4 {
            row.resp_model = Some("gpt-image-2.5-flare".into());
        }
        row.status = 200;
        row.input_tokens = Some(1_000_000);
        row.output_tokens = Some(1_000_000);
        row.duration_ms = 100 + i as u32;
        row.ttft_ms = Some(10 + i as u32);
        if i != 0 {
            row.image_usage = Some(ImageUsage {
                state,
                tokens: ImageTokens {
                    img_in: (state != UnknownModality).then_some(1_000_000),
                    img_cached: Some(0),
                    img_out: Some(1_000_000),
                },
            });
        }
        assert!(r.record(row));
        // Merge into an existing histogram after other states were written.
        if i == 4 {
            r.flush_blocking().unwrap();
        }
    }
    r.flush_blocking().unwrap();
    let c = crate::schema::open_write(r.path()).unwrap();
    let facts = || -> (i64, i64, i64, i64, i64) {
        c.query_row(
            "SELECT sum(raw_pricing),count(*),sum(price_model!=0),sum(img_in),sum(img_out)
             FROM hourly_rollup",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .unwrap()
    };
    assert_eq!(facts(), (0, 7, 1, 6_000_000, 7_000_000));
    let q = SummaryQuery {
        from_ms: base,
        to_ms: base + HOUR - 1,
        bucket_day: Some(0),
        bucket_hour: true,
        group_by: vec![Dim::Account, Dim::Model, Dim::Key],
        filters: Filters {
            model: vec!["missing".into(), model.into()],
            exact_model: true,
            key: vec!["mine".into(), "other".into()],
            exact_key: true,
            key_scope: Some("mine".into()),
            ..Default::default()
        },
        ..Default::default()
    };
    let raw = |q: &SummaryQuery| {
        crate::summary::query(
            &c,
            q,
            &r.prices(),
            &mut crate::credits::CreditSnapshot::new(),
            None,
            false,
        )
        .unwrap()
    };
    let expected = raw(&q);
    assert_eq!(expected.groups.len(), 1);
    let t = &expected.total;
    assert_eq!((t.count, t.prewarm_count, t.duration_samples), (6, 1, 6));
    assert_eq!((t.cost_usd, t.unknown_price), (Some(155.), 2));
    assert_eq!((t.credits, t.unknown_credits), (Some(3225.), 3));
    assert_eq!(r.summary(q.clone()).await.unwrap(), expected);
    let [_, scoped, keys, _] = r
        .scope_values_in_range(None, None, Some("mine".into()))
        .await
        .unwrap();
    assert_eq!(
        (scoped.len(), scoped[0].count, scoped[0].last_ms),
        (1, 7, base + 6)
    );
    assert_eq!((keys.len(), keys[0].value.as_str()), (1, "mine"));
    let [all, ..] = r.scope_values(100).await.unwrap();
    assert_eq!((all.len(), all[0].count, all[0].last_ms), (1, 8, base + 7));

    // Reject any read of requests, even a scan that would return the right answer.
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
    let mut only_hours = crate::schema::open_read(r.path()).unwrap();
    only_hours
        .authorizer(Some(|ctx: AuthContext<'_>| match ctx.action {
            AuthAction::Read {
                table_name: "requests",
                ..
            } => Authorization::Deny,
            _ => Authorization::Allow,
        }))
        .unwrap();
    assert!(only_hours.prepare("SELECT id FROM requests").is_err());
    assert_eq!(
        crate::summary::summary(&only_hours, &q, &prices).unwrap(),
        expected
    );
    let usage =
        crate::summary::account_usage(&only_hours, &prices, q.from_ms, q.to_ms, false).unwrap();
    assert_eq!(
        (usage["acct"].requests, usage["acct"].cost_usd),
        (7, Some(193.))
    );

    purge_db(r.path(), base + 1, 10).unwrap();
    assert_eq!(facts(), (0, 6, 1, 6_000_000, 7_000_000));
    assert_eq!(r.summary(q.clone()).await.unwrap(), raw(&q));
    r.shutdown();
}

#[test]
fn compare_keeps_both_interiors_hot() {
    use crate::rollup::HOUR;
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
    let dir = tempfile::tempdir().unwrap();
    let r = Recorder::open(&cfg(dir.path())).unwrap();
    let start = 1000 * HOUR;
    for ms in [start, start + HOUR] {
        rec(&r, ms, "a", "model", 1, 10, 1);
    }
    r.flush_blocking().unwrap();
    let mut rates = crate::credits::CreditSnapshot::new();
    for hot in [false, true] {
        let mut c = crate::schema::open_ro(r.path()).unwrap();
        if hot {
            c.authorizer(Some(|ctx: AuthContext<'_>| match ctx.action {
                AuthAction::Read {
                    table_name: "hourly_rollup",
                    ..
                } => Authorization::Deny,
                _ => Authorization::Allow,
            }))
            .unwrap();
        }
        for (from_ms, total_only) in [(start + HOUR, false), (start, true)] {
            let q = SummaryQuery {
                from_ms,
                to_ms: from_ms + HOUR - 1,
                total_only,
                ..Default::default()
            };
            let result =
                crate::summary::query(&c, &q, &r.prices(), &mut rates, Some(&r.summaries), true)
                    .unwrap();
            assert_eq!(result.total.count, 1);
        }
    }
    r.shutdown();
}

#[test]
fn compare_shares_the_group_budget_and_releases_stale_tables() {
    use crate::rollup::HOUR;
    let dir = tempfile::tempdir().unwrap();
    let r = Recorder::open(&cfg(dir.path())).unwrap();
    let start = 1000 * HOUR;
    for i in 0..512 {
        rec(&r, start, "a", &format!("model-{i}"), 1, 10, 1);
    }
    r.flush_blocking().unwrap();
    let c = crate::schema::open_ro(r.path()).unwrap();
    let mut rates = crate::credits::CreditSnapshot::new();
    let mut run = |from_ms, total_only| {
        let q = SummaryQuery {
            from_ms,
            to_ms: from_ms + HOUR - 1,
            total_only,
            ..Default::default()
        };
        crate::summary::query(&c, &q, &r.prices(), &mut rates, Some(&r.summaries), true).unwrap();
        r.summaries.lock().unwrap().each_ref().map(Option::is_some)
    };
    // The dashboard's 512 groups plus its total exhaust the original budget.
    assert_eq!(run(start - HOUR, true), [false, true]);
    assert_eq!(run(start, false), [true, false]);
    assert_eq!(run(start - HOUR, true), [true, false]);
    // A stale dashboard must neither pin an old price table nor block a new slot.
    r.set_prices(PriceTable::default());
    assert_eq!(run(start - HOUR, true), [false, true]);
    r.shutdown();
}

#[test]
fn compare_alternates_periods_after_writes_repricing_and_purge() {
    use crate::{
        credits::{CreditSnapshot, CreditTable},
        rollup::HOUR,
    };
    let dir = tempfile::tempdir().unwrap();
    let r = Recorder::open(&cfg(dir.path())).unwrap();
    let now = 1000 * HOUR + 100;
    let current = SummaryQuery {
        from_ms: now - 24 * HOUR + 1,
        to_ms: now,
        bucket_day: Some(0),
        ..Default::default()
    };
    let previous = SummaryQuery {
        from_ms: current.from_ms - 24 * HOUR,
        to_ms: current.from_ms - 1,
        total_only: true,
        ..Default::default()
    };
    let insert = |ms: i64, millions: i64| {
        // Preserve original ingress time even for a late backfill.
        let mut x = Record::new(ms << SEQ_BITS, Transport::Ws, "responses");
        x.account = Some("a".into());
        x.model = Some("compare-test".into());
        x.status = 200;
        x.input_tokens = Some(millions * 1_000_000);
        assert!(r.record(x));
        r.flush_blocking().unwrap();
    };
    let prices = |rate| {
        PriceTable::parse(&format!(
            "[[model]]\nmodel='compare-test'\nin={rate}\nout=1"
        ))
        .unwrap()
    };
    let rates = |rate| {
        Arc::new(
            CreditTable::parse(&format!(
                "[models.compare-test]\ninput={rate}\ncached=1\noutput=2\nspeed='standard_fast'"
            ))
            .unwrap(),
        )
    };
    let check = |table: &Arc<CreditTable>, totals: [(f64, f64); 2]| {
        let c = crate::schema::open_ro(r.path()).unwrap();
        let query = |q, cached: bool| {
            // Pin a local override, without racing the process-wide credit table.
            let mut snapshot = CreditSnapshot::new();
            snapshot.table = table.clone();
            crate::summary::query(
                &c,
                q,
                &r.prices(),
                &mut snapshot,
                cached.then_some(&r.summaries),
                cached,
            )
            .unwrap()
        };
        for i in [0, 1, 0, 1, 1, 0, 0] {
            let q = [&current, &previous][i];
            let got = query(q, true);
            assert_eq!(got, query(q, false));
            assert_eq!(got.groups.is_empty(), q.total_only);
            assert_eq!(
                (got.total.cost_usd, got.total.credits),
                (Some(totals[i].0), Some(totals[i].1))
            );
        }
    };
    insert(now - 40 * HOUR, 2);
    insert(now - 4 * HOUR, 1);
    r.set_prices(prices(2));
    let first = rates(5);
    check(&first, [(2., 5.), (4., 10.)]);
    insert(now, 3);
    check(&first, [(8., 20.), (4., 10.)]);
    insert(now - 30 * HOUR, 4);
    check(&first, [(8., 20.), (12., 30.)]);
    r.set_prices(prices(3));
    check(&first, [(12., 20.), (18., 30.)]);
    let second = rates(7);
    check(&second, [(12., 28.), (18., 42.)]);
    assert_eq!(purge_db(r.path(), now - 35 * HOUR, 1).unwrap(), 1);
    check(&second, [(12., 28.), (12., 28.)]);
    r.shutdown();
}

#[tokio::test]
async fn mixed_hour_pricing_keeps_per_request_charges_and_histograms() {
    use crate::rollup::HOUR;
    let dir = tempfile::tempdir().unwrap();
    let r = Recorder::open(&cfg(dir.path())).unwrap();
    let start = 1000 * HOUR;
    let sol = "gpt-6.2-sol";
    r.set_prices(PriceTable::parse(
        "[[model]]\nmodel='gpt-6.2-sol'\nin=2\nout=4\nlong={threshold=1000000,in_x=2.0,out_x=3.0}"
    ).unwrap());
    // Millions of tokens. Each pair shares a rollup key. USD / credits per row:
    for (i, (hour, model, input, output)) in [
        (0, sol, 1, 0),           // 2 / 50 (sum of inputs exceeds threshold, neither row does)
        (0, sol, 1, 1),           // 6 / 300
        (1, sol, 1, 0),           // 2 / 50
        (1, sol, 2, 1),           // 20 / 350 (only this row is long)
        (2, sol, 1, -1),          // 2 / 50 (raw_pricing: clamp for billing, retain signed totals)
        (2, sol, 1, 1),           // 6 / 300
        (3, "gpt-image-2", 2, 1), // 5+8+30 / 125+200+750
        (4, "unlisted", 1, 1),    // unknown for both
    ]
    .into_iter()
    .enumerate()
    {
        let mut x = Record::new(
            r.ids.next_at(start + hour * HOUR),
            Transport::Ws,
            "responses",
        );
        x.status = 200;
        x.account = Some(if model == sol { "a" } else { "b" }.into());
        x.model = Some(model.into());
        x.input_tokens = Some(input * 1_000_000);
        x.output_tokens = Some(output * 1_000_000);
        x.ttft_ms = Some(1 + i as u32);
        x.duration_ms = 10 * (1 + i as u32);
        if model == "gpt-image-2" {
            x.image_usage = Some(ImageUsage {
                state: ImageModalityState::Known,
                tokens: ImageTokens {
                    img_in: Some(1_000_000),
                    img_cached: Some(0),
                    img_out: Some(1_000_000),
                },
            });
        }
        assert!(r.record(x));
    }
    r.flush_blocking().unwrap();
    let q = SummaryQuery {
        from_ms: start,
        to_ms: start + 5 * HOUR - 1,
        bucket_day: Some(0),
        bucket_hour: true,
        group_by: vec![Dim::Account],
        ..Default::default()
    };
    let got = r.summary(q.clone()).await.unwrap();
    let t = &got.total;
    assert_eq!(
        (t.count, t.usage_samples, t.input_tokens, t.output_tokens),
        (8, 8, 10_000_000, 4_000_000)
    );
    // Isolate raw_pricing so the earlier long request cannot force a full
    // rescan and hide a missing per-row clamp in the third hour.
    let tail = SummaryQuery {
        from_ms: start + 2 * HOUR,
        total_only: true,
        ..q.clone()
    };
    let tail_total = r.summary(tail.clone()).await.unwrap().total;
    assert_eq!(
        (tail_total.cost_usd, tail_total.credits),
        (Some(51.), Some(1425.))
    );
    let tail_accounts = r
        .account_usage_24h(tail.from_ms, tail.to_ms, false)
        .await
        .unwrap();
    assert_eq!(tail_accounts["a"].cost_usd, Some(8.));
    assert_eq!(
        (t.cost_usd, t.unknown_price, t.credits, t.unknown_credits),
        (Some(81.), 1, Some(2175.), 1)
    );
    assert_eq!(
        (
            t.duration_samples,
            t.duration_p50_ms,
            t.duration_p90_ms,
            t.duration_p99_ms
        ),
        (8, Some(40), Some(80), Some(80))
    );
    assert_eq!(
        (
            t.stream_ttft_samples,
            t.stream_ttft_p50_ms,
            t.stream_ttft_p90_ms,
            t.stream_ttft_p99_ms
        ),
        (8, Some(4), Some(8), Some(8))
    );
    assert_eq!(
        got.buckets
            .as_ref()
            .unwrap()
            .iter()
            .map(|b| (b.count, b.cost_usd, b.unknown_price))
            .collect::<Vec<_>>(),
        [
            (2, Some(8.), 0),
            (2, Some(22.), 0),
            (2, Some(8.), 0),
            (1, Some(43.), 0),
            (1, None, 1)
        ]
    );
    let accounts = r
        .account_usage_24h(q.from_ms, q.to_ms, false)
        .await
        .unwrap();
    assert_eq!(accounts.len(), 2);
    for (id, n, input, out, usd) in [
        ("a", 6, 7_000_000, 2_000_000, 38.),
        ("b", 2, 3_000_000, 2_000_000, 43.),
    ] {
        assert_eq!(
            accounts[id],
            AccountUsage {
                requests: n,
                input_tokens: input,
                output_tokens: out,
                cost_usd: Some(usd),
                errors: 0
            }
        );
    }
    let c = crate::schema::open_ro(r.path()).unwrap();
    assert_eq!(
        got,
        crate::summary::query(
            &c,
            &q,
            &r.prices(),
            &mut crate::credits::CreditSnapshot::new(),
            None,
            false
        )
        .unwrap()
    );
    r.shutdown();
}

#[test]
fn nonlinear_pricing_reads_only_affected_hours_and_dimensions() {
    use crate::rollup::HOUR;
    let dir = tempfile::tempdir().unwrap();
    let r = Recorder::open(&cfg(dir.path())).unwrap();
    let start = 1000 * HOUR;
    r.set_prices(
        PriceTable::parse(
            "[[model]]\nmodel='alias'\nin=2\nout=4\nlong={threshold=1000000,in_x=2.0,out_x=3.0}",
        )
        .unwrap(),
    );
    let mut linear = Vec::new();
    for (hour, key, input, cached, write, is_linear) in [
        (0, "x", Some(2), 0, 0, false),
        (0, "x", Some(1), 0, 0, false),
        (0, "y", Some(1), 0, 0, true), // same hour, different key
        (1, "x", Some(1), -1, 0, false),
        (1, "x", Some(1), 1, -1, false),
        (1, "x", None, 1, 0, false),   // no usage sample
        (2, "x", Some(1), 0, 0, true), // same key, gap between affected hours
        (3, "x", Some(2), 0, 0, false),
        (3, "x", Some(1), 0, 0, false),
    ] {
        let id = r.ids.next_at(start + hour * HOUR);
        let mut x = Record::new(id, Transport::Ws, "responses");
        x.status = 200;
        x.account = Some("a".into());
        x.model = Some("alias".into());
        x.resp_model = Some("gpt-6.2-sol".into());
        x.key = Some(key.into());
        x.input_tokens = input.map(|n| n * 1_000_000);
        x.cached_tokens = Some(cached * 1_000_000);
        x.cache_write_tokens = Some(write * 1_000_000);
        x.duration_ms = 10;
        assert!(r.record(x));
        if is_linear {
            linear.push(id);
        }
    }
    r.flush_blocking().unwrap();
    let c = rusqlite::Connection::open(r.path()).unwrap();
    let q = SummaryQuery {
        from_ms: start,
        to_ms: start + 4 * HOUR - 1,
        bucket_day: Some(480),
        bucket_hour: true,
        group_by: vec![Dim::Key, Dim::Model, Dim::Tier, Dim::Instance, Dim::Account],
        ..Default::default()
    };
    let query = |q: &SummaryQuery, rollup| {
        crate::summary::query(
            &c,
            q,
            &r.prices(),
            &mut crate::credits::CreditSnapshot::new(),
            None,
            rollup,
        )
        .unwrap()
    };
    let expected = query(&q, false);
    // Make a raw read of either unaffected bill fail, keeping both rollups intact.
    for id in linear {
        c.execute("UPDATE requests SET in_tok='linear' WHERE id=?", [id])
            .unwrap();
    }
    assert_eq!(query(&q, true), expected);
    let accounts =
        crate::summary::account_usage(&c, &r.prices(), q.from_ms, q.to_ms, false).unwrap();
    assert_eq!(accounts["a"].cost_usd, expected.total.cost_usd);
    assert_eq!(accounts["a"].input_tokens, expected.total.input_tokens);
    assert_eq!(
        query(
            &SummaryQuery {
                total_only: true,
                ..q
            },
            true
        )
        .total,
        expected.total
    );
    r.shutdown();
}

#[test]
fn deferred_bills_preserve_unpriced_image_and_prewarm_samples() {
    use crate::rollup::HOUR;
    let dir = tempfile::tempdir().unwrap();
    let r = Recorder::open(&cfg(dir.path())).unwrap();
    let start = 1000 * HOUR;
    r.set_prices(PriceTable::parse("[[model]]\nmodel='alias'\nin=1\nout=2").unwrap());
    for (i, output) in [1, 2, -1].into_iter().enumerate() {
        let image = output > 0;
        let endpoint = if image { "images" } else { PREWARM_ENDPOINT };
        let mut x = Record::new(r.ids.next_at(start + i as i64), Transport::Ws, endpoint);
        x.account = Some("a".into());
        x.status = 200;
        x.model = Some(if image { "alias" } else { "unlisted" }.into());
        x.input_tokens = Some(1_000_000);
        x.output_tokens = Some(output * 1_000_000);
        if image {
            x.resp_model = Some("gpt-image-2".into());
            x.image_usage = Some(ImageUsage {
                state: ImageModalityState::Known,
                tokens: ImageTokens {
                    img_in: Some(1_000_000),
                    img_cached: Some(0),
                    img_out: Some(1_000_000),
                },
            });
        }
        assert!(r.record(x));
    }
    r.flush_blocking().unwrap();
    let c = crate::schema::open_ro(r.path()).unwrap();
    for exclude_prewarm in [false, true] {
        let q = SummaryQuery {
            from_ms: start,
            to_ms: start + HOUR - 1,
            bucket_day: Some(0),
            exclude_prewarm,
            ..Default::default()
        };
        let s = crate::summary::summary(&c, &q, &r.prices()).unwrap();
        let raw = crate::summary::query(
            &c,
            &q,
            &r.prices(),
            &mut crate::credits::CreditSnapshot::new(),
            None,
            false,
        )
        .unwrap();
        assert_eq!(s, raw);
        assert_eq!(s.total.cost_usd, Some(38.));
        assert_eq!(s.total.unknown_price, if exclude_prewarm { 1 } else { 2 });
        assert_eq!(s.total.credits, Some(2150.));
        let accounts =
            crate::summary::account_usage(&c, &r.prices(), q.from_ms, q.to_ms, exclude_prewarm)
                .unwrap();
        assert_eq!(accounts["a"].cost_usd, s.total.cost_usd);
    }
    r.shutdown();
}
