use super::scaffold::*;
use super::*;

#[tokio::test]
async fn image_records_wait_for_body_and_direct_sse_is_not_responses() {
    let dir = tempfile::tempdir().unwrap();
    let rec = usage_recorder(dir.path());
    let e = env_usage(300, Some(rec.clone())).await;
    let r = e
        .post("/backend-api/codex/images/generations")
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
        if row["endpoint"] == "images" {
            assert_eq!(row["error"], "image_output_missing");
        } else {
            assert!(row["error"].is_null(), "{row}");
        }
        assert_eq!(row["transport"], "http");
    }
    rec.shutdown();
}

const IMAGE_PATHS: [&str; 4] = [
    "/backend-api/codex/images/generations",
    "/backend-api/codex/images/edits",
    "/v1/images/generations",
    "/v1/images/edits",
];

#[tokio::test]
async fn native_images_do_not_negotiate_compression_for_usage_observation() {
    let dir = tempfile::tempdir().unwrap();
    let rec = usage_recorder(dir.path());
    let e = env_usage(300, Some(rec.clone())).await;
    for path in IMAGE_PATHS {
        let r = e
            .post(path)
            .header("accept-encoding", "gzip, deflate")
            .header("x-test-mode", "image_negotiate_gzip")
            .json(&serde_json::json!({"prompt":"cat","stream":path.ends_with("/edits")}))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200, "{path}");
        r.bytes().await.unwrap();
    }
    let rows = wait_rows(&e, IMAGE_PATHS.len()).await;
    rec.shutdown();
    let seen = e.mock.seen.lock().unwrap();
    assert_eq!(seen.len(), IMAGE_PATHS.len());
    assert_eq!(rows.len(), IMAGE_PATHS.len());
    for (i, row) in rows.iter().rev().enumerate() {
        let encoding = hdr(&seen[i].0, "accept-encoding");
        assert!(
            row["error"].is_null(),
            "{}: {encoding:?}, {row}",
            IMAGE_PATHS[i]
        );
        assert_eq!(encoding, None, "{}", IMAGE_PATHS[i]);
        assert_eq!(row["input_tokens"], 7);
        assert_eq!(row["output_tokens"], 42);
    }
}

#[tokio::test]
async fn four_image_posts_forward_original_json_and_use_route_specific_headers() {
    let dir = tempfile::tempdir().unwrap();
    let rec = usage_recorder(dir.path());
    let e = env_usage(300, Some(rec.clone())).await;
    let mut cfg = (*e.config.load()).clone();
    cfg.images.default_originator = "fixture_originator".into();
    cfg.images.default_user_agent = "codex_fixture/42".into();
    e.config.store(cfg);

    let large = "X".repeat(128 * 1024);
    let raw = format!(
        r#" {{ "images":[{{"image_url":"{large}"}}], "mask":"{large}", "model": "gpt-image-3", "extra":{{"opaque":[1,2]}}, "service_tier":"fast", "stream":true }} "#
    );
    let metadata = r#"{"thread_id":"img-thread","turn_id":"img-turn"}"#;
    for (i, path) in IMAGE_PATHS.into_iter().enumerate() {
        let mut request = e
            .post(&format!("{path}?fixture=%2F"))
            .header("x-codex-turn-metadata", metadata)
            .header("x-codex-image-turn-id", "image-turn")
            .header("chatgpt-account-id", "client-account")
            .header("cookie", "client-cookie=1")
            .header("connection", "x-hop")
            .header("x-hop", "remove")
            .header("content-type", "application/json; charset=utf-8")
            .header("accept", "application/vnd.fixture+json");
        request = match i {
            2 => request.header("user-agent", "sdk-fixture/1"),
            3 => request
                .header("user-agent", "codex_cli/1")
                .header("originator", "client"),
            _ => request
                .header("user-agent", "native-fixture/1")
                .header("originator", "client"),
        };
        let response = request.body(raw.clone()).send().await.unwrap();
        assert_eq!(response.status(), 200, "{path}");
        assert_eq!(response.headers()["content-type"], "application/json");
        let operation = path.rsplit('/').next().unwrap();
        assert_eq!(
            response.headers()["x-test-upstream-path"],
            format!("/backend-api/codex/images/{operation}?fixture=%2F")
        );
        assert_eq!(response.bytes().await.unwrap(), IMAGE_NATIVE_JSON);

        let seen = e.mock.seen.lock().unwrap();
        let (headers, body) = &seen[i];
        let header = |key| {
            headers
                .iter()
                .find(|(name, _)| name == key)
                .map(|(_, v)| v.as_str())
        };
        assert!(
            body == raw.as_bytes(),
            "{path} must forward the original request bytes"
        );
        assert_eq!(header("x-codex-turn-metadata"), Some(metadata));
        assert_eq!(header("x-codex-image-turn-id"), Some("image-turn"));
        assert_eq!(header("authorization"), Some("Bearer tok-a-1"));
        assert_eq!(header("chatgpt-account-id"), Some("acct-a"));
        assert_eq!(header("cookie"), None);
        assert_eq!(header("x-hop"), None);
        let expected = match i {
            2 => (
                "fixture_originator",
                "codex_fixture/42",
                "application/json",
                "text/event-stream",
            ),
            3 => (
                "client",
                "codex_cli/1",
                "application/json",
                "text/event-stream",
            ),
            _ => (
                "client",
                "native-fixture/1",
                "application/json; charset=utf-8",
                "application/vnd.fixture+json",
            ),
        };
        assert_eq!(header("originator"), Some(expected.0));
        assert_eq!(header("user-agent"), Some(expected.1));
        assert_eq!(header("content-type"), Some(expected.2));
        assert_eq!(header("accept"), Some(expected.3));
    }
    let rows = tokio::time::timeout(Duration::from_secs(5), wait_rows(&e, 4))
        .await
        .unwrap();
    assert_eq!(rows.len(), 4);
    for row in rows {
        assert_eq!(row["endpoint"], "images");
        assert_eq!(row["account"], "a");
        assert_eq!(row["transport"], "http");
        assert_eq!(row["model"], "gpt-image-3");
        assert_eq!(row["requested_service_tier"], "priority");
        assert_eq!(row["thread_id"], "img-thread");
        assert_eq!(row["turn_id"], "img-turn");
        assert!(row["error"].is_null());
    }
    rec.shutdown();
}

