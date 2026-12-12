use super::scaffold::*;
use super::*;
use serde_json::{json, Value};

// Use the real router so a later request observes any cooldown set by the first.
async fn image_failover_proxy(status: u16) -> (String, Mock) {
    let mock = Mock::default();
    let images = post(
        move |State(m): State<Mock>, h: HeaderMap, b: Bytes| async move {
            m.record(&h, &b);
            let response = Response::builder().header("content-type", "application/json");
            if h["chatgpt-account-id"] == "acct-b" {
                return response
                    .body(Body::from(r#"{"data":[{"b64_json":"X"}]}"#))
                    .unwrap();
            }
            if status == 429 {
                return response
                    .status(429)
                    .header("x-codex-active-limit", "image_gen")
                    .body(Body::from(
                        r#"{"error":{"type":"usage_limit_reached","resets_in_seconds":120}}"#,
                    ))
                    .unwrap();
            }
            response
                .status(status)
                .body(Body::from(ENDPOINT_ERROR))
                .unwrap()
        },
    );
    let up = serve(
        Router::new()
            .route("/backend-api/codex/images/generations", images)
            .route("/backend-api/codex/responses", post(up_responses))
            .with_state(mock.clone()),
    )
    .await;
    let cfg = Config::parse(&format!(
        "api_keys = [\"{KEY}\"]\nupstream = \"http://{up}/backend-api\"\n[routing]\nstrategy = \"fill-first\""
    )).unwrap();
    let router = Arc::new(ciallopa_routing::CpaRouter::new(cfg.routing.clone()));
    let state = proxy_state(cfg, Arc::new(Store::new(&["a", "b"])), router, None);
    let proxy = serve(ciallopa::build_app(state)).await;
    (format!("http://{proxy}/v1"), mock)
}

const ENDPOINT_ERROR: &str = r#"{"detail":{"code":"missing_resource"}}"#;

#[tokio::test]
async fn image_quota_switches_accounts_without_blocking_text() {
    let (base, mock) = image_failover_proxy(429).await;
    let client = http_client();
    let generate = || {
        client
            .post(format!("{base}/images/generations"))
            .bearer_auth(KEY)
    };
    let image = generate()
        .json(&json!({"prompt":"cat"}))
        .send()
        .await
        .unwrap();
    assert_eq!(image.status(), 200);
    assert_eq!(
        image.json::<Value>().await.unwrap()["data"][0]["b64_json"],
        "X"
    );

    let text = client
        .post(format!("{base}/responses"))
        .bearer_auth(KEY)
        .header("x-test-mode", "usage")
        .json(&json!({"model":"gpt-6.1-sol","stream":true,"input":"hello"}))
        .send()
        .await
        .unwrap();
    assert_eq!(text.status(), 200);
    assert!(text.text().await.unwrap().contains(r#""delta":"hi""#));

    // The wrapper uses the same text model, but must still skip the image-limited account.
    let wrapped = generate()
        .header("x-test-mode", "image")
        .json(&json!({"model":"gpt-image-1","prompt":"cat"}))
        .send()
        .await
        .unwrap();
    assert_eq!(wrapped.status(), 200);
    assert_eq!(
        wrapped.json::<Value>().await.unwrap()["data"][0]["b64_json"],
        "SU1H"
    );
    let seen = mock.seen.lock().unwrap();
    let accounts: Vec<_> = seen
        .iter()
        .map(|(headers, _)| {
            headers
                .iter()
                .find(|(k, _)| k == "chatgpt-account-id")
                .unwrap()
                .1
                .as_str()
        })
        .collect();
    assert_eq!(accounts, ["acct-a", "acct-b", "acct-a", "acct-b"]);
}

#[tokio::test]
async fn image_endpoint_errors_pass_through_without_switching_accounts() {
    for status in [404, 405] {
        let (base, mock) = image_failover_proxy(status).await;
        let r = http_client()
            .post(format!("{base}/images/generations"))
            .bearer_auth(KEY)
            .json(&json!({"prompt":"cat"}))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), status);
        assert_eq!(r.text().await.unwrap(), ENDPOINT_ERROR);
        assert_eq!(mock.hits.load(Ordering::SeqCst), 1);
    }
}

#[tokio::test]
async fn images_wrap_and_direct() {
    let e = env(300).await;
    let r = e
        .post("/v1/images/generations")
        .header("x-test-mode", "image")
        .json(&json!({"model":"gpt-image-1","prompt":"cat","size":"1024x1024"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let v: serde_json::Value = r.json().await.unwrap();
    assert_eq!(v["data"][0]["b64_json"], "SU1H");
    assert_eq!(v["created"], 7);
    assert_eq!(v["usage"]["images"], 1);
    let sent: serde_json::Value =
        serde_json::from_slice(&e.mock.seen.lock().unwrap()[0].1).unwrap();
    assert_eq!(sent["tools"][0]["type"], "image_generation");
    assert_eq!(sent["tools"][0]["model"], "gpt-image-1");
    assert_eq!(sent["model"], "gpt-6.1-sol");
    assert!(
        !e.mock.seen.lock().unwrap()[0]
            .0
            .iter()
            .any(|(k, _)| k == "content-encoding"),
        "images wrap is never compressed"
    );

    // streaming wrap
    let r = e
        .post("/v1/images/generations")
        .header("x-test-mode", "image")
        .json(&serde_json::json!({"prompt":"cat","stream":true,"model":"gpt-image-1"}))
        .send()
        .await
        .unwrap();
    let t = r.text().await.unwrap();
    assert!(
        t.contains("event: image_generation.partial_image")
            && t.contains("event: image_generation.completed"),
        "{t}"
    );

    // direct (gpt-image-2) multipart edit → JSON
    let mp = multipart(&[
        ("model", None, "gpt-image-2"),
        ("prompt", None, "edit it"),
        ("image[]", Some("a.png"), "image"),
    ]);
    let r = e
        .post("/v1/images/edits")
        .header("content-type", "multipart/form-data; boundary=XB")
        .body(mp)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let seen = e.mock.seen.lock().unwrap();
    let j: serde_json::Value = serde_json::from_slice(&seen.last().unwrap().1).unwrap();
    assert_eq!(j["model"], "gpt-image-2");
    assert!(j["images"][0]["image_url"]
        .as_str()
        .unwrap()
        .starts_with("data:"));
    assert_eq!(j["prompt"], "edit it");
    assert!(seen
        .last()
        .unwrap()
        .0
        .iter()
        .any(|(k, v)| k == "originator" && v == "codex_exec"));
}

#[tokio::test]
async fn native_models_use_the_images_endpoint_and_preserve_json() {
    let e = env(300).await;
    for (model, native) in [
        (None, "gpt-image-2"),
        (Some(" \t"), "gpt-image-2"),
        (Some("gpt-image-2"), "gpt-image-2"),
        (Some("gpt-image-1.5"), "gpt-image-1.5"),
        (Some("gpt-image-2-2026-04-21"), "gpt-image-2-2026-04-21"),
        (Some("gpt-image-2.5"), "gpt-image-2.5"),
        (Some("gpt-image-2.5-flare"), "gpt-image-2.5-flare"),
        (Some("gpt-image-2.5-sunburst"), "gpt-image-2.5-sunburst"),
        (
            Some("gpt-image-2.5-flare-2026-09-08"),
            "gpt-image-2.5-flare-2026-09-08",
        ),
        (
            Some("gpt-image-2.5-sunburst-2026-09-08"),
            "gpt-image-2.5-sunburst-2026-09-08",
        ),
        (Some("gpt-image-2.6"), "gpt-image-2.6"),
        (Some("gpt-image-2.6-flare"), "gpt-image-2.6-flare"),
        (
            Some(" Provider/GPT-IMAGE-2.6-SUNBURST "),
            "gpt-image-2.6-sunburst",
        ),
    ] {
        let mut input = json!({"prompt":"cat","stream":false,"future_option":{"enabled":true}});
        if let Some(model) = model {
            input["model"] = json!(model);
        }
        let r = e
            .post("/v1/images/generations")
            .json(&input)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200, "{model:?}");
        assert_eq!(r.json::<Value>().await.unwrap()["data"][0]["b64_json"], "X");
        let sent: Value =
            serde_json::from_slice(&e.mock.seen.lock().unwrap().last().unwrap().1).unwrap();
        input["model"] = json!(native);
        assert_eq!(sent, input);
    }
    assert_eq!(e.mock.hits.load(Ordering::SeqCst), 13);
}

#[tokio::test]
async fn image_edit_file_ids_and_native_extensions_survive_forwarding() {
    let e = env(300).await;
    let inputs = json!({"prompt":"replace the background", "images":[
        {"file_id":"file-image"}, {"image_url":"https://example.com/image.png"}
    ], "mask":{"file_id":"file-mask"}});
    let mut native = inputs.clone();
    native["model"] = json!("gpt-image-2");
    native["images"][0]["future_option"] = json!(true);
    native["images"]
        .as_array_mut()
        .unwrap()
        .push(json!({"future_reference":"asset-1"}));
    native["output_format"] = json!("gif");
    let r = e
        .post("/v1/images/edits")
        .json(&native)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(r.json::<Value>().await.unwrap()["data"][0]["b64_json"], "X");

    let mut wrapped = inputs;
    wrapped["model"] = json!("gpt-image-custom");
    wrapped["n"] = json!(1);
    wrapped["output_compression"] = json!(100);
    wrapped["partial_images"] = json!(3);
    wrapped["response_format"] = json!("url");
    let r = e
        .post("/v1/images/edits")
        .header("x-test-mode", "image")
        .json(&wrapped)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(
        r.json::<Value>().await.unwrap()["data"][0]["url"],
        "data:image/png;base64,SU1H"
    );

    let seen = e.mock.seen.lock().unwrap();
    assert_eq!(serde_json::from_slice::<Value>(&seen[0].1).unwrap(), native);
    let sent: Value = serde_json::from_slice(&seen[1].1).unwrap();
    assert_eq!(sent["model"], "gpt-6.1-sol");
    assert_eq!(sent["tools"][0]["model"], "gpt-image-custom");
    assert_eq!(sent["tools"][0]["output_compression"], 100);
    assert_eq!(sent["tools"][0]["partial_images"], 3);
    assert_eq!(
        sent["tools"][0]["input_image_mask"],
        json!({"file_id":"file-mask"})
    );
    assert_eq!(
        sent["input"][0]["content"],
        json!([
            {"type":"input_text", "text":"replace the background"},
            {"type":"input_image", "file_id":"file-image"},
            {"type":"input_image", "image_url":"https://example.com/image.png"}
        ])
    );
}

fn multipart(parts: &[(&str, Option<&str>, &str)]) -> String {
    let mut body = String::new();
    for (name, filename, data) in parts {
        body.push_str(&format!(
            "--XB\r\nContent-Disposition: form-data; name=\"{name}\""
        ));
        if let Some(filename) = filename {
            body.push_str(&format!(
                "; filename=\"{filename}\"\r\nContent-Type: image/png"
            ));
        }
        body.push_str("\r\n\r\n");
        body.push_str(data);
        body.push_str("\r\n");
    }
    body.push_str("--XB--\r\n");
    body
}

#[tokio::test]
async fn native_image_edit_rejection_does_not_fall_back() {
    let e = env(300).await;
    let r = e
        .post("/v1/images/edits")
        .header("x-test-mode", "image_edit_400")
        .json(&json!({
            "model":"gpt-image-2.6", "images":[{"file_id":"file-image"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
    assert_eq!(r.text().await.unwrap(), REQID_BODY);
    assert_eq!(e.mock.hits.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn multipart_image_edits_preserve_file_order_and_typed_fields() {
    let e = env(300).await;
    let body = multipart(&[
        ("image[]", Some("a.png"), "first"),
        ("image", Some("b.png"), "second"),
        ("image[]", Some("c.png"), "third"),
        ("markup", Some("markup.png"), "annotation"),
        ("output_format", None, "gif"),
        ("n", None, "2"),
        ("output_compression", None, "80"),
        ("partial_images", None, "3"),
        ("frame_count", None, "4"),
        ("frame_duration_ms", None, "150"),
        ("stream", None, "false"),
        (
            "svg",
            None,
            r#"{"extra":true,"reasoning":{"summary":"auto"}}"#,
        ),
        ("svg[model]", None, "custom-svg"),
        ("svg[reasoning][effort]", None, "high"),
        ("future_option", None, "kept"),
    ]);
    let r = e
        .post("/v1/images/edits")
        .header("content-type", "multipart/form-data; boundary=XB")
        .body(body)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let sent: Value = serde_json::from_slice(&e.mock.seen.lock().unwrap()[0].1).unwrap();
    assert_eq!(
        sent,
        json!({
            "model":"gpt-image-2",
            "images":[
                {"image_url":"data:image/png;base64,Zmlyc3Q="},
                {"image_url":"data:image/png;base64,c2Vjb25k"},
                {"image_url":"data:image/png;base64,dGhpcmQ="}
            ],
            "markup":{"image_url":"data:image/png;base64,YW5ub3RhdGlvbg=="},
            "output_format":"gif", "n":2, "output_compression":80, "partial_images":3,
            "frame_count":4, "frame_duration_ms":150, "stream":false,
            "svg":{"model":"custom-svg", "reasoning":{"summary":"auto", "effort":"high"}, "extra":true},
            "future_option":"kept"
        })
    );
}

#[tokio::test]
async fn image_validation_reports_the_param_before_any_upstream_call() {
    let e = env(300).await;
    for (param, v) in [
        ("n", json!(2)),
        ("n", json!("1")),
        ("markup", json!({"file_id":"file-markup"})),
        ("svg", json!({"model":"svg-model"})),
        ("frame_count", json!(2)),
        ("frame_duration_ms", json!(100)),
        ("output_format", json!("GIF")),
        ("output_format", json!("svg")),
        ("complexity", Value::Null),
        ("partial_images", json!(-1)),
        ("partial_images", json!(4)),
        ("output_compression", json!(-1)),
        ("output_compression", json!(101)),
        ("response_format", json!("url_or_base64")),
        ("response_format", json!(false)),
        ("images", json!([])),
        (
            "images",
            json!([{"file_id":"file-image", "image_url":"https://example.com/img"}]),
        ),
        ("images", json!([{"file_id":42}])),
        ("images", json!([{"unknown":"value"}])),
        ("mask", json!({"image_url":" "})),
    ] {
        let mut input =
            json!({"model":"gpt-image-custom","prompt":"cat","images":[{"file_id":"file-image"}]});
        input[param] = v;
        let r = e
            .post("/v1/images/edits")
            .json(&input)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 400, "{input}");
        let error = r.json::<Value>().await.unwrap();
        assert_eq!(error["error"]["type"], "invalid_request_error", "{input}");
        assert_eq!(error["error"]["param"], param, "{input}");
    }
    for model in [json!(42), json!(true), json!([]), json!({}), Value::Null] {
        let r = e
            .post("/v1/images/generations")
            .json(&json!({"model":model,"prompt":"cat"}))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 400, "{model}");
        let error = r.json::<Value>().await.unwrap();
        assert_eq!(error["error"]["type"], "invalid_request_error");
        assert_eq!(error["error"]["param"], "model");
    }
    for model in ["gpt-image-2", "gpt-image-custom"] {
        for (param, mut input) in [
            ("images", json!({"prompt":"cat"})),
            (
                "markup",
                json!({"images":[{"file_id":"file-image"}],"mask":{"file_id":"file-mask"},"markup":{"file_id":"file-markup"}}),
            ),
        ] {
            input["model"] = json!(model);
            let r = e
                .post("/v1/images/edits")
                .json(&input)
                .send()
                .await
                .unwrap();
            assert_eq!(r.status(), 400, "{input}");
            let error = r.json::<Value>().await.unwrap();
            assert_eq!(error["error"]["type"], "invalid_request_error");
            assert_eq!(error["error"]["param"], param);
        }
    }
    assert_eq!(e.mock.hits.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn multipart_edits_accept_single_references_and_reject_duplicates() {
    let e = env(300).await;
    for (part, key, field, value) in [
        ("mask[file_id]", "mask", "file_id", "file-mask"),
        (
            "mask[image_url]",
            "mask",
            "image_url",
            "https://example.com/mask.png",
        ),
        ("markup[file_id]", "markup", "file_id", "file-markup"),
        (
            "markup[image_url]",
            "markup",
            "image_url",
            "https://example.com/markup.png",
        ),
    ] {
        let body = multipart(&[("image", Some("a.png"), "image"), (part, None, value)]);
        let r = e
            .post("/v1/images/edits")
            .header("content-type", "multipart/form-data; boundary=XB")
            .body(body)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200, "{part}");
        let sent: Value =
            serde_json::from_slice(&e.mock.seen.lock().unwrap().last().unwrap().1).unwrap();
        assert_eq!(sent[key][field], value);
    }
    for (param, parts) in [
        (
            "mask",
            [
                ("mask", Some("mask.png"), "bytes"),
                ("mask[file_id]", None, "file-mask"),
            ],
        ),
        (
            "markup",
            [
                ("markup[file_id]", None, "file-markup"),
                ("markup[image_url]", None, "https://example.com/markup.png"),
            ],
        ),
        (
            "markup",
            [
                ("markup", Some("one.png"), "one"),
                ("markup", Some("two.png"), "two"),
            ],
        ),
        (
            "mask",
            [
                ("mask[file_id]", None, "file-one"),
                ("mask[file_id]", None, "file-two"),
            ],
        ),
        ("svg", [("svg", None, "[]"), ("prompt", None, "cat")]),
        ("stream", [("stream", None, "yes"), ("prompt", None, "cat")]),
        (
            "frame_count",
            [("frame_count", None, "3.5"), ("prompt", None, "cat")],
        ),
    ] {
        let body = multipart(&[("image", Some("a.png"), "image"), parts[0], parts[1]]);
        let r = e
            .post("/v1/images/edits")
            .header("content-type", "multipart/form-data; boundary=XB")
            .body(body)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 400, "{parts:?}");
        let error = r.json::<Value>().await.unwrap();
        assert_eq!(error["error"]["type"], "invalid_request_error");
        assert_eq!(error["error"]["param"], param);
    }
    assert_eq!(e.mock.hits.load(Ordering::SeqCst), 4);
}

#[tokio::test]
async fn image_records_wait_for_body_and_direct_sse_is_not_responses() {
    let dir = tempfile::tempdir().unwrap();
    let rec = usage_recorder(dir.path());
    let e = env_usage(300, Some(rec.clone())).await;
    let r = e
        .post("/v1/images/generations")
        .header("x-test-mode", "image_body_late_error")
        .json(&json!({"prompt":"cat"}))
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
        assert_eq!(r["model"], "gpt-image-2");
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
async fn image_wrapped_results_record_success_failure_and_truncated_eof() {
    let dir = tempfile::tempdir().unwrap();
    let rec = usage_recorder(dir.path());
    let e = env_usage(300, Some(rec.clone())).await;
    for (mode, stream) in [
        ("image", false),
        ("image", true),
        ("image_failed", false),
        ("image_failed", true),
        ("image_truncated", true),
    ] {
        let r = e
            .post("/v1/images/generations")
            .header("x-test-mode", mode)
            .json(&serde_json::json!({"model":"gpt-image-1","prompt":"cat","stream":stream}))
            .send()
            .await
            .unwrap();
        assert_eq!(
            r.status().as_u16(),
            if mode == "image_failed" && !stream {
                502
            } else {
                200
            }
        );
        let body = r.text().await.unwrap();
        assert!(if mode == "image" {
            body.contains("SU1H")
        } else {
            body.contains("error")
        });
    }
    let rows = tokio::time::timeout(Duration::from_secs(5), wait_rows(&e, 5))
        .await
        .unwrap();
    assert_eq!(rows.iter().filter(|r| r["error"].is_null()).count(), 2);
    assert_eq!(
        rows.iter().filter(|r| r["error"] == "image_failed").count(),
        2
    );
    assert_eq!(
        rows.iter()
            .filter(|r| r["error"] == "stream_truncated")
            .count(),
        1
    );
    assert_eq!(rows.iter().filter(|r| r["transport"] == "sse").count(), 3);
    for r in rows {
        assert_eq!(r["account"], "a");
        assert_eq!(r["model"], "gpt-image-1");
        assert!(r["ttft_ms"].is_null());
        assert!(
            r["input_tokens"].is_null() && r["output_tokens"].is_null(),
            "internal text model usage is not image-token usage: {r}"
        );
        if !r["error"].is_null() {
            assert_eq!(r["err_source"], "stream");
        }
        if r["error"] == "image_failed" {
            let detail: serde_json::Value = detail_of(&e, r["request_id"].as_str().unwrap(), true)
                .await
                .json()
                .await
                .unwrap();
            assert_eq!(detail["headers"]["x-request-id"], "image-upstream-id");
        }
    }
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

#[tokio::test]
async fn image_response_incomplete_is_recorded_not_truncated() {
    let d = tempfile::tempdir().unwrap();
    let e = env_usage(300, Some(usage_recorder(d.path()))).await;
    // An incomplete response that still carries an image returns it.
    let r = e
        .post("/v1/images/generations")
        .header("x-test-mode", "image_incomplete")
        .json(&json!({"model":"gpt-image-1","prompt":"cat"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let v: serde_json::Value = r.json().await.unwrap();
    assert_eq!(v["data"][0]["b64_json"], "SU1H");
    let rows = wait_rows(&e, 1).await;
    assert!(rows[0]["error"].is_null(), "{}", rows[0]);
    assert_eq!(rows[0]["incomplete"], "max_output_tokens", "{}", rows[0]);
    // Filtered without an image: the client gets an error, logged as content_filter.
    for stream in [false, true] {
        let r = e
            .post("/v1/images/generations")
            .header("x-test-mode", "image_content_filter")
            .json(&json!({"model":"gpt-image-1","prompt":"cat","stream":stream}))
            .send()
            .await
            .unwrap();
        if !stream {
            assert_eq!(r.status(), 502);
        }
        r.bytes().await.unwrap();
    }
    let rows = wait_rows(&e, 3).await;
    for row in &rows[..2] {
        assert_eq!(row["error"], "content_filter", "{row}");
        assert_eq!(row["err_source"], "stream", "{row}");
        assert_eq!(row["incomplete"], "content_filter", "{row}");
    }
}

#[tokio::test]
async fn image_non_stream_truncation_is_bad_gateway() {
    for (mode, code, source) in [
        ("image_truncated", "stream_truncated", "stream"),
        ("image_reset", "stream_read_error", "network"),
    ] {
        let d = tempfile::tempdir().unwrap();
        let e = env_usage(300, Some(usage_recorder(d.path()))).await;
        let r = e
            .post("/v1/images/generations")
            .header("x-test-mode", mode)
            .json(&serde_json::json!({"model":"gpt-image-1","prompt":"cat"}))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status().as_u16(), 502, "{mode}");
        let rows = wait_rows(&e, 1).await;
        assert_eq!(rows[0]["error"], code, "{mode}: {}", rows[0]);
        assert_eq!(rows[0]["err_source"], source, "{mode}: {}", rows[0]);
    }
}

async fn image_ledger(dir: &std::path::Path) -> Env {
    use ciallopa_core::Router as _;
    let mut e = env_usage(300, Some(usage_recorder(dir))).await;
    let router = Arc::new(ciallopa_routing::CpaRouter::new(Default::default()));
    for id in ["a", "b"] {
        router.reset_account_quota(&id.to_string(), std::time::SystemTime::now());
    }
    e.state.router = router;
    e.proxy = serve(ciallopa::build_app(e.state.clone())).await;
    e
}

fn assert_no_image_weight(e: &Env) {
    let ledgers = e.state.router.cycle_share_baselines();
    for id in ["a", "b"] {
        assert!(ledgers[id].interval_weights.is_empty());
    }
}

#[tokio::test]
async fn direct_image_read_failure_after_completed_discards_usage() {
    let d = tempfile::tempdir().unwrap();
    let e = image_ledger(d.path()).await;
    let mut response = e
        .post("/v1/images/generations")
        .header("x-test-mode", "image_sse_late_error")
        .json(&json!({"prompt":"cat","stream":true}))
        .send()
        .await
        .unwrap();
    let first = response.chunk().await.unwrap().unwrap();
    assert!(std::str::from_utf8(&first)
        .unwrap()
        .contains("image_edit.completed"));
    e.mock.release.notify_one();
    assert!(response.bytes().await.is_err());
    assert_eq!(wait_rows(&e, 1).await[0]["error"], "stream_read_error");
    assert_no_image_weight(&e);
}

#[tokio::test]
async fn image_wrapper_reports_limit_once_and_records_it() {
    let d = tempfile::tempdir().unwrap();
    let e = image_ledger(d.path()).await;
    for (mode, limit) in [
        ("image_many_items", "item count"),
        ("image_large_output", "serialized output bytes"),
    ] {
        for stream in [false, true] {
            let r = e
                .post("/v1/images/generations")
                .header("x-test-mode", mode)
                .json(&json!({"model":"gpt-image-1","prompt":"cat","stream":stream}))
                .send()
                .await
                .unwrap();
            assert_eq!(r.status(), if stream { 200 } else { 502 });
            let body = r.text().await.unwrap();
            assert!(body.len() < 256);
            let data = if stream {
                body.strip_prefix("event: error\ndata: ")
                    .unwrap()
                    .strip_suffix("\n\n")
                    .unwrap()
            } else {
                &body
            };
            let error: serde_json::Value = serde_json::from_str(data).unwrap();
            assert_eq!(error["error"]["type"], "image_output_too_large");
            assert!(error["error"]["message"].as_str().unwrap().contains(limit));
        }
    }
    let rows = wait_rows(&e, 4).await;
    assert_no_image_weight(&e);
    assert_eq!(rows.len(), 4);
    for row in rows {
        assert_eq!(row["error"], "image_output_too_large");
        assert_eq!(row["err_source"], "stream");
        let detail: serde_json::Value = detail_of(&e, row["request_id"].as_str().unwrap(), true)
            .await
            .json()
            .await
            .unwrap();
        let message = detail["message"].as_str().unwrap();
        assert!(message.contains("item count") || message.contains("serialized output bytes"));
    }
}

#[tokio::test]
async fn codex_images_only_post_observes_native_wire_and_usage() {
    let dir = tempfile::tempdir().unwrap();
    let rec = usage_recorder(dir.path());
    let mock = Mock::default();
    const SSE: &str = concat!(
        "event: image_edit.completed\r\n",
        "data: {\"type\":\"image_edit.completed\",\"b64_json\":\"YQ==\",",
        "\"usage\":{\"input_tokens\":0,\"output_tokens\":100}}\r\n\r\n"
    );
    const JSON: &str =
        r#"{"data":[{"b64_json":"YQ=="}],"usage":{"input_tokens":0,"output_tokens":100}}"#;
    async fn echo(
        State(m): State<Mock>,
        method: http::Method,
        uri: http::Uri,
        h: HeaderMap,
        b: Bytes,
    ) -> Response {
        m.record(&h, &b);
        let r = Response::builder()
            .header("x-path", uri.to_string())
            .header("x-method", method.as_str());
        if method == http::Method::POST && uri.path().ends_with("/edits") {
            r.header("content-type", "text/event-stream")
                .body(Body::from(SSE))
                .unwrap()
        } else {
            r.header("content-type", "application/json")
                .body(Body::from(JSON))
                .unwrap()
        }
    }
    let up = serve(Router::new().fallback(echo).with_state(mock.clone())).await;
    let cfg = Config::parse(&format!(
        "api_keys=['{KEY}']\nupstream='http://{up}/backend-api'\n[images]\nenabled=false"
    ))
    .unwrap();
    let state = proxy_state(
        cfg,
        Arc::new(Store::new(&["a"])),
        Arc::new(Rec::default()),
        Some(rec.clone()),
    );
    let base = format!("http://{}", serve(ciallopa::build_app(state)).await);
    let client = http_client();
    let form = multipart(&[
        ("image", Some("one.png"), "bytes"),
        ("model", None, "custom-image"),
    ]);
    let raw = r#"{ "prompt" : "cat", "unknown": 123 }"#;
    for (method, path, ct, body) in [
        ("POST", "codex/images/generations", "application/json", raw),
        (
            "POST",
            "codex/images/edits",
            "multipart/form-data; boundary=XB",
            form.as_str(),
        ),
        ("PUT", "codex/images/edits", "application/json", raw),
        (
            "POST",
            "codex/images/generations/other",
            "application/json",
            raw,
        ),
        ("POST", "other", "application/json", raw),
    ] {
        let r = client
            .request(
                method.parse().unwrap(),
                format!("{base}/backend-api/{path}?x=a%2Fb&x=2"),
            )
            .bearer_auth(KEY)
            .header("originator", "custom_codex")
            .header("user-agent", "custom-agent")
            .header("x-codex-turn-metadata", r#"{"turn_id":"turn-test"}"#)
            .header("content-type", ct)
            .body(body.to_owned())
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200);
        assert_eq!(
            r.headers()["x-path"],
            format!("/backend-api/{path}?x=a%2Fb&x=2")
        );
        assert_eq!(r.headers()["x-method"], method);
        let text = r.text().await.unwrap();
        if path.ends_with("/edits") && method == "POST" {
            assert_eq!(text, SSE);
        } else {
            assert_eq!(text, JSON);
        }
        let seen = mock.seen.lock().unwrap();
        let (h, b) = seen.last().unwrap();
        assert_eq!(&b[..], body.as_bytes());
        for (k, v) in [
            ("content-type", ct),
            ("originator", "custom_codex"),
            ("user-agent", "custom-agent"),
            ("x-codex-turn-metadata", r#"{"turn_id":"turn-test"}"#),
        ] {
            assert!(h.contains(&(k.to_owned(), v.to_owned())));
        }
    }
    assert_eq!(mock.hits.load(Ordering::SeqCst), 5);
    rec.flush_blocking().unwrap();
    let rows = rec
        .recent(ciallopa_usage::RecentQuery {
            limit: 10,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(rows.len(), 2);
    for row in rows {
        assert_eq!(row.endpoint.as_deref(), Some("images"));
        assert!(row.error.is_none());
        assert_eq!(row.output_tokens, Some(100));
        assert!(row.image_usage.is_some());
        assert!(
            row.model.is_none(),
            "no model inferred for missing or opaque input"
        );
    }
    assert_eq!(
        client
            .post(format!("{base}/v1/images/generations"))
            .bearer_auth(KEY)
            .body(raw)
            .send()
            .await
            .unwrap()
            .status(),
        404
    );
    rec.shutdown();
}

#[tokio::test]
async fn codex_images_429_leaves_text_eligible() {
    let (base, mock) = image_failover_proxy(429).await;
    let client = http_client();
    let r = client
        .post(format!(
            "{}/backend-api/codex/images/generations",
            base.trim_end_matches("/v1")
        ))
        .bearer_auth(KEY)
        .body("{}")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    r.bytes().await.unwrap();
    let text = client
        .post(format!("{base}/responses"))
        .bearer_auth(KEY)
        .header("x-test-mode", "usage")
        .json(&json!({"model":"gpt-6.1-sol","stream":true,"input":"hello"}))
        .send()
        .await
        .unwrap();
    assert_eq!(text.status(), 200);
    text.bytes().await.unwrap();
    let seen = mock.seen.lock().unwrap();
    let accounts: Vec<_> = seen
        .iter()
        .map(|(h, _)| {
            h.iter()
                .find(|(k, _)| k == "chatgpt-account-id")
                .unwrap()
                .1
                .as_str()
        })
        .collect();
    assert_eq!(accounts, ["acct-a", "acct-b", "acct-a"]);
}

#[tokio::test]
async fn wrapper_errors_keep_safe_fields_and_status_after_partial_output() {
    let e = env(300).await;
    for (mode, status, expected) in [
        (
            "moderation",
            400,
            json!({"type":"invalid_request_error","code":"moderation_blocked","message":"blocked","param":"prompt","moderation_details":{"categories":["violence"]}}),
        ),
        (
            "quota",
            429,
            json!({"type":"insufficient_quota","code":"usage_limit_reached","param":null,"message":"quota"}),
        ),
        (
            "param",
            400,
            json!({"type":"invalid_request_error","code":"unsupported_parameter","param":"size","message":"bad size"}),
        ),
        (
            "internal",
            502,
            json!({"type":"server_error","code":"server_error","message":"failed for [REDACTED_EMAIL]"}),
        ),
    ] {
        for stream in [false, true] {
            let r = e
                .post("/v1/images/generations")
                .header("x-test-mode", format!("wrapper-{mode}"))
                .json(&json!({"model":"custom-image","prompt":"cat","stream":stream}))
                .send()
                .await
                .unwrap();
            assert_eq!(r.status(), if stream { 200 } else { status }, "{mode}");
            let text = r.text().await.unwrap();
            let data = if stream {
                assert!(text.starts_with("event: image_generation.partial_image"));
                assert_eq!(text.matches("event: error").count(), 1);
                text.split_once("event: error\ndata: ")
                    .unwrap()
                    .1
                    .trim_end()
            } else {
                &text
            };
            let v: Value = serde_json::from_str(data).unwrap();
            assert_eq!(v["error"], expected, "{mode}");
        }
    }
    assert_eq!(e.mock.hits.load(Ordering::SeqCst), 8);
}

#[tokio::test]
async fn wrapper_http_errors_and_idle_timeouts_use_images_semantics() {
    let e = env(1).await;
    for (mode, stream, status) in [
        ("wrapper-http", false, 400),
        ("idle", false, 504),
        ("idle", true, 200),
    ] {
        let r = e
            .post("/v1/images/generations")
            .header("x-test-mode", mode)
            .json(&json!({"model":"custom-image","prompt":"cat","stream":stream}))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), status);
        let text = r.text().await.unwrap();
        let data = if stream {
            text.strip_prefix("event: error\ndata: ")
                .unwrap()
                .trim_end()
        } else {
            &text
        };
        let v: Value = serde_json::from_str(data).unwrap();
        if mode == "idle" {
            assert_eq!(v["error"]["code"], "idle_timeout");
        } else {
            assert_eq!(
                v["error"],
                json!({"type":"invalid_request_error","param":"size","message":"invalid size","code":"invalid_value"})
            );
        }
    }
    assert_eq!(e.mock.hits.load(Ordering::SeqCst), 3);
}
