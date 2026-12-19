use super::*;

/// RUSTSEC-2026-0459 / CVE-2026-119375: the bundled SQLite must be 3.54.0 or newer.
#[test]
fn bundled_sqlite_has_wal_page_size_fix() {
    let dir = tempfile::tempdir().unwrap();
    let c = crate::schema::open_rw(&dir.path().join("u.db")).unwrap();
    let v: String = c
        .query_row("SELECT sqlite_version()", [], |r| r.get(0))
        .unwrap();
    let n: Vec<u32> = v.split('.').map(|p| p.parse().unwrap()).collect();
    assert!(n[0] > 3 || (n[0] == 3 && n[1] >= 54), "SQLite {v} < 3.54.0");
    assert_eq!(v, rusqlite::version());
}

#[test]
fn broad_scope_contains_has_no_bind_variable_limit() {
    // A broad fragment can match more names than SQLite's variable limit.
    // Keep user text in bound data, not generated SQL placeholders or literals.
    let mut db = rusqlite::Connection::open_in_memory().unwrap();
    crate::schema::migrate(&mut db).unwrap();
    let tx = db.transaction().unwrap();
    {
        let mut label = tx
            .prepare("INSERT INTO labels(id,name) VALUES (?,?)")
            .unwrap();
        let mut row = tx.prepare("INSERT INTO requests(id,model,transport,status,retries,switches,duration_ms) VALUES (?,?,1,200,0,0,1)").unwrap();
        for i in 1..=33_000i64 {
            label
                .execute(rusqlite::params![i, format!("model-{i}")])
                .unwrap();
            row.execute(rusqlite::params![(1000 << SEQ_BITS) + i, i])
                .unwrap();
        }
    }
    tx.commit().unwrap();
    let filters = Filters {
        model: vec!["MODEL-".into()],
        ..Default::default()
    };
    let q = RecentQuery {
        filters: filters.clone(),
        ..Default::default()
    };
    assert_eq!(crate::filter::recent_count(&db, &q).unwrap(), 33_000);
    let sum = crate::summary::summary(
        &db,
        &SummaryQuery {
            filters,
            to_ms: 2000,
            total_only: true,
            ..Default::default()
        },
        &PriceTable::default(),
    )
    .unwrap();
    assert_eq!(sum.total.count, 33_000);
    // Exact internal lookups (errors, sessions, prices etc.) were not broadened.
    assert_eq!(crate::filter::label_id(&db, "model-1").unwrap(), Some(1));
    assert_eq!(crate::filter::label_id(&db, "MODEL-1").unwrap(), None);
    assert_eq!(crate::filter::label_id(&db, "model-").unwrap(), None);
}

#[test]
fn ids_are_time_ordered_and_unique() {
    let g = RequestIds::default();
    let a = g.next_at(1000);
    let b = g.next_at(1000);
    let c = g.next_at(999); // clock went backwards: still increasing
    assert!(a < b && b < c);
    assert_eq!(a >> SEQ_BITS, 1000);
}

#[test]
fn read_snapshot_keeps_labels_and_rows_together_during_write() {
    let d = tempfile::tempdir().unwrap();
    let r = Recorder::open(&cfg(d.path())).unwrap();
    let reader = crate::schema::open_ro(r.path()).unwrap();
    // Pin the snapshot before the writer creates new dictionary ids and rows.
    let labels: i64 = reader
        .query_row("SELECT count(*) FROM labels", [], |row| row.get(0))
        .unwrap();
    assert_eq!(labels, 0);
    let now = now_ms();
    qrec(&r, now, "new-account", "new-key", 10, 25.0, now / 1000 + 60);
    r.flush_blocking().unwrap(); // Writer commits while the reader is still open.
    let prices = PriceTable::default();
    assert!(
        crate::records::recent(&reader, &RecentQuery::default(), &prices)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        crate::summary::summary(&reader, &SummaryQuery::default(), &prices)
            .unwrap()
            .total
            .count,
        0
    );
    assert!(
        crate::quota::quota(&reader, &mut crate::cycles::Read::test(&prices), now)
            .unwrap()
            .is_empty()
    );
    drop(reader);

    let fresh = crate::schema::open_ro(r.path()).unwrap();
    let rows = crate::records::recent(&fresh, &RecentQuery::default(), &prices).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].account.as_deref(), Some("new-account"));
    assert_eq!(rows[0].key.as_deref(), Some("new-key"));
    assert_eq!(rows[0].model.as_deref(), Some("m"));
    assert_eq!(
        crate::summary::summary(&fresh, &SummaryQuery::default(), &prices)
            .unwrap()
            .total
            .count,
        1
    );
    assert_eq!(
        crate::quota::quota(&fresh, &mut crate::cycles::Read::test(&prices), now)
            .unwrap()
            .len(),
        1
    );
    drop(fresh);
    r.shutdown();
}

