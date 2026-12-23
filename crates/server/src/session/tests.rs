#![allow(clippy::unwrap_used)]
use super::*;
use ciallopa_core::Config;
use std::time::Duration;
use tokio::time::advance;

fn setup() -> (tempfile::TempDir, Sessions) {
    let dir = tempfile::tempdir().unwrap();
    let config = Config::parse("[ui]\nsession_idle_ttl='5m'\nsession_max_ttl='10m'").unwrap();
    let users = Arc::new(UserDb::new(dir.path().join("users.db")));
    (dir, Sessions::new(Arc::new(config.into()), users))
}

fn headers(token: &str) -> HeaderMap {
    let mut h = HeaderMap::new();
    h.insert(
        header::COOKIE,
        format!("other=a; {COOKIE}={token}; tail=b")
            .parse()
            .unwrap(),
    );
    h
}

fn issue(s: &Sessions, user_id: i64) -> HeaderMap {
    let token = s.create(user_id, 7, s.limits(), None);
    assert_eq!(token.len(), 43);
    assert_eq!(URL_SAFE_NO_PAD.decode(&token).unwrap().len(), 32);
    headers(&token)
}

fn alive(s: &Sessions, h: &HeaderMap) -> bool {
    s.validate(cookie_id(h).unwrap(), s.limits(), true)
        .is_some()
}

fn count(s: &Sessions, user_id: i64) -> usize {
    s.active
        .read()
        .unwrap()
        .values()
        .filter(|x| x.user_id == user_id)
        .count()
}

