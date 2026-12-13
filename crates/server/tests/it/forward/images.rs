use super::scaffold::*;
use super::*;

#[tokio::test]
async fn image_records_wait_for_body_and_direct_sse_is_not_responses() {
    let dir = tempfile::tempdir().unwrap();
    let rec = usage_recorder(dir.path());
    let e = env_usage(300, Some(rec.clone())).await;
    let r = e
        .post("/v1/images/generations")
        .header("x-test-mode", "image_body_late_error")
        .json(&serde_json::json!({"model":"gpt-image-2","prompt":"cat"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(
        rec.stats().accepted,
        0,
        "headers alone must not record success"
    );
    e.mock.release.notify_one();
    assert!(r.bytes().await.is_err());
    let r = e
        .post("/v1/images/generations")
        .header("x-test-mode", "image_direct_sse")
        .json(&serde_json::json!({"model":"gpt-image-2","prompt":"cat","stream":true}))
        .send()
        .await
        .unwrap();
    assert_eq!(
        r.text().await.unwrap(),
        IMAGE_DIRECT_SSE,
        "no fabricated Responses failure at EOF"
    );
    let rows = tokio::time::timeout(Duration::from_secs(5), wait_rows(&e, 2))
        .await
        .unwrap();
    let failed = rows
        .iter()
        .find(|r| r["error"] == "stream_read_error")
        .unwrap();
    assert_eq!(failed["status"], 200);
    assert_eq!(failed["err_source"], "network");
    assert_eq!(failed["account"], "a");
    let ok = rows.iter().find(|r| r["error"].is_null()).unwrap();
    assert_eq!(ok["transport"], "sse");
    for r in rows {
        assert!(r["ttft_ms"].is_null());
        assert!(r["input_tokens"].is_null() && r["output_tokens"].is_null());
    }
    rec.shutdown();
}

#[tokio::test]
async fn image_direct_errors_are_observed_without_changing_bytes_or_body_lifetime() {
    let dir = tempfile::tempdir().unwrap();
    let rec = usage_recorder(dir.path());
    let e = env_usage(300, Some(rec.clone())).await;
    for (i, mode) in [
        "image_error_event",
        "image_error_type",
        "image_error_after_large",
        "image_error_words",
    ]
    .into_iter()
    .enumerate()
    {
        let expected = image_event_fixture(mode);
        let r = e
            .post("/v1/images/generations")
            .header("x-test-mode", mode)
            .json(&serde_json::json!({"model":"gpt-image-2","prompt":"cat","stream":true}))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200);
        let mut body = r.bytes_stream();
        let mut got = Vec::new();
        while got.len() < expected.len() {
            got.extend_from_slice(
                &tokio::time::timeout(Duration::from_secs(3), body.next())
                    .await
                    .unwrap()
                    .unwrap()
                    .unwrap(),
            );
        }
        assert_eq!(
            got,
            expected.as_bytes(),
            "original Images bytes must be delivered before EOF"
        );
        assert_eq!(
            rec.stats().accepted,
            i as u64,
            "observing an error must not finalize a pending Body"
        );
        e.mock.release.notify_one();
        while let Some(chunk) = body.next().await {
            got.extend_from_slice(&chunk.unwrap());
        }
        assert_eq!(
            got,
            expected.as_bytes(),
            "must not append a Responses error event"
        );
        let rows = tokio::time::timeout(Duration::from_secs(3), wait_rows(&e, i + 1))
            .await
            .unwrap();
        let row = &rows[0];
        assert_eq!(row["status"], 200);
        assert_eq!(row["transport"], "sse");
        assert_eq!(row["account"], "a");
        assert!(
            row["ttft_ms"].is_null()
                && row["input_tokens"].is_null()
                && row["output_tokens"].is_null()
        );
        if mode == "image_error_words" {
            assert!(
                row["error"].is_null(),
                "nested or literal error text must not classify the event"
            );
        } else {
            assert_eq!(row["error"], "upstream_error_event");
            assert_eq!(row["err_source"], "stream");
            let detail: serde_json::Value =
                detail_of(&e, row["request_id"].as_str().unwrap(), true)
                    .await
                    .json()
                    .await
                    .unwrap();
            assert_eq!(detail["upstream_request_id"], "images-fixture-request");
            assert!(detail["message"]
                .as_str()
                .unwrap()
                .contains("fixture image failure"));
            assert!(!detail["body"].as_str().unwrap().contains(&"A".repeat(100)));
        }
    }
    assert_eq!(
        e.mock.hits.load(Ordering::SeqCst),
        4,
        "no replay of image failures"
    );
    assert!(e
        .outcomes()
        .iter()
        .all(|(_, o)| matches!(o, Outcome::Success { .. })));
    rec.shutdown();
}

#[tokio::test]
async fn empty_http_and_image_bodies_complete_without_cancellation() {
    let dir = tempfile::tempdir().unwrap();
    let rec = usage_recorder(dir.path());
    let e = env_usage(300, Some(rec.clone())).await;
    for path in ["/v1/images/generations", "/v1/responses"] {
        for mode in ["empty_200", "empty_204"] {
            let r = e
                .post(path)
                .header("x-test-mode", mode)
                .json(&serde_json::json!({"model":"gpt-image-2","stream":false,"input":[],"prompt":"cat"}))
                .send()
                .await
                .unwrap();
            assert_eq!(
                r.status().as_u16(),
                if mode == "empty_204" { 204 } else { 200 }
            );
            assert!(r.bytes().await.unwrap().is_empty());
        }
    }
    let rows = tokio::time::timeout(Duration::from_secs(5), wait_rows(&e, 4))
        .await
        .unwrap();
    assert_eq!(rows.len(), 4);
    for row in rows {
        assert!(
            row["error"].is_null(),
            "empty HTTP framing proves EOF: {row}"
        );
        assert_eq!(row["transport"], "http");
    }
    rec.shutdown();
}
