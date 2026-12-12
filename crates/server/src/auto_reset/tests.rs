use super::*;

const E: i64 = 1_800_000_000_000;
const LEAD: i64 = 10 * 60_000;

#[test]
fn discovery_keeps_normal_cache_and_warm_failure_intervals() {
    let mut entry = Entry {
        fetched_ms: Some(E),
        ..Default::default()
    };
    assert!(!discovery_stale(Some(&entry), E + LIST_MAX_AGE_MS - 1));
    assert!(discovery_stale(Some(&entry), E + LIST_MAX_AGE_MS));
    entry
        .credits
        .push(credit("c", "available", "2027-01-01T00:00:00Z"));
    entry.error_ms = Some(E + LIST_MAX_AGE_MS);
    assert!(!discovery_stale(
        Some(&entry),
        E + LIST_MAX_AGE_MS + LIST_RETRY_MS - 1
    ));
    assert!(discovery_stale(
        Some(&entry),
        E + LIST_MAX_AGE_MS + LIST_RETRY_MS
    ));
}

#[test]
fn cold_discovery_retries_once_per_minute_instead_of_missing_a_short_window() {
    let entry = Entry {
        error_ms: Some(E),
        ..Default::default()
    };
    assert!(!discovery_stale(Some(&entry), E));
    assert!(!discovery_stale(Some(&entry), E + RETRY_MS - 1));
    assert!(discovery_stale(Some(&entry), E + RETRY_MS));
}

#[test]
fn page_and_sweep_share_the_pending_retry_schedule() {
    let expires = parse_ms("2027-01-01T00:10:00Z").unwrap();
    let cards = vec![
        credit("a", "available", "2027-01-01T00:10:00Z"),
        credit("b", "available", "2027-01-01T00:15:00Z"),
    ];
    let started = expires - 4 * 60_000;
    let mut hist = HashMap::from([("a".into(), h(1, false, started))]);
    let mut pending = ConsumeAttempt {
        id: 1,
        account: "a".into(),
        credit_id: Some("a".into()),
        credit_expires_ms: None,
        redeem_request_id: "rid".into(),
        key: Some(AUTO_LABEL.into()),
        instance: None,
        started_ms: started,
        finished_ms: None,
        status: ConsumeStatus::Pending,
        http_status: None,
        code: None,
        windows_reset: None,
        error: None,
    };
    let now = started + RETRY_MS / 2;
    assert_eq!(
        next_due(&cards, &hist, LEAD, now),
        Some(now),
        "another card is due"
    );
    assert_eq!(
        next_account_due(&cards, &hist, Some(&pending), LEAD, now),
        Some(started + RETRY_MS)
    );
    hist.get_mut("a").unwrap().tries = MAX_TRIES;
    assert_eq!(
        next_account_due(&cards, &hist, Some(&pending), LEAD, now),
        None
    );
    assert_eq!(
        next_account_due(&cards, &hist, Some(&pending), LEAD, expires + 1),
        Some(expires + 1)
    );
    pending.key = Some("admin".into());
    assert_eq!(
        next_account_due(&cards, &hist, Some(&pending), LEAD, now),
        None
    );
}

fn h(tries: u32, stop: bool, last_ms: i64) -> Hist {
    Hist {
        tries,
        stop,
        last_ms,
    }
}

#[test]
fn recovery_window_covers_every_valid_automatic_lead() {
    let mut cfg = Config::default();
    cfg.ui.reset_credits_auto_lead_mins = (ciallopa_usage::reset::PENDING_REUSE_MS / 60_000) as u64;
    assert!(cfg.validate().is_ok());
    cfg.ui.reset_credits_auto_lead_mins += 1;
    assert!(
        cfg.validate().is_err(),
        "history must widen if the allowed lead grows"
    );
}

