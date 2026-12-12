#![allow(clippy::unwrap_used)]
use axum::body::{to_bytes, Body};
use ciallopa_core::Config;
use ciallopa_usage::{
    ImageSource, ImageTokens, ImageUsage, PriceTable, Record, Recorder, Transport,
};
use http::Request;
use serde_json::Value;
use std::sync::Arc;
use tower::ServiceExt;

#[tokio::test]
async fn seeded_records_summary_and_observation_contracts() {
    let dir = tempfile::tempdir().unwrap();
    let key = "sk-cpa-0123456789abcdef";
    let mut cfg = Config::parse(&format!("api_keys = [\"{key}\"]")).unwrap();
    cfg.usage.path = dir.path().join("usage.db");
    let rec = Recorder::open(&cfg.usage).unwrap();
    let now = ciallopa_usage::now_ms() - 1000;
    for (age, error) in [
        (5_400_000, Some("connect")),
        (0, None),
        (0, Some("connect")),
    ] {
        let mut row = Record::new(rec.ids.next_at(now - age), Transport::Sse, "responses");
        row.status = if error.is_some() { 502 } else { 200 };
        row.error = error.map(str::to_owned);
        row.err_source = error.map(|_| "network");
        assert!(rec.record(row));
    }
    rec.flush_blocking().unwrap();
    let app = ciallopa::build_app(super::support::proxy_state(
        cfg,
        Arc::new(super::support::FixedStore::new(&[])),
        Arc::new(super::support::RecordingRouter::default()),
        Some(rec.clone()),
    ));
    for (path, auth, status) in [
        ("/usage/v1/summary", false, 401),
        ("/usage/v1/quota", false, 401),
        ("/usage/v1/records/0000000000000001/observation", false, 401),
        ("/usage/v1/records/xyz/observation", true, 400),
        ("/usage/v1/records/0000000000000001/observation", true, 404),
        ("/usage/v1/records?failure_class=bogus", true, 400),
        (
            "/usage/v1/summary?range=1h&group=error,err_source&compare=1&bucket=hour&tz=0",
            true,
            200,
        ),
        (
            "/usage/v1/records?range=1h&failure_class=network",
            true,
            200,
        ),
    ] {
        let mut req = Request::get(path);
        if auth {
            req = req.header("authorization", format!("Bearer {key}"));
        }
        let r = app
            .clone()
            .oneshot(req.body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(r.status().as_u16(), status, "{path}");
        if status != 200 {
            continue;
        }
        let v: Value =
            serde_json::from_slice(&to_bytes(r.into_body(), 1 << 20).await.unwrap()).unwrap();
        if path.starts_with("/usage/v1/summary") {
            assert_eq!(v["summary"]["total"]["count"], 2);
            assert_eq!(
                v["summary"]["total"]["failure_classes"],
                serde_json::json!({"network":1})
            );
            let group = v["summary"]["groups"]
                .as_array()
                .unwrap()
                .iter()
                .find(|g| g["group"]["error"] == "connect")
                .unwrap();
            assert_eq!(group["group"]["err_source"], "network");
            assert_eq!(v["previous"]["total"]["count"], 1);
            assert_eq!(
                v["previous"]["to"].as_i64().unwrap() - v["previous"]["from"].as_i64().unwrap(),
                3_600_000
            );
        } else {
            assert_eq!(v["total"], 1);
            assert_eq!(v["records"][0]["failure_class"], "network");
        }
    }
    rec.shutdown();
}

#[tokio::test]
async fn image_cost_requires_a_catalog_but_no_synced_image_entry() {
    let dir = tempfile::tempdir().unwrap();
    let key = "sk-cpa-0123456789abcdef";
    let mut cfg = Config::parse(&format!("api_keys = [\"{key}\"]")).unwrap();
    cfg.usage.path = dir.path().join("usage.db");
    let rec = Recorder::open(&cfg.usage).unwrap();
    let mut row = Record::new(
        rec.ids.next_at(ciallopa_usage::now_ms() - 1000),
        Transport::Http,
        "images",
    );
    row.status = 200;
    row.model = Some("gpt-image-2".into());
    row.image_usage = Some(Box::new(ImageUsage {
        image_model: "gpt-image-2".into(),
        source: ImageSource::Direct,
        image: ImageTokens::from_usage(&serde_json::json!({
            "input_tokens":1000,"input_tokens_details":{"text_tokens":1000},"output_tokens":4000
        })),
        driver: None,
    }));
    assert!(rec.record(row));
    rec.flush_blocking().unwrap();
    let app = ciallopa::build_app(super::support::proxy_state(
        cfg,
        Arc::new(super::support::FixedStore::new(&[])),
        Arc::new(super::support::RecordingRouter::default()),
        Some(rec.clone()),
    ));
    for (cost, status) in [(None, "unknown_price"), (Some(0.125), "ok")] {
        if cost.is_some() {
            rec.set_prices(PriceTable::parse("[[model]]\nmodel='gpt-x'\nin=1\nout=2").unwrap());
        }
        for path in ["/usage/v1/summary?group=key", "/usage/v1/records"] {
            let req = Request::get(path)
                .header("authorization", format!("Bearer {key}"))
                .body(Body::empty())
                .unwrap();
            let response = app.clone().oneshot(req).await.unwrap();
            assert_eq!(response.status(), 200);
            let v: Value =
                serde_json::from_slice(&to_bytes(response.into_body(), 1 << 20).await.unwrap())
                    .unwrap();
            if path.ends_with("records") {
                assert_eq!(v["records"][0]["price_status"], status);
                assert_eq!(v["records"][0]["cost_usd"], serde_json::json!(cost));
            } else {
                assert_eq!(v["summary"]["total"]["cost_usd"], serde_json::json!(cost));
                assert_eq!(v["summary"]["total"]["credits"], 3.125);
                assert_eq!(
                    v["summary"]["total"]["unknown_price"],
                    u64::from(cost.is_none())
                );
            }
        }
    }
    rec.shutdown();
}
