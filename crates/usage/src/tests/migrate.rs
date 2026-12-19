use super::*;
use rusqlite::Connection;

fn fresh() -> Connection {
    let mut c = Connection::open_in_memory().unwrap();
    crate::schema::migrate(&mut c).unwrap();
    c
}
fn verify(c: &Connection) {
    assert_eq!(
        c.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))
            .unwrap(),
        crate::SCHEMA_VERSION
    );
    assert_eq!(c.query_row("SELECT count(*) FROM sqlite_master WHERE name IN ('refusals','occupancy','quota_est_epochs','old_obs')",[],|r|r.get::<_,i64>(0)).unwrap(),0);
    assert_eq!(
        c.prepare("SELECT * FROM request_obs")
            .unwrap()
            .column_count(),
        9
    );
    c.prepare("SELECT outcome,cause,img_in,img_cached,img_out,img_state FROM requests")
        .unwrap();
    c.prepare("SELECT ttft_hist,dur_hist,img_in,img_cached,img_out,
               rescued_count,unrescued_count,reconnect_count,content_filter_count FROM hourly_rollup")
        .unwrap();
    c.prepare("SELECT account,hour_ms,max_sent_ms FROM hourly_send")
        .unwrap();
    let key: String = c.query_row(
        "SELECT group_concat(name, ',' ORDER BY pk) FROM pragma_table_info('hourly_rollup') WHERE pk>0",
        [], |r| r.get(0),
    )
    .unwrap();
    assert_eq!(
        key,
        "hour_ms,account,model,key,instance,tier,prewarm,price_model,img_state"
    );
}

#[test]
fn fresh_v27_and_unsupported_versions() {
    let mut c = fresh();
    verify(&c);
    for version in [1, 15, 23, crate::SCHEMA_VERSION + 1] {
        c.pragma_update(None, "user_version", version).unwrap();
        let error = crate::schema::migrate(&mut c).unwrap_err();
        assert!(error.to_string().contains("v0.8.4"));
        assert_eq!(
            c.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))
                .unwrap(),
            version
        );
    }
}

fn remove_image_columns(c: &Connection) {
    c.execute_batch(
        "ALTER TABLE requests DROP COLUMN img_in;
         ALTER TABLE requests DROP COLUMN img_cached;
         ALTER TABLE requests DROP COLUMN img_out;
         ALTER TABLE requests DROP COLUMN img_state;",
    )
    .unwrap();
}

#[test]
fn v24_preserves_diagnostics_and_backfills_classification_and_rollups_once() {
    let mut c = fresh();
    remove_image_columns(&c);
    c.execute_batch("DROP TABLE hourly_rollup;DROP TABLE hourly_scope;DROP TABLE hourly_send;DROP TABLE cycle_revision;
        ALTER TABLE requests DROP COLUMN outcome; ALTER TABLE requests DROP COLUMN cause;
        CREATE TABLE refusals(id); CREATE TABLE occupancy(id); CREATE TABLE quota_est_epochs(id);
        DROP TABLE request_obs;
        CREATE TABLE request_obs(id INTEGER PRIMARY KEY,up_events INTEGER,response_id TEXT,up_req_id TEXT,down_incomplete INTEGER,
            prep_ms INTEGER,cred_ms INTEGER,hold_ms INTEGER,headers_at_ms INTEGER,send_to_headers_ms INTEGER);
        INSERT INTO request_obs VALUES(1,44,'resp','req',1,0,2,3,4,5);
        INSERT INTO labels VALUES(1,'acct'),(2,'key_account_cap'),(3,'local'),(4,'client_closed'),(5,'prewarm');
        INSERT INTO requests(id,account,transport,status,error,err_source,endpoint,retries,switches,duration_ms,in_tok,attempt_at_ms)
        VALUES (1,1,1,429,2,3,NULL,0,0,80,5,123),(2,1,2,200,4,NULL,NULL,0,0,90,7,124),
        (3,1,1,200,NULL,NULL,5,0,0,50,8,125),(4,1,1,200,NULL,NULL,NULL,0,0,100,10,126);
        PRAGMA user_version=24;").unwrap();
    for _ in 0..2 {
        crate::schema::migrate(&mut c).unwrap();
        verify(&c);
        let obs = crate::observation::read(&c, 1).unwrap().unwrap().obs;
        assert_eq!(
            obs,
            Observation {
                prep_ms: Some(0),
                cred_ms: Some(2),
                hold_ms: Some(3),
                headers_at_ms: Some(4),
                send_to_headers_ms: Some(5),
                response_id: Some("resp".into()),
                upstream_request_id: Some("req".into()),
                down_incomplete: Some(true)
            }
        );
        assert_eq!(
            c.query_row(
                "SELECT outcome,cause,attempt_at_ms FROM requests WHERE id=1",
                [],
                |r| Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?
                ))
            )
            .unwrap(),
            (1, 0, 123)
        );
        let t = crate::summary::summary(&c, &SummaryQuery::default(), &PriceTable::default())
            .unwrap()
            .total;
        assert_eq!(
            (
                t.count,
                t.prewarm_count,
                t.cancelled,
                t.failures,
                t.key_cap_count,
                t.input_tokens,
                t.duration_p50_ms
            ),
            (3, 1, 1, 1, 1, 30, Some(90))
        );
        assert_eq!(
            c.query_row("SELECT max_sent_ms FROM hourly_send", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            126
        );
        let counts = crate::filter::problem_counts(&c, &RecentQuery::default()).unwrap();
        assert_eq!(counts.causes["error"]["quota"], 1);
        assert_eq!(counts.causes["unfinished"]["client_closed"], 1);
    }
}

