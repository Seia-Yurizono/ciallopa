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
        25
    );
    assert_eq!(c.query_row("SELECT count(*) FROM sqlite_master WHERE name IN ('refusals','occupancy','quota_est_epochs','old_obs')",[],|r|r.get::<_,i64>(0)).unwrap(),0);
    assert_eq!(
        c.prepare("SELECT * FROM request_obs")
            .unwrap()
            .column_count(),
        9
    );
    c.prepare("SELECT outcome,cause FROM requests").unwrap();
    c.prepare("SELECT ttft_hist,dur_hist FROM hourly_rollup")
        .unwrap();
}

#[test]
fn fresh_v25_and_unsupported_versions() {
    let mut c = fresh();
    verify(&c);
    for version in [1, 15, 23, 26] {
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

#[test]
fn v24_preserves_diagnostics_and_backfills_classification_and_rollups_once() {
    let mut c = fresh();
    c.execute_batch("DROP TABLE hourly_rollup;DROP TABLE hourly_scope;DROP TABLE cycle_revision;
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
            account: Some("acct_01234567".into()),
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