#[test]
fn model_mismatch_rule() {
    assert_eq!(model_mismatch(Some("gpt-5.5"), None), None);
    assert_eq!(model_mismatch(Some("gpt-5.5"), Some("")), None);
    assert_eq!(
        model_mismatch(Some("gpt-5.5"), Some("gpt-5.5")),
        Some(false)
    );
    assert_eq!(
        model_mismatch(Some("GPT-5.5"), Some("gpt-5.5")),
        Some(false)
    );
    assert_eq!(
        model_mismatch(Some("gpt-5.5"), Some("gpt-5.5-2026-09-30")),
        Some(false)
    );
    assert_eq!(
        model_mismatch(Some("gpt-5.5"), Some("gpt-5.6-luna")),
        Some(true)
    );
    assert_eq!(model_mismatch(None, Some("gpt-5.5")), Some(true));
    assert_eq!(
        model_mismatch(Some("gpt-5.5"), Some("gpt-5.5-mini")),
        Some(true)
    );
}

#[tokio::test]
async fn models_since_lists_models_with_tokens() {
    let d = tempfile::tempdir().unwrap();
    let r = Recorder::open_as(&cfg(d.path()), "h").unwrap();
    let t0 = now_ms() - 1000;
    let mk = |model: &str, tokens: bool| {
        let mut x = Record::new(r.ids.next_at(t0), Transport::Sse, "responses");
        x.model = Some(model.into());
        x.status = 200;
        if tokens {
            x.input_tokens = Some(10);
            x.output_tokens = Some(1);
        }
        x
    };
    assert!(r.record(mk("Gpt-A", true)));
    assert!(r.record(mk("gpt-a", true)));
    assert!(r.record(mk("err-only", false)));
    assert!(r.record(mk("gpt-b", true)));
    r.flush_blocking().unwrap();
    assert_eq!(r.models_since(0).await.unwrap(), vec!["gpt-a", "gpt-b"]);
    assert!(r.models_since(now_ms() + 1000).await.unwrap().is_empty());
    r.shutdown();
}

#[tokio::test]
async fn thread_filter_resolves_fragments_counts_and_uses_index() {
    let d = tempfile::tempdir().unwrap();
    let r = Recorder::open_as(&cfg(d.path()), "h").unwrap();
    let t0 = now_ms() - 10_000;
    // UUIDv7-like: the two sessions share their leading (timestamp) chars.
    let a = "019a2b3c-4d5e-7f00-8a1b-aaaa11112222";
    let b = "019a2b3c-4d5e-7f00-8a1b-bbbb33334444";
    let mk = |thread: Option<&str>, status: u16, dt: i64| {
        let mut x = Record::new(r.ids.next_at(t0 + dt), Transport::Sse, "responses");
        x.status = status;
        x.account = Some("alice".into());
        x.thread_id = thread.map(str::to_string);
        x.turn_id = thread.map(|_| format!("turn-{dt}"));
        x
    };
    for (i, (t, st)) in [
        (Some(a), 200),
        (Some(a), 502),
        (Some(a), 200),
        (Some(b), 200),
        (None, 200),
    ]
    .into_iter()
    .enumerate()
    {
        assert!(r.record(mk(t, st, i as i64)));
    }
    r.flush_blocking().unwrap();
    // Exact id, unique fragment (any position, case-insensitive, pasted short form).
    assert_eq!(
        r.resolve_thread(a.into()).await.unwrap(),
        ThreadMatch::Exact(a.into())
    );
    assert_eq!(
        r.resolve_thread("aaaa1111".into()).await.unwrap(),
        ThreadMatch::Exact(a.into())
    );
    assert_eq!(
        r.resolve_thread(" …BBBB3333 ".into()).await.unwrap(),
        ThreadMatch::Exact(b.into())
    );
    // Shared prefix is ambiguous; short, unknown or odd input matches nothing.
    assert_eq!(
        r.resolve_thread("019a2b3c".into()).await.unwrap(),
        ThreadMatch::Ambiguous
    );
    assert_eq!(
        r.resolve_thread("aaaa111".into()).await.unwrap(),
        ThreadMatch::None
    );
    assert_eq!(
        r.resolve_thread("cccc9999".into()).await.unwrap(),
        ThreadMatch::None
    );
    assert_eq!(
        r.resolve_thread("aaaa%111".into()).await.unwrap(),
        ThreadMatch::None
    );
    // A label that is not a thread (an account id) is not a session.
    let acct = r
        .recent(RecentQuery {
            limit: 1,
            ..Default::default()
        })
        .await
        .unwrap()[0]
        .account
        .clone()
        .unwrap();
    assert_eq!(r.resolve_thread(acct).await.unwrap(), ThreadMatch::None);
    let q = |t: &str| RecentQuery {
        thread: Some(t.into()),
        limit: 10,
        ..Default::default()
    };
    let rows = r.recent(q(a)).await.unwrap();
    assert_eq!(rows.len(), 3);
    assert!(rows.iter().all(|x| x.thread_id.as_deref() == Some(a)));
    assert!(rows.windows(2).all(|w| w[0].request_id > w[1].request_id));
    assert_eq!(r.recent_count(q(a)).await.unwrap(), 3);
    assert_eq!(r.recent_count(q("nope")).await.unwrap(), 0);
    // Composes with the problem counts and other filters.
    let c = r.problem_counts(q(a)).await.unwrap();
    assert_eq!((c.all, c.error), (3, 1));
    let ok = RecentQuery {
        outcome: Some(Outcome::Completed),
        ..q(a)
    };
    assert_eq!(r.recent_count(ok).await.unwrap(), 2);
    // The plan uses the partial index rather than scanning the id range.
    let c = crate::schema::open_ro(&d.path().join("u.db")).unwrap();
    let tid = c
        .query_row("SELECT id FROM threads WHERE name=?1", [a], |r| {
            r.get::<_, i64>(0)
        })
        .unwrap();
    let plan: Vec<String> = c
        .prepare(
            "EXPLAIN QUERY PLAN SELECT id FROM requests \
             WHERE id BETWEEN 0 AND 9223372036854775807 AND thread = ?1 ORDER BY id DESC",
        )
        .unwrap()
        .query_map([tid], |x| x.get::<_, String>(3))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert!(
        plan.iter().any(|p| p.contains("requests_thread")),
        "{plan:?}"
    );
    r.shutdown();
}

