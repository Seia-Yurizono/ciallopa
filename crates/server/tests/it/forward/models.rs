use super::scaffold::*;
use super::*;

#[tokio::test]
async fn models_cached_and_wham_passthrough() {
    let e = env(300).await;
    let expected: serde_json::Value = serde_json::from_str(MODELS_BODY).unwrap();
    for path in [
        "/v1/models?client_version=1",
        "/backend-api/codex/models?client_version=1",
        "/v1/models?client_version=1",
    ] {
        let r = e
            .http
            .get(format!("http://{}{path}", e.proxy))
            .bearer_auth(KEY)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200);
        assert_eq!(
            r.json::<serde_json::Value>().await.unwrap(),
            expected,
            "{path}"
        );
        assert_eq!(e.mock.hits.load(Ordering::SeqCst), 2, "{path}");
    }
    let r = e
        .http
        .get(format!("http://{}/api/codex/usage", e.proxy))
        .header("x-api-key", KEY)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(e.mock.hits.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn bounded_models_body_is_not_cached_when_incomplete() {
    let e = env(30).await;
    let mut cfg = (*e.config.load()).clone();
    cfg.upstream_opts.time_unit = Duration::from_secs(1);
    e.config.store(cfg);
    for attempt in 1..=2 {
        let response = e
            .http
            .get(format!("http://{}/v1/models", e.proxy))
            .bearer_auth(KEY)
            .header("x-test-mode", "models_too_large")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 502);
        assert!(response.bytes().await.unwrap().len() < 1024);
        assert_eq!(e.mock.hits.load(Ordering::SeqCst), attempt * 2);
    }
}
