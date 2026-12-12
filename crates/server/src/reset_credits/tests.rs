use super::*;

#[tokio::test(start_paused = true)]
async fn refresh_fanout_is_bounded_and_concurrent() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let running = AtomicUsize::new(0);
    let peak = AtomicUsize::new(0);
    let start = tokio::time::Instant::now();
    let mut out = for_each_bounded(0..10, 4, |id| {
        let (running, peak) = (&running, &peak);
        async move {
            let n = running.fetch_add(1, Ordering::SeqCst) + 1;
            peak.fetch_max(n, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_secs(5)).await;
            running.fetch_sub(1, Ordering::SeqCst);
            id
        }
    })
    .await;
    out.sort();
    assert_eq!(out, (0..10).collect::<Vec<_>>());
    assert_eq!(peak.load(Ordering::SeqCst), 4);
    assert_eq!(start.elapsed(), Duration::from_secs(15));
}

#[test]
fn consume_classification_table() {
    for (name, code) in [
        ("reset", ConsumeCode::Reset),
        ("nothing_to_reset", ConsumeCode::NothingToReset),
        ("no_credit", ConsumeCode::NoCredit),
        ("already_redeemed", ConsumeCode::AlreadyRedeemed),
    ] {
        let c = classify(Ok((
            201,
            json!({"code": name, "windows_reset": 2}).to_string(),
        )));
        assert_eq!(
            (c.outcome.status, c.code, c.http),
            (ConsumeStatus::Done, Some(code), StatusCode::OK)
        );
        assert_eq!(c.outcome.http_status, Some(201));
        assert_eq!(c.outcome.code.as_deref(), Some(name));
        assert_eq!(c.body, json!({"code": name, "windows_reset": 2}));
    }
    for (reply, expected) in [
        ((200, "garbled"), ConsumeStatus::Pending),
        ((200, r#"{"code":"unknown"}"#), ConsumeStatus::Pending),
        ((400, "bad request"), ConsumeStatus::Failed),
        ((401, "unauthorized"), ConsumeStatus::Failed),
        ((408, "timeout"), ConsumeStatus::Pending),
        ((429, "limited"), ConsumeStatus::Pending),
        ((500, "server error"), ConsumeStatus::Pending),
    ] {
        let c = classify(Ok((reply.0, reply.1.into())));
        assert_eq!(c.http, StatusCode::BAD_GATEWAY);
        assert_eq!(c.outcome.status, expected);
        assert!(c.code.is_none());
        assert!(c.outcome.error.is_some());
    }
    for (error, kind, text) in [
        (
            UpstreamErr::Credentials("missing".into()),
            "credentials",
            "credentials: missing",
        ),
        (
            UpstreamErr::Timeout(10),
            "timeout",
            "send: no answer within 10 s",
        ),
        (
            UpstreamErr::Send("offline".into()),
            "network",
            "send: offline",
        ),
        (
            UpstreamErr::Body("closed".into()),
            "network",
            "read body: closed",
        ),
    ] {
        assert_eq!(error.kind(), kind);
        assert_eq!(error.to_string(), text);
        let c = classify(Err(error));
        assert_eq!(c.outcome.status, ConsumeStatus::Pending);
        assert_eq!(c.outcome.error.as_deref(), Some(text));
        assert!(c.outcome.http_status.is_none());
    }
}

#[test]
fn uuid_shape() {
    let u = uuid_v4();
    assert_eq!(u.len(), 36);
    assert_eq!(&u[14..15], "4");
    assert!(valid_rid(&u));
    assert_ne!(u, uuid_v4());
    assert!(!valid_rid("a b"));
}

#[test]
fn nearest_available_only() {
    let c = |id: &str, st: &str, ex: Option<&str>| Credit {
        id: id.into(),
        reset_type: None,
        status: Some(st.into()),
        granted_at: None,
        expires_at: ex.map(str::to_string),
        title: None,
        description: None,
    };
    let v = vec![
        c("a", "redeemed", Some("2026-01-01T00:00:00Z")),
        c("b", "available", Some("2026-12-01T00:00:00Z")),
        c("c", "available", Some("2026-11-01T00:00:00Z")),
        c("d", "available", None),
    ];
    assert_eq!(nearest(&v).as_deref(), Some("2026-11-01T00:00:00Z"));
}