#[tokio::test]
async fn disabled_images_log_native_posts_and_block_all_image_paths() {
    let dir = tempfile::tempdir().unwrap();
    let rec = usage_recorder(dir.path());
    let e = env_cfg(300, Some(rec.clone()), "[images]\nenabled = false").await;

    for path in IMAGE_PATHS {
        let r = e.post(path).body("not JSON").send().await.unwrap();
        assert_eq!(r.status(), 404, "{path}");
        let error: serde_json::Value = r.json().await.unwrap();
        assert_eq!(error["error"]["type"], "not_found");
        assert_eq!(error["error"]["message"], "Images API disabled.");
    }
    assert_eq!(e.mock.hits.load(Ordering::SeqCst), 0);

    for (method, path) in [
        (reqwest::Method::GET, IMAGE_PATHS[0]),
        (reqwest::Method::PATCH, IMAGE_PATHS[1]),
        (
            reqwest::Method::POST,
            "/backend-api/codex/images/custom/sub",
        ),
        (reqwest::Method::GET, "/backend-api/codex/images?x=1"),
        (reqwest::Method::GET, "/api/codex/images"),
        (reqwest::Method::POST, "/api/codex/images/generations"),
        (reqwest::Method::DELETE, "/api/codex/images/edits/sub"),
        (reqwest::Method::GET, IMAGE_PATHS[2]),
        (reqwest::Method::POST, "/v1/images"),
        (reqwest::Method::GET, "/v1/images/"),
        (reqwest::Method::POST, "/v1/images/custom/sub"),
    ] {
        let r = e
            .http
            .request(method.clone(), format!("http://{}{path}", e.proxy))
            .bearer_auth(KEY)
            .body("plain passthrough")
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 404, "{method} {path}");
        let error: serde_json::Value = r.json().await.unwrap();
        assert_eq!(error["error"]["message"], "Images API disabled.");
    }
    assert_eq!(e.mock.hits.load(Ordering::SeqCst), 0);
    assert!(e.outcomes().is_empty());

    let mut cfg = (*e.config.load()).clone();
    cfg.images.enabled = true;
    e.config.store(cfg);
    for (path, status) in [(IMAGE_PATHS[2], 405), ("/v1/images/custom", 404)] {
        let r = e
            .http
            .get(format!("http://{}{path}", e.proxy))
            .bearer_auth(KEY)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), status);
    }
    let r = e
        .http
        .get(format!("http://{}{}", e.proxy, IMAGE_PATHS[0]))
        .bearer_auth(KEY)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(r.headers()["x-test-upstream-method"], "GET");
    assert_eq!(r.bytes().await.unwrap(), IMAGE_NATIVE_JSON);
    assert_eq!(e.mock.hits.load(Ordering::SeqCst), 1);

    let rows = tokio::time::timeout(Duration::from_secs(5), wait_rows(&e, 4))
        .await
        .unwrap();
    assert_eq!(rows.len(), 4);
    rec.shutdown();
    assert_eq!(rec.stats().accepted, 4);
    for row in rows {
        assert_eq!(row["endpoint"], "images");
        assert_eq!(row["status"], 404);
        assert_eq!(row["transport"], "http");
        assert_eq!(row["error"], "not_found");
        assert_eq!(row["err_source"], "local");
        assert!(row["account"].is_null());
    }
}