#[test]
fn v25_keeps_expired_hours_and_retained_requests_without_double_counting() {
    let mut c = fresh();
    c.execute_batch(
        "INSERT INTO labels VALUES(1,'acct'),(2,'model');
         INSERT INTO requests(id,account,model,transport,status,retries,switches,duration_ms,in_tok)
         VALUES(1,1,2,1,200,0,0,80,13),(2,1,2,1,200,0,0,90,17),
               (3600000 << 20,1,2,1,200,0,0,100,19);",
    )
    .unwrap();
    crate::rollup::rebuild(&c, 0, i64::MAX, false).unwrap();
    remove_image_columns(&c);
    // Freeze the original v25 column order and simulate retention of only the second hour.
    c.execute_batch(
        "DELETE FROM requests WHERE id < (3600000 << 20);
         DROP TABLE hourly_send;
         ALTER TABLE hourly_rollup RENAME TO seed;
         CREATE TABLE hourly_rollup AS SELECT
           hour_ms,account,model,key,instance,tier,prewarm,req_count,err_count,fail_count,
           cancel_count,incomplete_count,unknown_count,upstream_fail_count,retried_count,
           switched_count,downgraded_count,no_usage_count,usage_samples,cache_samples,
           tps_samples,key_cap_count,fc_quota,fc_rate_limit,fc_request,fc_upstream,fc_network,
           fc_stream,fc_local,fc_other,in_tok,out_tok,cached_tok,reasoning_tok,cw_tok,
           cache_input_tok,gen_ms,gen_out,stream_gen_ms,stream_gen_out,cache_read,fresh,
           credit_fresh,prewarm_count,raw_pricing,max_input,last_id,ttft_hist,stream_ttft_hist,dur_hist
         FROM seed;
         PRAGMA user_version=25;",
    )
    .unwrap();

    for _ in 0..2 {
        crate::schema::migrate(&mut c).unwrap();
        verify(&c);
        let preserved: i64 = c
            .query_row(
                "SELECT count(*) FROM (SELECT * FROM seed INTERSECT SELECT * FROM hourly_rollup)",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(preserved, 2);
        let retained: i64 = c
            .query_row(
                "SELECT count(*) FROM requests WHERE in_tok=19 AND img_in IS NULL
                 AND img_cached IS NULL AND img_out IS NULL AND img_state=0",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(retained, 1);
        let q = RecentQuery {
            since_ms: Some(0),
            before_ms: Some(7_200_000),
            ..Default::default()
        };
        assert_eq!(crate::filter::recent_count(&c, &q).unwrap(), 1);
        assert_eq!(crate::filter::problem_counts(&c, &q).unwrap().all, 1);
        assert_eq!(
            c.query_row("SELECT max_sent_ms FROM hourly_send", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            3_600_000
        );
        let summary =
            crate::summary::summary(&c, &SummaryQuery::default(), &PriceTable::default()).unwrap();
        assert_eq!(
            (
                summary.total.count,
                summary.total.input_tokens,
                summary.total.duration_p50_ms
            ),
            (3, 49, Some(90))
        );
        assert_eq!(crate::records::scope_values(&c, 3).unwrap()[0][0].count, 3);
        assert_eq!(
            crate::records::scope_values_in_range(&c, None, None, None).unwrap()[1][0].count,
            3
        );
    }
}

#[test]
fn v26_backfills_problem_splits_and_send_bounds_atomically() {
    use crate::rollup::HOUR;
    let mut c = fresh();
    c.execute_batch(
        "INSERT INTO labels VALUES(1,'a'),(2,'stream'),(3,'websocket_connection_limit_reached'),
            (4,'content_filter'),(5,'rate_limit_exceeded'),(6,'b');
         INSERT INTO requests(id,account,transport,status,retries,switches,duration_ms,error,err_source,incomplete,outcome,cause,attempt_at_ms)
         VALUES (1,1,2,200,1,0,50,NULL,NULL,NULL,0,NULL,8000000),
                (2,1,2,200,0,0,60,5,2,NULL,1,1,400),
                (3,1,2,200,0,0,70,3,2,NULL,2,8,NULL),
                (4,1,2,200,0,0,80,NULL,NULL,4,3,10,NULL),
                (5,6,2,200,0,0,90,NULL,NULL,NULL,0,NULL,NULL);
         INSERT INTO request_obs(id,prep_ms,headers_at_ms,send_to_headers_ms)
             VALUES(1,9000000,NULL,NULL),(3,300,601,1),(4,500,NULL,NULL),(5,1,800,2);
         INSERT INTO kv VALUES ('cycle_share_state_v2','{}');"
    ).unwrap();
    crate::rollup::rebuild(&c, 0, i64::MAX, false).unwrap();
    c.execute_batch(
        "DROP TABLE hourly_send;
         ALTER TABLE hourly_rollup DROP COLUMN rescued_count;
         ALTER TABLE hourly_rollup DROP COLUMN unrescued_count;
         ALTER TABLE hourly_rollup DROP COLUMN reconnect_count;
         ALTER TABLE hourly_rollup DROP COLUMN content_filter_count;
         PRAGMA user_version=26;",
    )
    .unwrap();
    // A failed backfill must not strand a partially upgraded schema.
    c.execute("UPDATE requests SET outcome=99 WHERE id=5", [])
        .unwrap();
    assert!(crate::schema::migrate(&mut c).is_err());
    assert_eq!(
        c.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        26
    );
    assert!(c
        .prepare("SELECT rescued_count FROM hourly_rollup")
        .is_err());
    assert!(c.prepare("SELECT * FROM hourly_send").is_err());
    c.execute("UPDATE requests SET outcome=0 WHERE id=5", [])
        .unwrap();
    let q = RecentQuery {
        since_ms: Some(0),
        before_ms: Some(HOUR),
        ..Default::default()
    };
    for _ in 0..2 {
        crate::schema::migrate(&mut c).unwrap();
        verify(&c);
        let counts = crate::filter::problem_counts(&c, &q).unwrap();
        assert_eq!(
            (counts.all, counts.upstream, counts.error, counts.unfinished),
            (5, 2, 1, 2)
        );
        for (problem, cause) in [
            ("upstream", "rescued"),
            ("upstream", "unrescued"),
            ("unfinished", "content_filter"),
            ("unfinished", "reconnect"),
        ] {
            assert_eq!(counts.causes[problem][cause], 1);
        }
        let mut st = c
            .prepare("SELECT account,max_sent_ms FROM hourly_send WHERE hour_ms=0 ORDER BY account")
            .unwrap();
        let sends = st
            .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(sends, [(1, 8_000_000), (6, 798)]);
        assert_eq!(
            c.query_row("SELECT v FROM kv WHERE k='cycle_share_state_v2'", [], |r| r
                .get::<_, String>(0))
                .unwrap(),
            "{}"
        );
    }
    assert_eq!(crate::write::purge_step(&mut c, 1, 1).unwrap().removed, 1);
    assert_eq!(
        c.query_row(
            "SELECT max_sent_ms FROM hourly_send WHERE account=1",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        600
    );
    let counts = crate::filter::problem_counts(&c, &q).unwrap();
    assert_eq!(
        (
            counts.all,
            counts.upstream,
            counts.causes["upstream"]["rescued"]
        ),
        (4, 1, 0)
    );
}

#[test]
fn v26_pricing_dimensions_do_not_split_visible_groups_or_scope() {
    let c = fresh();
    // Seed five independent buckets with the same public scope. Replace the
    // temporary tier keys with just the two internal pricing dimensions.
    c.execute_batch(
        "INSERT INTO labels VALUES(1,'acct'),(2,'requested'),(3,'served');
         WITH buckets(n) AS (VALUES(1),(2),(3),(4),(5))
         INSERT INTO requests(id,account,model,tier,transport,status,retries,switches,duration_ms,in_tok)
         SELECT n,1,2,n,3,200,0,0,50,10 FROM buckets;",
    )
    .unwrap();
    crate::rollup::rebuild(&c, 0, i64::MAX, false).unwrap();
    c.execute_batch(
        "UPDATE hourly_rollup SET tier=0,price_model=CASE WHEN tier=5 THEN 3 ELSE 0 END,
           img_state=CASE WHEN tier=5 THEN 1 ELSE tier-1 END;
         DELETE FROM requests;",
    )
    .unwrap();
    let summary =
        crate::summary::summary(&c, &SummaryQuery::default(), &PriceTable::default()).unwrap();
    assert_eq!(summary.groups.len(), 1);
    assert_eq!(
        (summary.groups[0].count, summary.total.input_tokens),
        (5, 50)
    );
    let [models, ..] = crate::records::scope_values(&c, 5).unwrap();
    let [_, all_models, ..] = crate::records::scope_values_in_range(&c, None, None, None).unwrap();
    for list in [models, all_models] {
        assert_eq!(list.len(), 1);
        assert_eq!((list[0].value.as_str(), list[0].count), ("requested", 5));
    }
}

#[test]
fn account_range_and_same_millisecond_pagination() {
    let mut c = fresh();
    c.execute_batch("INSERT INTO labels VALUES(1,'acct_01234567');
    INSERT INTO requests(id,account,transport,status,retries,switches,duration_ms) VALUES (1048576,1,1,200,0,0,1);").unwrap();
    c.execute_batch(
        "INSERT INTO requests(id,account,transport,status,retries,switches,duration_ms)
        VALUES(1048577,1,1,200,0,0,1),(1048578,NULL,1,200,0,0,1),
              (1048579,1,1,200,0,0,1),(2097152,1,1,200,0,0,1)",
    )
    .unwrap();
    crate::schema::migrate(&mut c).unwrap();
    let mut q = RecentQuery {
        limit: 1,
        since_ms: Some(1),
        before_ms: Some(2),
        filters: Filters {
            account: vec!["acct_01234567".into()],
            ..Default::default()
        },
        ..Default::default()
    };
    for id in [1048579, 1048577, 1048576] {
        let page = crate::records::recent(&c, &q, &PriceTable::default()).unwrap();
        assert_eq!(page.len(), 1);
        assert_eq!(page[0].request_id, format!("{id:016x}"));
        q.before_id = Some(id);
    }
    assert!(crate::records::recent(&c, &q, &PriceTable::default())
        .unwrap()
        .is_empty());
    let sum = crate::summary::summary(
        &c,
        &SummaryQuery {
            from_ms: 1,
            to_ms: 1,
            filters: q.filters,
            total_only: true,
            ..Default::default()
        },
        &PriceTable::default(),
    )
    .unwrap();
    assert_eq!(sum.total.count, 3);
}