#[tokio::test]
async fn problem_filters_counts_and_rows_agree_with_classify() {
    use problem::{classify, matches, Facts};
    let d = tempfile::tempdir().unwrap();
    let r = Recorder::open_as(&cfg(d.path()), "h").unwrap();
    // Before any label exists: everything zero, nothing matches.
    let empty = r.problem_counts(RecentQuery::default()).await.unwrap();
    assert_eq!(empty, ProblemCounts::zero());
    assert_eq!(empty.causes["error"]["gateway"], 0);
    let base = now_ms();
    let errors: [(Option<&str>, Option<&'static str>, Option<u16>); 20] = [
        (None, None, None),
        (Some("usage_limit_reached"), Some("upstream"), Some(429)),
        (Some("all_quota_exhausted"), Some("local"), None),
        (Some("rate_limited"), Some("upstream"), Some(429)),
        (Some("upstream_status"), Some("upstream"), Some(500)),
        (Some("upstream_status"), Some("upstream"), Some(401)),
        (
            Some("invalid_encrypted_content"),
            Some("upstream"),
            Some(400),
        ),
        (Some("connect"), Some("network"), None),
        (Some("proxy_connect"), Some("network"), None),
        (Some("upstream_error_event"), Some("stream"), None),
        (Some("rate_limit_exceeded"), Some("stream"), None),
        (Some("context_length_exceeded"), Some("stream"), None),
        (
            Some("websocket_connection_limit_reached"),
            Some("stream"),
            None,
        ),
        (Some("all_cooling"), Some("local"), None),
        (Some("bad_request"), Some("local"), None),
        (Some("mystery"), None, None),
        (Some("client_closed"), Some("client"), None),
        (Some("idle_timeout"), Some("client"), None),
        (Some("observation_incomplete"), Some("local"), None),
        (Some("observation_incomplete"), Some("upstream"), None),
    ];
    let mut facts = vec![];
    for endpoint in ["responses", PREWARM_ENDPOINT] {
        for &(error, source, up) in &errors {
            // Prewarm rows only need to stay out of business counts: one status and
            // two reasons keep the list under one page.
            let statuses: &[u16] = if endpoint == PREWARM_ENDPOINT {
                &[200, 502]
            } else {
                &[200, 429, 502]
            };
            for &status in statuses {
                let reasons: &[Option<&str>] = if endpoint == PREWARM_ENDPOINT {
                    &[None, Some("max_output_tokens")]
                } else {
                    &[
                        None,
                        Some("max_output_tokens"),
                        Some("interrupted"),
                        Some("content_filter"),
                    ]
                };
                for &incomplete in reasons {
                    for (retries, switches) in [(0u32, 0u32), (1, 0), (0, 1)] {
                        facts.push((
                            endpoint, status, error, source, up, incomplete, retries, switches,
                        ));
                    }
                }
            }
        }
    }
    let mut ids = std::collections::HashMap::new();
    for &(endpoint, status, error, source, up, incomplete, retries, switches) in &facts {
        let mut row = Record::new(r.ids.next_at(base), Transport::Sse, endpoint);
        row.status = status;
        row.error = error.map(str::to_owned);
        row.err_source = source;
        row.upstream_status = up;
        row.incomplete = incomplete.map(str::to_owned);
        row.retries = retries;
        row.switches = switches;
        let f = Facts {
            status,
            error,
            source,
            upstream_status: up,
            endpoint: Some(endpoint),
            incomplete,
            retries,
            switches,
        };
        ids.insert(format!("{:016x}", row.id), classify(&f));
        assert!(r.record(row));
    }
    r.flush_blocking().unwrap();
    let all = r
        .recent(RecentQuery {
            limit: 10_000,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(all.len(), facts.len());
    for row in &all {
        let c = &ids[&row.request_id];
        assert_eq!(
            (
                row.problem,
                row.cause,
                row.upstream_fault,
                row.rescued,
                &row.next
            ),
            (c.problem, c.cause, c.upstream_fault, c.rescued, &c.next),
            "row {row:?}"
        );
    }
    let mut pairs: Vec<(Problem, Option<&str>)> = vec![];
    for p in Problem::ALL {
        pairs.push((p, None));
        for c in p.causes() {
            pairs.push((p, Some(*c)));
        }
    }
    let counts = r.problem_counts(RecentQuery::default()).await.unwrap();
    assert_eq!(counts.all, facts.len() as u64);
    for (p, cause) in pairs {
        let want: std::collections::BTreeSet<_> = ids
            .iter()
            .filter(|(_, c)| matches(c, p, cause))
            .map(|(id, _)| id.clone())
            .collect();
        let q = RecentQuery {
            problem: Some(p),
            cause: cause.map(str::to_owned),
            limit: 10_000,
            ..Default::default()
        };
        let got: std::collections::BTreeSet<_> = r
            .recent(q.clone())
            .await
            .unwrap()
            .into_iter()
            .map(|x| x.request_id)
            .collect();
        assert_eq!(got, want, "problem={} cause={cause:?}", p.name());
        assert_eq!(r.recent_count(q).await.unwrap(), want.len() as u64);
        let n = want.len() as u64;
        match (p, cause) {
            (Problem::All, None) => assert_eq!(counts.all, n),
            (Problem::Error, None) => assert_eq!(counts.error, n),
            (Problem::Upstream, None) => assert_eq!(counts.upstream, n),
            (Problem::Unfinished, None) => assert_eq!(counts.unfinished, n),
            (_, Some(c)) => assert_eq!(counts.causes[p.name()][c], n, "{} {c}", p.name()),
        }
        if p != Problem::All {
            assert!(n > 0, "problem={} cause={cause:?} has no sample", p.name());
        }
    }
    // The chips partition as the design says.
    let causes = |p: &str| counts.causes[p].values().sum::<u64>();
    assert_eq!(causes("error"), counts.error);
    assert_eq!(causes("upstream"), counts.upstream);
    assert_eq!(causes("unfinished"), counts.unfinished);
    // Counts follow the other filters; prewarm is excluded on request.
    let no_prewarm = r
        .problem_counts(RecentQuery {
            exclude_prewarm: true,
            ..Default::default()
        })
        .await
        .unwrap();
    let business = facts.iter().filter(|f| f.0 != PREWARM_ENDPOINT).count();
    assert_eq!(no_prewarm.all, business as u64);
    assert_eq!(no_prewarm.error, counts.error);
    let only_retried = r
        .problem_counts(RecentQuery {
            retried: true,
            problem: Some(Problem::Error),
            cause: Some("quota".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(
        only_retried.all,
        facts.iter().filter(|f| f.6 > 0 || f.7 > 0).count() as u64,
        "problem/cause are ignored by the counts"
    );
    // Combined with the legacy failure_class, both apply.
    assert_eq!(
        r.recent_count(RecentQuery {
            failure_class: Some("quota".into()),
            problem: Some(Problem::Upstream),
            ..Default::default()
        })
        .await
        .unwrap(),
        ids.values()
            .filter(|c| c.cause == Some("quota") && c.upstream_fault)
            .count() as u64
    );
    r.shutdown();
}

#[tokio::test]
async fn keyset_preserves_same_millisecond_rows_and_ignores_late_higher_ids() {
    let d = tempfile::tempdir().unwrap();
    let r = Recorder::open_as(
        &UsageConfig {
            retention_days: 0,
            ..cfg(d.path())
        },
        "h",
    )
    .unwrap();
    let base = now_ms();
    let mut rows: Vec<_> = (0..4)
        .map(|_| {
            let mut x = Record::new(r.ids.next_at(base), Transport::Sse, "responses");
            x.status = 200;
            x
        })
        .collect();
    let late = rows.remove(2);
    let expected: Vec<_> = rows
        .iter()
        .rev()
        .map(|r| format!("{:016x}", r.id))
        .collect();
    for x in rows {
        assert!(r.record(x));
    }
    r.flush_blocking().unwrap();
    let q = RecentQuery {
        limit: 2,
        since_ms: Some(base),
        before_ms: Some(base + 1),
        ..Default::default()
    };
    let first = r.recent(q.clone()).await.unwrap();
    assert_eq!(
        first.iter().map(|r| &r.request_id).collect::<Vec<_>>(),
        expected[..2].iter().collect::<Vec<_>>()
    );
    // No error/source labels exist yet: NULL must never match the missing-label sentinel.
    assert_eq!(
        r.recent_count(RecentQuery {
            outcome: Some(Outcome::Completed),
            ..q.clone()
        })
        .await
        .unwrap(),
        3
    );
    assert_eq!(
        r.recent_count(RecentQuery {
            outcome: Some(Outcome::Cancelled),
            ..q.clone()
        })
        .await
        .unwrap(),
        0
    );
    let detail = r
        .record_by_id(i64::from_str_radix(&expected[0], 16).unwrap())
        .await
        .unwrap()
        .unwrap();
    assert!(!detail.has_detail);
    assert_eq!(detail, first[0]);
    assert!(r.record_by_id(0).await.unwrap().is_none());
    assert!(r.record(late));
    let mut newer = Record::new(r.ids.next_at(base + 1), Transport::Sse, "responses");
    newer.status = 200;
    assert!(r.record(newer));
    r.flush_blocking().unwrap();
    let second = r
        .recent(RecentQuery {
            before_id: Some(i64::from_str_radix(&first[1].request_id, 16).unwrap()),
            ..q.clone()
        })
        .await
        .unwrap();
    assert_eq!(second.len(), 1);
    assert_eq!(second[0].request_id, expected[2]);
    assert_eq!(
        r.recent_count(q).await.unwrap(),
        4,
        "late completions become visible on refresh; new starts stay outside the fixed window"
    );
    r.shutdown();
}

#[test]
fn stream_error_codes_classify_by_meaning() {
    use crate::problem::{classify, Facts};
    let c = |e: &str| {
        classify(&Facts {
            status: 200,
            error: Some(e),
            source: Some("stream"),
            endpoint: Some("responses"),
            ..Default::default()
        })
    };
    let rl = c("rate_limit_exceeded");
    assert_eq!(
        (rl.outcome, rl.cause),
        (Outcome::Failed, Some("rate_limit"))
    );
    assert_eq!(rl.next, vec!["cooldown"]);
    let trl = c("turn_rate_limit_exceeded");
    assert_eq!(
        (trl.outcome, trl.cause),
        (Outcome::Failed, Some("rate_limit"))
    );
    assert_eq!(
        failure_class(200, Some("turn_rate_limit_exceeded"), Some("stream"), None),
        "rate_limit"
    );
    let rq = c("context_length_exceeded");
    assert_eq!((rq.outcome, rq.cause), (Outcome::Failed, Some("request")));
    assert!(!rq.upstream_fault);
    assert_eq!(
        failure_class(200, Some("invalid_request_error"), Some("stream"), None),
        "request"
    );
    for e in [
        "websocket_connection_limit_reached",
        "previous_response_not_found",
    ] {
        let l = c(e);
        assert_eq!(
            (l.outcome, l.cause),
            (Outcome::Cancelled, Some("reconnect")),
            "{e}"
        );
        assert!(!l.upstream_fault);
    }
    let q = c("usage_limit");
    assert_eq!(q.cause, Some("quota"));
    assert!(q.upstream_fault);
}

#[tokio::test]
async fn drill_down_is_exact_but_search_still_matches_substrings() {
    let dir = tempfile::tempdir().unwrap();
    let r = Recorder::open_as(&cfg(dir.path()), "dev-test").unwrap();
    for name in ["dev", "dev-test"] {
        let mut row = Record::new(r.ids.next(), Transport::Sse, "responses");
        row.model = Some(name.into());
        row.key = Some(name.into());
        r.record_blocking(row);
    }
    r.flush_blocking().unwrap();
    for (exact, expected) in [(false, 2), (true, 1)] {
        let filters = Filters {
            key: vec!["dev".into()],
            model: vec!["dev".into()],
            exact_model: exact,
            exact_key: exact,
            ..Default::default()
        };
        let q = RecentQuery {
            filters: filters.clone(),
            limit: 10,
            ..Default::default()
        };
        assert_eq!(r.recent(q).await.unwrap().len(), expected, "exact={exact}");
        assert_eq!(
            r.summary(SummaryQuery {
                filters,
                ..Default::default()
            })
            .await
            .unwrap()
            .total
            .count,
            expected as u64
        );
    }
    r.shutdown();
}

#[test]
fn full_scope_includes_values_older_than_two_hundred_thousand_rows() {
    use crate::rollup::{Batch, Counts, Sample, HOUR};
    let mut db = rusqlite::Connection::open_in_memory().unwrap();
    crate::schema::migrate(&mut db).unwrap();
    db.execute_batch("INSERT INTO labels VALUES(1,'retired'),(2,'current')")
        .unwrap();
    // Seed the two hourly projections together without writing 200,001 raw fixtures.
    let mut batch = Batch::default();
    for (id, count) in [(1, 1), (2, 200_000)] {
        let hour = HOUR * id;
        batch.add(
            Sample {
                id: (hour + 123) << SEQ_BITS,
                key: [hour, id, id, id, id, 0, 0, 0, 0],
                counts: Counts {
                    req_count: count,
                    ..Default::default()
                },
                latency: [None; 3],
            },
            hour + 123,
        );
    }
    batch.flush(&db).unwrap();
    let recent = crate::records::scope_values(&db, 200_000).unwrap();
    assert_eq!(recent[0].len(), 1);
    for field in crate::records::scope_values_in_range(&db, None, None, None).unwrap() {
        assert_eq!(field.len(), 2);
        assert_eq!(field[0].count, 200_000);
        assert_eq!(field[1].value, "retired");
        assert_eq!(field[1].last_ms, HOUR + 123);
    }
}

#[tokio::test]
async fn scope_values_in_range_match_raw_rows_at_any_bounds() {
    use crate::rollup::HOUR;
    let d = tempfile::tempdir().unwrap();
    let r = Recorder::open_as(
        &UsageConfig {
            retention_days: 0,
            ..cfg(d.path())
        },
        "inst",
    )
    .unwrap();
    let base = HOUR * 900;
    // Prewarm, failed and cancelled rows count like any other request row.
    let rows = [
        (
            base - HOUR + 5,
            "old",
            "m-old",
            "k1",
            "responses",
            200,
            None,
        ),
        (base + 10, "a", "m-a", "k1", PREWARM_ENDPOINT, 200, None),
        (base + HOUR / 2, "a", "m-a", "k2", "responses", 500, None),
        (
            base + HOUR + 7,
            "b",
            "m-b",
            "k1",
            "responses",
            499,
            Some("client_closed"),
        ),
        (
            base + HOUR * 2 - 1,
            "b",
            "m-b",
            "k2",
            "responses",
            200,
            None,
        ),
        (base + HOUR * 2, "c", "m-c", "k1", "responses", 200, None),
        (
            base + HOUR * 3 + 9,
            "late",
            "m-late",
            "k2",
            "responses",
            200,
            None,
        ),
    ];
    for (i, (ms, acct, model, key, ep, status, error)) in rows.iter().enumerate() {
        let mut x = Record::new((ms << SEQ_BITS) + i as i64, Transport::Sse, ep);
        x.account = Some((*acct).into());
        x.model = Some((*model).into());
        x.key = Some((*key).into());
        x.status = *status;
        x.error = error.map(Into::into);
        r.record_blocking(x);
    }
    r.flush_blocking().unwrap();
    let values = |v: &[crate::ScopeValue]| v.iter().map(|x| x.value.clone()).collect::<Vec<_>>();
    let expect = |from: i64, to: i64, key: Option<&str>| {
        let mut want: [std::collections::HashMap<&str, (u64, i64)>; 2] = Default::default();
        for (ms, acct, model, k, ..) in rows {
            if ms >= from && ms <= to && key.is_none_or(|key| key == k) {
                for (m, v) in want.iter_mut().zip([acct, model]) {
                    let e = m.entry(v).or_default();
                    e.0 += 1;
                    e.1 = e.1.max(ms);
                }
            }
        }
        want
    };
    let windows = [
        // Partial head hour, a full interior hour and a partial tail hour.
        (base + 5, base + HOUR * 2 + 1),
        // Exactly one full hour: rollup only.
        (base + HOUR, base + HOUR * 2 - 1),
        // Sub-hour span inside one hour, inclusive at both ends.
        (base + HOUR / 2, base + HOUR + 7),
        (base + HOUR + 8, base + HOUR * 2 - 2),
        // Several complete hours plus a partial tail.
        (base - HOUR, base + HOUR * 3 + 9),
        (base + HOUR * 4, base + HOUR * 5),
    ];
    for (from, to) in windows {
        for key in [None, Some("k1"), Some("k2")] {
            let got = r
                .scope_values_in_range(Some(from), Some(to), key.map(Into::into))
                .await
                .unwrap();
            let want = expect(from, to, key);
            for (g, w) in [&got[0], &got[1]].into_iter().zip(&want) {
                assert_eq!(g.len(), w.len(), "{from}..{to} {key:?}: {g:?}");
                for v in g {
                    assert_eq!(w[v.value.as_str()], (v.count, v.last_ms), "{v:?}");
                }
            }
            let keys = values(&got[2]);
            assert!(
                keys.iter().all(|k| key.is_none_or(|key| key == k)),
                "{keys:?}"
            );
            let any = want[0].values().map(|v| v.0).sum::<u64>();
            assert_eq!(
                values(&got[3]),
                if any > 0 {
                    vec!["inst".to_owned()]
                } else {
                    vec![]
                }
            );
        }
    }
    // Interior hour by the rollup: the cancelled row and the row 1 ms before the hour end.
    let full = r
        .scope_values_in_range(Some(base + HOUR), Some(base + HOUR * 2 - 1), None)
        .await
        .unwrap();
    assert_eq!(values(&full[1]), ["m-b"]);
    assert_eq!(full[1][0].count, 2);
    // Open ends cover all retained rows; reversed bounds are empty.
    let all = r.scope_values_in_range(None, None, None).await.unwrap();
    assert_eq!(all[1].len(), 5);
    assert_eq!(
        values(
            &r.scope_values_in_range(Some(base + HOUR * 3), None, None)
                .await
                .unwrap()[1]
        ),
        ["m-late"]
    );
    assert_eq!(
        values(
            &r.scope_values_in_range(None, Some(base - 1), None)
                .await
                .unwrap()[1]
        ),
        ["m-old"]
    );
    let none = r
        .scope_values_in_range(Some(base + 1), Some(base), None)
        .await
        .unwrap();
    assert!(none.iter().all(Vec::is_empty));
    r.shutdown();
}

#[test]
fn full_hour_counts_read_only_rollups_for_supported_filters() {
    use crate::rollup::HOUR;
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
    let dir = tempfile::tempdir().unwrap();
    let r = Recorder::open_as(&cfg(dir.path()), "edge-west").unwrap();
    let at = 1000 * HOUR;
    for (endpoint, tier) in [
        ("responses", None),
        ("responses", Some("priority")),
        (PREWARM_ENDPOINT, None),
    ] {
        let mut row = Record::new(r.ids.next_at(at + 1), Transport::Ws, endpoint);
        row.account = Some("a".into());
        row.model = Some("m-plus".into());
        row.key = Some("dev".into());
        row.service_tier = tier.map(Into::into);
        row.status = 200;
        assert!(r.record(row));
    }
    r.flush_blocking().unwrap();
    let mut c = crate::schema::open_ro(r.path()).unwrap();
    c.authorizer(Some(|ctx: AuthContext<'_>| match ctx.action {
        AuthAction::Read {
            table_name: "requests",
            ..
        } => Authorization::Deny,
        _ => Authorization::Allow,
    }))
    .unwrap();
    let mut q = RecentQuery {
        since_ms: Some(at),
        before_ms: Some(at + HOUR),
        tier: Some("standard".into()),
        filters: Filters {
            account: vec!["a".into()],
            model: vec!["M".into()],
            key: vec!["ev".into()],
            key_scope: Some("dev".into()),
            instance: vec!["WEST".into()],
            ..Default::default()
        },
        ..Default::default()
    };
    for (exclude, outcome, expected) in [
        (false, None, 2),
        (true, None, 1),
        (false, Some(Outcome::Prewarm), 1),
        (true, Some(Outcome::Prewarm), 0),
    ] {
        q.exclude_prewarm = exclude;
        q.outcome = outcome;
        assert_eq!(crate::filter::recent_count(&c, &q).unwrap(), expected);
        assert_eq!(crate::filter::problem_counts(&c, &q).unwrap().all, expected);
    }
    r.shutdown();
}

/// Check every keyset page, including the empty tail. The expected IDs are in
/// insertion order, so even two starts in the same millisecond remain distinct.
async fn check_pages(r: &Recorder, mut q: RecentQuery, ids: &[i64]) {
    q.limit = 2;
    let mut expected = ids.iter().rev();
    loop {
        let (total, rows) = r.records_page(q.clone()).await.unwrap();
        assert_eq!(total, ids.len() as u64, "{q:?}");
        let page: Vec<_> = expected.by_ref().take(q.limit).collect();
        assert_eq!(rows.len(), page.len(), "{q:?}");
        for (row, id) in rows.iter().zip(&page) {
            assert_eq!(row.request_id, format!("{id:016x}"), "{q:?}");
        }
        let Some(&&last) = page.last() else { break };
        q.before_id = Some(last);
    }
}

#[tokio::test]
async fn records_page_counts_complete_and_partial_hours_without_cursor() {
    use crate::rollup::HOUR;
    let dir = tempfile::tempdir().unwrap();
    let r = Recorder::open_as(&cfg(dir.path()), "edge-west").unwrap();
    let end = 1000 * HOUR;
    let day = 24 * HOUR;
    let mut ids = vec![];
    for offset in [
        -30 * day - 1,
        -30 * day,
        -7 * day,
        -day,
        -day + 1,
        -2 * HOUR,
        -2 * HOUR,
        -HOUR,
        -1,
        0,
        1,
    ] {
        let id = r.ids.next_at(end + offset);
        let i = ids.len();
        ids.push(id);
        let mut x = Record::new(
            id,
            Transport::Ws,
            if i == 5 {
                PREWARM_ENDPOINT
            } else {
                "responses"
            },
        );
        x.account = Some(if i == 6 { "ab" } else { "a" }.into());
        x.key = Some(if i == 7 { "dev-extra" } else { "dev" }.into());
        x.model = Some(if i == 8 { "m-plus" } else { "m" }.into());
        x.status = if i == 4 { 503 } else { 200 };
        if matches!(i, 3 | 4 | 6 | 7 | 8) {
            x.service_tier = Some("priority".into());
        }
        assert!(r.record(x));
    }
    r.flush_blocking().unwrap();
    for (days, first) in [(1, 3), (7, 2), (30, 1)] {
        let q = RecentQuery {
            since_ms: Some(end - days * day),
            before_ms: Some(end),
            ..Default::default()
        };
        check_pages(&r, q.clone(), &ids[first..9]).await;
        check_pages(
            &r,
            RecentQuery {
                since_ms: Some(end - days * day + 1),
                before_ms: Some(end + 1),
                ..q
            },
            &ids[first + 1..10],
        )
        .await;
    }
    let mut q = RecentQuery {
        since_ms: Some(end - day + 1),
        before_ms: Some(end + 1),
        exclude_prewarm: true,
        ..Default::default()
    };
    check_pages(&r, q.clone(), &[ids[4], ids[6], ids[7], ids[8], ids[9]]).await;
    q.filters = Filters {
        account: vec!["a".into(), "a".into(), "absent".into()],
        model: vec!["M".into(), "m".into()],
        key: vec!["DEV".into(), "dev-extra".into()],
        key_scope: Some("dev".into()),
        instance: vec!["WEST".into(), "east".into()],
        ..Default::default()
    };
    check_pages(&r, q.clone(), &[ids[4], ids[8], ids[9]]).await;
    q.filters.exact_model = true;
    check_pages(&r, q.clone(), &[ids[4], ids[9]]).await;
    q.filters.exact_model = false;
    q.filters.exact_instance = true;
    check_pages(&r, q.clone(), &[]).await;
    q.filters.instance = vec!["edge-west".into()];
    q.tier = Some("fast".into());
    check_pages(&r, q.clone(), &[ids[4], ids[8]]).await;
    q.errors_only = true;
    check_pages(&r, q.clone(), &[ids[4]]).await;
    q.errors_only = false;
    q.outcome = Some(Outcome::Failed);
    check_pages(&r, q.clone(), &[ids[4]]).await;
    q.filters.key = vec!["dev-extra".into()];
    check_pages(&r, q, &[]).await;
    r.shutdown();
}

#[tokio::test]
async fn problem_counts_across_edges_fallbacks_and_split_hour_purge() {
    use crate::rollup::HOUR;
    let dir = tempfile::tempdir().unwrap();
    let r = Recorder::open(&cfg(dir.path())).unwrap();
    let base = 1000 * HOUR;
    let start = base - 10;
    let end = base + HOUR + 10;
    // The complete hour contains both rescued and ordinary successes, and
    // failures with the same source that must fall in different problem chips.
    let mut ids = vec![];
    for (at, code, source) in [
        (start - 1, "connect", "network"), // outside
        (start, "", ""),                   // retry
        (start + 1, "usage_limit_reached", "upstream"),
        (base, "", ""), // switch
        (base + 1, "rate_limit_exceeded", "stream"),
        (base + 2, "context_length_exceeded", "stream"),
        (base + 3, "upstream_status", "upstream"),
        (base + 4, "connect", "network"),
        (base + 5, "all_cooling", "local"),
        (base + 6, "upstream_error_event", "stream"),
        (base + 7, "client_closed", "client"),
        (base + 8, "websocket_connection_limit_reached", "stream"),
        (base + 9, "", ""),  // truncated
        (base + 10, "", ""), // filtered
        (base + 11, "observation_incomplete", "local"),
        (base + 12, "connect", "network"), // prewarm
        (base + 13, "", ""),               // ordinary
        (end - 1, "connect", "network"),
        (end, "connect", "network"), // outside
    ] {
        let i = ids.len();
        let id = r.ids.next_at(at);
        ids.push(id);
        let mut x = Record::new(
            id,
            Transport::Ws,
            if i == 15 {
                PREWARM_ENDPOINT
            } else {
                "responses"
            },
        );
        x.status = 200;
        x.error = (!code.is_empty()).then(|| code.into());
        x.err_source = (!source.is_empty()).then_some(source);
        x.retries = u32::from(matches!(i, 1 | 7 | 10 | 15));
        x.switches = u32::from(i == 3);
        x.incomplete = match i {
            12 => Some("max_output_tokens".into()),
            13 => Some("content_filter".into()),
            _ => None,
        };
        if matches!(i, 1 | 7 | 17) {
            x.thread_id = Some("session-a".into());
        }
        assert!(r.record(x));
    }
    r.flush_blocking().unwrap();
    let q = RecentQuery {
        since_ms: Some(start),
        before_ms: Some(end),
        ..Default::default()
    };
    let mut expected = ProblemCounts {
        all: 17,
        error: 8,
        upstream: 8,
        unfinished: 5,
        causes: [
            (
                "error",
                [
                    ("quota", 1),
                    ("rate_limit", 1),
                    ("request", 1),
                    ("upstream", 1),
                    ("network", 2),
                    ("gateway", 1),
                    ("stream", 1),
                ]
                .into(),
            ),
            ("upstream", [("rescued", 2), ("unrescued", 6)].into()),
            (
                "unfinished",
                [
                    ("client_closed", 1),
                    ("reconnect", 1),
                    ("truncated", 1),
                    ("content_filter", 1),
                    ("unconfirmed", 1),
                ]
                .into(),
            ),
        ]
        .into(),
    };
    assert_eq!(r.problem_counts(q.clone()).await.unwrap(), expected);
    for (cause, rows) in [
        ("rescued", &[1, 3][..]),
        ("unrescued", &[2, 4, 6, 7, 9, 17][..]),
    ] {
        let filtered = RecentQuery {
            problem: Some(Problem::Upstream),
            cause: Some(cause.into()),
            ..q.clone()
        };
        check_pages(
            &r,
            filtered.clone(),
            &rows.iter().map(|&i| ids[i]).collect::<Vec<_>>(),
        )
        .await;
        // Selecting a chip or paging must not narrow the other chips.
        assert_eq!(
            r.problem_counts(RecentQuery {
                before_id: Some(ids[3]),
                ..filtered
            })
            .await
            .unwrap(),
            expected
        );
    }
    let business = RecentQuery {
        exclude_prewarm: true,
        ..q.clone()
    };
    expected.all -= 1;
    assert_eq!(r.problem_counts(business.clone()).await.unwrap(), expected);
    let mut subset = ProblemCounts {
        all: 2,
        error: 2,
        upstream: 2,
        ..ProblemCounts::zero()
    };
    subset.causes.get_mut("error").unwrap().insert("network", 2);
    subset
        .causes
        .get_mut("upstream")
        .unwrap()
        .insert("unrescued", 2);
    let error = RecentQuery {
        error: Some("connect".into()),
        ..business.clone()
    };
    check_pages(&r, error.clone(), &[ids[7], ids[17]]).await;
    assert_eq!(r.problem_counts(error).await.unwrap(), subset);
    subset.all = 3;
    subset.upstream = 3;
    subset
        .causes
        .get_mut("upstream")
        .unwrap()
        .insert("rescued", 1);
    let thread = RecentQuery {
        thread: Some("session-a".into()),
        ..q.clone()
    };
    check_pages(&r, thread.clone(), &[ids[1], ids[7], ids[17]]).await;
    assert_eq!(r.problem_counts(thread).await.unwrap(), subset);

    assert_eq!(purge_db(r.path(), base + 3, 2).unwrap(), 6);
    expected.all = 11;
    expected.error = 5;
    expected.upstream = 4;
    for cause in ["quota", "rate_limit", "request"] {
        expected.causes.get_mut("error").unwrap().insert(cause, 0);
    }
    expected
        .causes
        .insert("upstream", [("rescued", 0), ("unrescued", 4)].into());
    assert_eq!(r.problem_counts(business).await.unwrap(), expected);
    check_pages(&r, q, &ids[6..18]).await;
    r.shutdown();
}