#[tokio::test]
async fn invalid_image_requests_return_json_errors_and_log_without_dialing() {
    let dir = tempfile::tempdir().unwrap();
    let rec = usage_recorder(dir.path());
    let e = env_usage(300, Some(rec.clone())).await;
    for (path, content_type, body, param) in [
        (
            IMAGE_PATHS[1],
            "multipart/form-data; boundary=m",
            "{}",
            None,
        ),
        (IMAGE_PATHS[2], "text/plain", "not JSON", None),
        (IMAGE_PATHS[0], "application/json", "[]", None),
        (
            IMAGE_PATHS[3],
            "application/json",
            r#"{"model":7}"#,
            Some("model"),
        ),
    ] {
        let response = e
            .post(path)
            .header("content-type", content_type)
            .body(body)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 400, "{path}");
        let error: serde_json::Value = response.json().await.unwrap();
        assert_eq!(error["error"]["type"], "invalid_request_error");
        assert_eq!(error["error"]["param"].as_str(), param);
        assert!(error["error"]["message"].as_str().unwrap().contains("JSON"));
    }
    assert_eq!(e.mock.hits.load(Ordering::SeqCst), 0);
    let rows = tokio::time::timeout(Duration::from_secs(5), wait_rows(&e, 4))
        .await
        .unwrap();
    assert_eq!(rows.len(), 4);
    for row in rows {
        assert_eq!(row["status"], 400);
        assert_eq!(row["error"], "invalid_request_error");
        assert_eq!(row["err_source"], "client");
        assert!(row["upstream_status"].is_null());
    }
    rec.shutdown();
}

#[tokio::test]
async fn upstream_image_http_errors_keep_wire_bytes_and_redact_observations() {
    use ciallopa_core::catalog::IMAGE_CLIENT_CODES;
    let dir = tempfile::tempdir().unwrap();
    let rec = usage_recorder(dir.path());
    let e = env_usage(300, Some(rec.clone())).await;
    e.store.update(|accounts| accounts.truncate(1));

    let cases = IMAGE_CLIENT_CODES
        .iter()
        .map(|code| (400, *code))
        .chain([(500, "image_fixture_failure")]);
    for (i, (status, code)) in cases.enumerate() {
        let r = e
            .post(IMAGE_PATHS[i % IMAGE_PATHS.len()])
            .header("x-test-mode", format!("image_http_{status}"))
            .header("x-test-error-code", code)
            .body(r#"{"prompt":"cat"}"#)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), status);
        let rows = wait_rows(&e, i + 1).await;
        let id = rows[0]["request_id"].as_str().unwrap();
        assert_eq!(r.headers()["x-request-id"], format!("cp-{id}").as_str());
        assert_eq!(r.headers()["x-upstream-request-id"], "image-http-error");
        assert_eq!(r.headers()["x-codex-imagegen-request-id"], "imagegen-id");
        assert_eq!(r.headers()["x-oai-request-id"], "oai-id");
        assert_eq!(r.bytes().await.unwrap(), image_http_error(code));
    }

    let n = IMAGE_CLIENT_CODES.len() + 1;
    assert_eq!(e.mock.hits.load(Ordering::SeqCst), n);
    let rows = tokio::time::timeout(Duration::from_secs(5), wait_rows(&e, n))
        .await
        .unwrap();
    assert_eq!(rows.len(), n);
    for row in rows {
        let code = row["error"].as_str().unwrap();
        let status = if code == "image_fixture_failure" {
            500
        } else {
            assert!(IMAGE_CLIENT_CODES.contains(&code));
            400
        };
        assert_eq!(row["status"], status);
        assert_eq!(row["upstream_status"], status);
        assert_eq!(row["err_source"], "upstream");
        assert_eq!(row["model"], "gpt-image-2");
        let detail: serde_json::Value = detail_of(&e, row["request_id"].as_str().unwrap(), true)
            .await
            .json()
            .await
            .unwrap();
        assert_eq!(detail["upstream_request_id"], "image-http-error");
        assert!(!detail["body"]
            .as_str()
            .unwrap()
            .contains("image-content-marker"));
    }
    rec.shutdown();
}

#[tokio::test]
async fn unroutable_image_requests_finish_the_local_error_record() {
    let dir = tempfile::tempdir().unwrap();
    let rec = usage_recorder(dir.path());
    let e = env_usage(300, Some(rec.clone())).await;
    e.store.update(Vec::clear);
    let r = e.post(IMAGE_PATHS[0]).body("{}").send().await.unwrap();
    assert_eq!(r.status(), 503);
    assert_eq!(e.mock.hits.load(Ordering::SeqCst), 0);
    let rows = tokio::time::timeout(Duration::from_secs(5), wait_rows(&e, 1))
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    let id = rows[0]["request_id"].as_str().unwrap();
    assert_eq!(r.headers()["x-request-id"], format!("cp-{id}").as_str());
    assert_eq!(rows[0]["status"], 503);
    assert_eq!(rows[0]["err_source"], "local");
    assert_eq!(rows[0]["error"], "no_account");
    assert!(rows[0]["upstream_status"].is_null());
    rec.shutdown();
}