#[test]
fn ses01_cookie_attributes_and_secure_only_over_https() {
    let mut h = HeaderMap::new();
    let plain = "ciallopa_session=t; Path=/; HttpOnly; SameSite=Lax; Max-Age=600";
    assert_eq!(cookie(&h, "t", 600), plain);
    h.insert("x-forwarded-proto", "https".parse().unwrap());
    assert_eq!(cookie(&h, "t", 600), format!("{plain}; Secure"));
    h.clear();
    h.insert("cf-visitor", r#"{"scheme":"https"}"#.parse().unwrap());
    assert!(cookie(&h, "", 0).ends_with("Max-Age=0; Secure"));
}

#[test]
fn ses02_tokens_are_stored_by_digest_only() {
    let (_d, s) = setup();
    let token = s.create(1, 7, s.limits(), None);
    let active = s.active.read().unwrap();
    assert!(active.contains_key(&hash(&token)));
    assert!(active.keys().all(|k| k.as_slice() != token.as_bytes()));
}

#[tokio::test(start_paused = true)]
async fn ses03_polls_and_probes_do_not_extend_idle() {
    let (_d, s) = setup();
    let h = issue(&s, 1);
    advance(Duration::from_millis(299_999)).await;
    assert!(alive(&s, &h));
    advance(Duration::from_millis(1)).await;
    assert!(!alive(&s, &h));
    assert!(s.active.read().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn ses03_throttled_activity_slides_only_until_absolute_deadline() {
    let (_d, s) = setup();
    let id = cookie_id(&issue(&s, 1)).unwrap();
    let check = || s.validate(id, s.limits(), false).map(|v| (v.2, v.3));
    let end = s.epoch_ms + 600_000;
    advance(Duration::from_secs(74)).await;
    assert_eq!(check(), Some((end, s.epoch_ms + 300_000)));
    advance(Duration::from_secs(1)).await;
    assert_eq!(check(), Some((end, s.epoch_ms + 375_000)));
    advance(Duration::from_secs(290)).await;
    assert_eq!(check(), Some((end, end)));
    advance(Duration::from_secs(234)).await;
    assert_eq!(check(), Some((end, end)));
    advance(Duration::from_secs(1)).await;
    assert!(check().is_none());
    assert!(s.active.read().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn ses03_hot_ttl_changes_apply_to_existing_sessions() {
    for absolute in [false, true] {
        let (_d, s) = setup();
        let mut cfg = (*s.config.load()).clone();
        cfg.ui.session_idle_ttl = "10m".into();
        s.config.store(cfg.clone());
        let h = issue(&s, 1);
        advance(Duration::from_secs(301)).await;
        if absolute {
            assert!(s
                .validate(cookie_id(&h).unwrap(), s.limits(), false)
                .is_some());
            cfg.ui.session_max_ttl = "5m".into();
        }
        cfg.ui.session_idle_ttl = "5m".into();
        s.config.store(cfg);
        assert!(!alive(&s, &h));
    }
}

#[tokio::test(start_paused = true)]
async fn ses04_05_per_user_cap_evicts_that_users_least_active_session() {
    let (_d, s) = setup();
    let others: Vec<_> = (0..3).map(|_| issue(&s, 2)).collect();
    advance(Duration::from_secs(1)).await;
    let mut mine = Vec::new();
    for _ in 0..MAX_SESSIONS_PER_USER {
        mine.push(issue(&s, 1));
        advance(Duration::from_secs(1)).await;
    }
    // Activity, not creation, decides: the oldest-created session was used last.
    advance(Duration::from_secs(75)).await;
    assert!(s
        .validate(cookie_id(&mine[0]).unwrap(), s.limits(), false)
        .is_some());
    let newest = issue(&s, 1);
    assert_eq!(count(&s, 1), MAX_SESSIONS_PER_USER);
    assert!(alive(&s, &mine[0]));
    assert!(!alive(&s, &mine[1]), "second-oldest by activity is evicted");
    assert!(alive(&s, &newest));
    assert_eq!(count(&s, 2), 3);
    for h in &others {
        assert!(alive(&s, h));
    }
}

#[test]
fn ses06_login_with_an_existing_cookie_replaces_it() {
    let (_d, s) = setup();
    let old = issue(&s, 1);
    let token = s.create(1, 7, s.limits(), cookie_id(&old));
    assert_eq!(count(&s, 1), 1);
    assert!(!alive(&s, &old));
    assert!(alive(&s, &headers(&token)));
}

#[tokio::test(start_paused = true)]
async fn ses07_expired_sessions_are_pruned_before_counting() {
    let (_d, s) = setup();
    let old: Vec<_> = (0..MAX_SESSIONS_PER_USER).map(|_| issue(&s, 1)).collect();
    advance(Duration::from_secs(301)).await;
    let fresh = issue(&s, 1);
    assert_eq!(s.active.read().unwrap().len(), 1);
    assert!(alive(&s, &fresh));
    assert!(!alive(&s, &old[0]));
}

#[test]
fn evict_user_keeps_only_the_new_epoch() {
    let (_d, s) = setup();
    let stale = issue(&s, 1);
    let current = headers(&s.create(1, 8, s.limits(), None));
    let other = issue(&s, 2);
    s.evict_user(1, Some(8));
    assert!(!alive(&s, &stale));
    assert!(alive(&s, &current));
    s.evict_user(1, None);
    assert!(!alive(&s, &current));
    assert!(alive(&s, &other));
}

// ---- dual login limiter ------------------------------------------------------------------

fn ip(n: u32) -> Option<IpAddr> {
    Some(IpAddr::from(n.to_be_bytes()))
}

#[test]
fn ses09_ip_and_username_buckets_lock_independently() {
    let mut l = LoginLimiter::default();
    for i in 0..10 {
        l.charge(ip(1), &format!("user{i}"), 1_000).unwrap();
    }
    assert_eq!(l.charge(ip(1), "fresh", 1_000), Err(300), "IP bucket full");
    for i in 0..10 {
        l.charge(ip(100 + i), "vic", 2_000).unwrap();
    }
    assert_eq!(
        l.charge(ip(999), "vic", 2_000),
        Err(300),
        "user bucket full"
    );
    // Retry-After is the longer of the two waits, rounded up, at least 1 s.
    assert_eq!(l.charge(ip(1), "vic", 301_500), Err(1));
    assert!(l.charge(ip(1), "fresh", 301_500).is_ok());
}

#[test]
fn ses11_a_success_refunds_only_its_own_charge() {
    let mut l = LoginLimiter::default();
    for i in 0..9 {
        l.charge(ip(i), "vic", 1_000).unwrap();
    }
    let ok = l.charge(ip(50), "vic", 1_000).unwrap();
    l.refund(ip(50), "vic", ok);
    l.charge(ip(51), "vic", 1_000).unwrap();
    assert!(l.charge(ip(52), "vic", 1_000).is_err());
}

#[test]
fn ses13_unknown_names_count_and_keys_are_bounded() {
    let mut l = LoginLimiter::default();
    for i in 0..10 {
        l.charge(ip(i), &user_key("Ghost"), 1_000).unwrap();
    }
    assert!(l.charge(ip(77), &user_key(" GHOST "), 1_000).is_err());
    let long = "é".repeat(7 * 1024);
    let key = user_key(&long);
    assert!(key.len() <= USER_KEY_BYTES && !key.is_empty());
}

#[test]
fn ses14_bucket_maps_are_bounded() {
    let mut l = LoginLimiter::default();
    let mut refused = 0;
    for i in 0..2_000u32 {
        if l.charge(ip(i), &format!("u{i}"), 1_000).is_err() {
            refused += 1;
        }
    }
    assert!(l.by_user.len() <= MAX_BUCKETS && l.by_ip.len() <= MAX_BUCKETS);
    assert_eq!(refused, 2_000 - MAX_BUCKETS);
    // Expired buckets make room again.
    assert!(l.charge(ip(5_000), "late", 1_000 + WINDOW_MS).is_ok());
    assert_eq!(l.by_user.len(), 1);
}

/// F-6: a full map never evicts a live bucket (root's failures survive any flood).
#[test]
fn ses15_live_buckets_are_never_evicted() {
    let mut l = LoginLimiter::default();
    for _ in 0..MAX_FAILURES {
        l.charge(ip(1), "root", 1_000).unwrap();
    }
    for i in 0..(MAX_BUCKETS as u32 * 2) {
        let _ = l.charge(ip(10 + i), &format!("junk{i}"), 2_000);
    }
    assert!(l.by_user.contains_key("root"));
    assert_eq!(l.charge(ip(9_999), "root", 3_000), Err(298));
    // A full map of live buckets fails closed for new names.
    let full = l.charge(ip(1), "brand-new", 3_000);
    assert!(matches!(full, Err(s) if (1..=300).contains(&s)), "{full:?}");
}

#[test]
fn source_prefers_cloudflare_then_forwarded_for() {
    let mut h = HeaderMap::new();
    assert_eq!(source(&h), None);
    h.insert("x-forwarded-for", "192.0.2.1, 192.0.2.2".parse().unwrap());
    assert_eq!(source(&h), Some("192.0.2.1".parse().unwrap()));
    h.insert("cf-connecting-ip", "2001:db8::1".parse().unwrap());
    assert_eq!(source(&h), Some("2001:db8::1".parse().unwrap()));
}
