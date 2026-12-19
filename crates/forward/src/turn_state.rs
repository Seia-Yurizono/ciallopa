//! `x-codex-turn-state` ownership. The upstream hands it out per account (response headers
//! or WS `response.metadata`) and Codex replays it on later requests of that turn.
//! Since codex-rs binds turn state to the auth owner (`ResponsesHttpExecutor`, auth owner
//! generation), it must never reach a *different* account: when ciallopa fails over or a
//! session rebinds, the client still sends the old account's value, so it is dropped here.
use http::HeaderMap;
use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

pub(crate) const HEADER: &str = "x-codex-turn-state";
const TTL: Duration = Duration::from_secs(6 * 3600);
const CAP: usize = 50_000;

static OWNERS: LazyLock<Mutex<HashMap<String, (String, Instant)>>> =
    LazyLock::new(Default::default);

fn value(h: &HeaderMap) -> Option<&str> {
    h.get(HEADER)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|v| !v.is_empty())
}

/// Remember which account issued the turn state in an upstream response (HTTP or WS handshake).
pub(crate) fn learn(resp: &HeaderMap, account: &str) {
    if let Some(v) = value(resp) {
        remember(v, account);
    }
}

pub(crate) fn learn_metadata(event: &serde_json::Value, account: &str) {
    let Some(headers) = event.get("headers").and_then(|h| h.as_object()) else {
        return;
    };
    if let Some(v) = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(HEADER))
        .and_then(|(_, v)| v.as_str())
        .map(str::trim)
        .filter(|v| !v.is_empty())
    {
        remember(v, account);
    }
}

fn remember(v: &str, account: &str) {
    let mut m = OWNERS.lock().unwrap_or_else(|e| e.into_inner());
    if m.len() >= CAP {
        let now = Instant::now();
        m.retain(|_, (_, t)| now.duration_since(*t) < TTL);
        if m.len() >= CAP {
            m.clear();
        }
    }
    m.insert(v.to_string(), (account.to_string(), Instant::now()));
}

/// Drop every turn state issued to `account` (account removed).
pub fn forget_account(account: &str) {
    let mut m = OWNERS.lock().unwrap_or_else(|e| e.into_inner());
    m.retain(|_, (a, _)| a != account);
}

/// Unknown state may be sent to the original account, but cannot follow a switch.
pub(crate) fn keep(v: &str, account: &str, switched: bool) -> bool {
    let m = OWNERS.lock().unwrap_or_else(|e| e.into_inner());
    m.get(v.trim())
        .filter(|(_, t)| t.elapsed() < TTL)
        .map_or(!switched, |(a, _)| a == account)
}

/// Client headers for an attempt on `account`. The turn state is kept only when it belongs to
/// `account`; with an unknown owner it is kept on the first attempt and dropped after a
/// failover (`switched`), because it was then issued to an account we left.
pub(crate) fn scope<'a>(
    client: &'a HeaderMap,
    account: &str,
    switched: bool,
) -> std::borrow::Cow<'a, HeaderMap> {
    let Some(v) = value(client) else {
        return std::borrow::Cow::Borrowed(client);
    };
    if keep(v, account, switched) {
        return std::borrow::Cow::Borrowed(client);
    }
    tracing::debug!(%account, "dropping x-codex-turn-state issued to another account");
    let mut h = client.clone();
    h.remove(HEADER);
    std::borrow::Cow::Owned(h)
}

/// Remove just the metadata member. Let serde skip whole JSON values so strings, nested
/// objects, numeric literals and whitespace in the rest of a create stay byte-for-byte intact.
pub(crate) fn without_body_state(text: &str) -> Option<String> {
    use serde::de::IgnoredAny;
    fn take<'a, T: serde::Deserialize<'a>>(s: &'a str) -> Option<(T, &'a str)> {
        let mut stream = serde_json::Deserializer::from_str(s).into_iter::<T>();
        let value = stream.next()?.ok()?;
        Some((value, &s[stream.byte_offset()..]))
    }
    fn member<'a>(object: &'a str, name: &str) -> Option<(&'a str, &'a str)> {
        let mut rest = object.trim_start().strip_prefix('{')?;
        loop {
            let (key, tail) = take::<String>(rest)?;
            let value = tail.trim_start().strip_prefix(':')?;
            if key == name {
                return Some((rest, value));
            }
            rest = take::<IgnoredAny>(value)?
                .1
                .trim_start()
                .strip_prefix(',')?;
        }
    }
    let (_, metadata) = member(text, "client_metadata")?;
    let (start, value) = member(metadata, HEADER)?;
    let before = &text[..text.len() - start.len()];
    let (_, after) = take::<IgnoredAny>(value)?;
    let (before, after) = match after.trim_start().strip_prefix(',') {
        Some(rest) => (before, rest),
        None => (before.strip_suffix(',').unwrap_or(before), after),
    };
    Some([before, after].concat())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn hm(v: &'static str) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(HEADER, v.parse().unwrap());
        h
    }
    #[test]
    fn owner_rules() {
        learn(&hm("ts-unit-a"), "a");
        assert!(scope(&hm("ts-unit-a"), "a", true).contains_key(HEADER));
        assert!(!scope(&hm("ts-unit-a"), "b", false).contains_key(HEADER));
        // unknown owner: kept first, dropped after failover
        assert!(scope(&hm("ts-unit-x"), "b", false).contains_key(HEADER));
        assert!(!scope(&hm("ts-unit-x"), "b", true).contains_key(HEADER));
        assert!(scope(&HeaderMap::new(), "b", true).is_empty());
    }

    #[test]
    fn body_state_removal_preserves_wire_bytes() {
        let prefix = r#" { "input":[{"x-codex-turn-state":"unrelated"}], "client_metadata" : {"#;
        let suffix = r#"}, "tools":[{"number":1.00e+08,"id":"\u0031"}],"additional_tools":[] }"#;
        for (before, after) in [
            (r#""x-codex-turn-state":"ts""#, ""),
            (
                r#""x-codex-turn-state":"ts","turn_id":"t""#,
                r#""turn_id":"t""#,
            ),
            (
                r#""a":{} , "x-codex-turn-\u0073tate":"t,\"s", "b":1"#,
                r#""a":{} , "b":1"#,
            ),
            (
                r#""a":{"b":[true,null]}, "x-codex-turn-state":"ts""#,
                r#""a":{"b":[true,null]}"#,
            ),
        ] {
            let input = format!("{prefix}{before}{suffix}");
            let expected = format!("{prefix}{after}{suffix}");
            assert_eq!(
                without_body_state(&input).as_deref(),
                Some(expected.as_str())
            );
        }
    }
}