#[test]
fn pending_decision_table() {
    let now = E - 5 * 60_000;
    let cards = vec![credit(
        "c",
        "available",
        &chrono::DateTime::from_timestamp_millis(E)
            .unwrap()
            .to_rfc3339(),
    )];
    let base = ConsumeAttempt {
        id: 1,
        account: "a".into(),
        credit_id: Some("c".into()),
        credit_expires_ms: None,
        redeem_request_id: "same-id".into(),
        key: Some(AUTO_LABEL.into()),
        instance: None,
        started_ms: 0,
        finished_ms: None,
        status: ConsumeStatus::Pending,
        http_status: None,
        code: None,
        windows_reset: None,
        error: None,
    };
    for (label, tries, stop, last, at, credit_id, key, expected) in [
        (
            "retry",
            1,
            false,
            now - RETRY_MS,
            now,
            Some("c"),
            AUTO_LABEL,
            Decision::Retry {
                credit: "c",
                rid: "same-id",
            },
        ),
        (
            "spacing",
            1,
            false,
            now,
            now,
            Some("c"),
            AUTO_LABEL,
            Decision::Wait(now + RETRY_MS),
        ),
        (
            "cap",
            MAX_TRIES,
            false,
            0,
            now,
            Some("c"),
            AUTO_LABEL,
            Decision::Skip(SkipReason::GivenUp),
        ),
        (
            "terminal",
            1,
            true,
            0,
            now,
            Some("c"),
            AUTO_LABEL,
            Decision::Skip(SkipReason::GivenUp),
        ),
        (
            "expired",
            1,
            false,
            0,
            E,
            Some("c"),
            AUTO_LABEL,
            Decision::Expire,
        ),
        (
            "manual",
            1,
            false,
            0,
            now,
            Some("c"),
            "admin",
            Decision::Skip(SkipReason::ManualPending),
        ),
        (
            "no card id",
            1,
            false,
            0,
            now,
            None,
            AUTO_LABEL,
            Decision::Skip(SkipReason::ManualPending),
        ),
    ] {
        let p = ConsumeAttempt {
            credit_id: credit_id.map(str::to_string),
            credit_expires_ms: None,
            key: Some(key.into()),
            ..base.clone()
        };
        let hist = HashMap::from([("c".into(), h(tries, stop, last))]);
        assert_eq!(
            decide(at, LEAD, &cards, &hist, Some(&p)),
            expected,
            "{label}"
        );
    }
    assert_eq!(
        decide(now, LEAD, &[], &HashMap::new(), Some(&base)),
        Decision::Retry {
            credit: "c",
            rid: "same-id"
        }
    );
    assert_eq!(
        decide(now, LEAD, &cards, &HashMap::new(), None),
        Decision::Fresh { credit: "c" }
    );
    assert_eq!(
        decide(E - LEAD - 1, LEAD, &cards, &HashMap::new(), None),
        Decision::Wait(E - LEAD)
    );
    assert_eq!(
        decide(E, LEAD, &cards, &HashMap::new(), None),
        Decision::Skip(SkipReason::NothingDue)
    );
}

#[test]
fn window_is_lead_before_expiry() {
    assert!(!due(E, None, LEAD, E - LEAD - 1));
    assert!(due(E, None, LEAD, E - LEAD));
    assert!(due(E, None, LEAD, E - 1));
    // never at or after expiry
    assert!(!due(E, None, LEAD, E));
    assert!(!due(E, None, LEAD, E + 1));
}

#[test]
fn retries_are_spaced_capped_and_stop() {
    let t = E - LEAD;
    assert!(!due(E, Some(&h(1, false, t)), LEAD, t + RETRY_MS - 1));
    assert!(due(E, Some(&h(1, false, t)), LEAD, t + RETRY_MS));
    assert!(due(E, Some(&h(4, false, t)), LEAD, t + RETRY_MS));
    assert!(!due(E, Some(&h(5, false, t)), LEAD, t + RETRY_MS));
    assert!(!due(E, Some(&h(1, true, t)), LEAD, t + RETRY_MS));
    // a retry gap that would end at/after expiry: no more tries
    assert!(!due(E, Some(&h(1, false, E - 1000)), LEAD, E - 1));
}

fn credit(id: &str, status: &str, exp: &str) -> Credit {
    Credit {
        id: id.into(),
        reset_type: None,
        status: Some(status.into()),
        granted_at: None,
        expires_at: Some(exp.into()),
        title: None,
        description: None,
    }
}

#[test]
fn pick_and_next() {
    let e1 = parse_ms("2027-01-01T00:10:00Z").unwrap();
    let cs = vec![
        credit("used", "redeemed", "2027-01-01T00:05:00Z"),
        credit("c1", "available", "2027-01-01T00:10:00Z"),
        credit("c2", "available", "2027-01-01T00:12:00Z"),
        credit("bad", "available", "soon"),
    ];
    let none = HashMap::new();
    assert_eq!(next_due(&cs, &none, LEAD, 0), Some(e1 - LEAD));
    assert!(pick(&cs, &none, LEAD, e1 - LEAD - 1).is_none());
    assert_eq!(pick(&cs, &none, LEAD, e1 - LEAD).unwrap().id, "c1");
    // c1 gave up (nothing_to_reset): c2 is next, once inside its own window
    let gave = HashMap::from([("c1".to_string(), h(1, true, e1 - LEAD))]);
    assert_eq!(pick(&cs, &gave, LEAD, e1 - 60_000).unwrap().id, "c2");
    assert_eq!(
        next_due(&cs, &gave, LEAD, 0),
        Some(parse_ms("2027-01-01T00:02:00Z").unwrap())
    );
    // nothing after every card expired
    assert_eq!(next_due(&cs, &none, LEAD, e1 + 3_600_000), None);
}

#[test]
fn history_counts_auto_rows_only() {
    let row = |key: &str, credit: &str, status: &str, t: i64| ConsumeAttempt {
        id: t,
        account: "a".into(),
        credit_id: Some(credit.into()),
        credit_expires_ms: None,
        redeem_request_id: "r".into(),
        key: Some(key.into()),
        instance: None,
        started_ms: t,
        finished_ms: None,
        status: status.try_into().unwrap(),
        http_status: None,
        code: None,
        windows_reset: None,
        error: None,
    };
    let rows = vec![
        row(AUTO_LABEL, "c1", "superseded", 1),
        row(AUTO_LABEL, "c1", "failed", 3),
        row("admin", "c1", "done", 4),
        row(AUTO_LABEL, "c2", "done", 2),
    ];
    let hs = history(&rows, "a");
    assert_eq!(hs["c1"], h(2, false, 3));
    assert_eq!(hs["c2"], h(1, true, 2));
    assert!(history(&rows, "b").is_empty());
}
