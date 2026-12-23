//! Request classification shared by ingestion, backfill and display.
use crate::PREWARM_ENDPOINT;
use ciallopa_core::catalog;

use serde::Serialize;

/// Bucket request failures by quota/rate-limit/request code, then by source.
pub(crate) fn failure_class(
    status: u16,
    error: Option<&str>,
    source: Option<&str>,
    upstream_status: Option<u16>,
) -> &'static str {
    if error.is_some_and(catalog::is_quota_error) {
        return "quota";
    }
    if status == 429
        || (source == Some("upstream") && upstream_status == Some(429))
        || error.is_some_and(catalog::is_rate_limit_error)
    {
        return "rate_limit";
    }
    if error.is_some_and(catalog::is_request_error) {
        return "request";
    }
    match source {
        Some("upstream") => "upstream",
        Some("network") => "network",
        Some("stream") => "stream",
        Some("local") => "local",
        _ => "other",
    }
}

/// Failure classes in display order.
pub const FAILURE_CLASSES: &[&str] = &[
    "quota",
    "rate_limit",
    "request",
    "upstream",
    "network",
    "stream",
    "local",
    "other",
];

/// [`failure_class`] of a stored row, or `None` when the row is not a failure (completed,
/// incomplete, cancelled, unknown outcome or prewarm). Same rules as the summary counts.
pub(crate) fn row_failure_class(
    status: u16,
    error: Option<&str>,
    source: Option<&str>,
    upstream_status: Option<u16>,
    endpoint: Option<&str>,
) -> Option<&'static str> {
    let f = crate::problem::Facts {
        status,
        error,
        source,
        upstream_status,
        endpoint,
        ..Default::default()
    };
    (crate::problem::outcome(&f) == Outcome::Failed)
        .then(|| failure_class(status, error, source, upstream_status))
}

/// Mutually exclusive request outcome; the summary counts use the same rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
#[repr(i64)]
pub enum Outcome {
    Completed,
    Failed,
    Cancelled,
    Incomplete,
    Unknown,
    Prewarm,
}

impl Outcome {
    pub(crate) fn from_id(id: usize) -> rusqlite::Result<Self> {
        [
            Self::Completed,
            Self::Failed,
            Self::Cancelled,
            Self::Incomplete,
            Self::Unknown,
            Self::Prewarm,
        ]
        .get(id)
        .copied()
        .ok_or(rusqlite::Error::InvalidQuery)
    }
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "completed" => Some(Self::Completed),
            "failed" => Some(Self::Failed),
            "cancelled" => Some(Self::Cancelled),
            "incomplete" => Some(Self::Incomplete),
            "unknown" => Some(Self::Unknown),
            "prewarm" => Some(Self::Prewarm),
            _ => None,
        }
    }
}

/// Problem chips on the request list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Problem {
    /// Every business request (prewarm only with `exclude_prewarm` off).
    All,
    /// 报错: the client received an error (outcome `failed`).
    Error,
    /// 上游出错: the upstream side (HTTP, stream or network) failed at least once, including
    /// requests a retry or another account rescued.
    Upstream,
    /// 没答完: client disconnect, upstream `response.incomplete` or an unconfirmed end. Not
    /// counted as failures.
    Unfinished,
}

impl Problem {
    pub const ALL: [Problem; 4] = [
        Problem::All,
        Problem::Error,
        Problem::Upstream,
        Problem::Unfinished,
    ];
    pub fn parse(value: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|p| p.name() == value.trim())
    }
    pub fn name(self) -> &'static str {
        match self {
            Problem::All => "all",
            Problem::Error => "error",
            Problem::Upstream => "upstream",
            Problem::Unfinished => "unfinished",
        }
    }
    pub fn causes(self) -> &'static [&'static str] {
        match self {
            Problem::All => &[],
            Problem::Error => ERROR_CAUSES,
            Problem::Upstream => UPSTREAM_CAUSES,
            Problem::Unfinished => UNFINISHED_CAUSES,
        }
    }
}

/// 报错 causes: 额度 / 限流 / 请求 / 上游 / 网络代理 / 网关 / 流中断.
pub const ERROR_CAUSES: &[&str] = &[
    "quota",
    "rate_limit",
    "request",
    "upstream",
    "network",
    "gateway",
    "stream",
];
/// 上游出错 split: 未救回 / 已救回.
pub const UPSTREAM_CAUSES: &[&str] = &["unrescued", "rescued"];
/// 没答完 reasons: 客户端断开 / 需重连 / 上游截断 / 内容过滤 / 未确认结束.
pub const UNFINISHED_CAUSES: &[&str] = &[
    "client_closed",
    "reconnect",
    "truncated",
    "content_filter",
    "unconfirmed",
];

/// `response.incomplete` reason Codex treats as a normal end of the turn.
pub const INCOMPLETE_INTERRUPTED: &str = "interrupted";
/// `response.incomplete` reason for output stopped by the content filter.
pub const INCOMPLETE_CONTENT_FILTER: &str = "content_filter";

/// Error sources that count as the upstream side for 上游出错.
const UPSTREAM_SOURCES: &[&str] = &["upstream", "stream", "network"];

/// The stored columns the classification reads.
#[derive(Debug, Clone, Copy, Default)]
pub struct Facts<'a> {
    pub status: u16,
    pub error: Option<&'a str>,
    pub source: Option<&'a str>,
    pub upstream_status: Option<u16>,
    pub endpoint: Option<&'a str>,
    /// `response.incomplete` reason; [`INCOMPLETE_INTERRUPTED`] is a normal end.
    pub incomplete: Option<&'a str>,
    pub retries: u32,
    pub switches: u32,
}

/// One row's classification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Class {
    pub outcome: Outcome,
    /// `error`, `unfinished` or null; the user-facing bucket the row belongs to.
    pub problem: Option<&'static str>,
    /// The cause within `problem` ([`ERROR_CAUSES`] or [`UNFINISHED_CAUSES`]).
    pub cause: Option<&'static str>,
    /// In 上游出错 (an upstream-side failure or a rescued request).
    pub upstream_fault: bool,
    /// Completed only after a retry or an account switch.
    pub rescued: bool,
    /// Suggested next steps, most useful first: `refresh_quota`, `account`, `cooldown`,
    /// `attempts`, `egress`, `accounts`, `new_session`, `detail`. The UI only navigates to or
    /// opens existing views for them. A key-share refusal points to `/ui/keys`.
    pub next: Vec<&'static str>,
}

pub fn outcome(f: &Facts) -> Outcome {
    if f.endpoint == Some(PREWARM_ENDPOINT) {
        return Outcome::Prewarm;
    }
    if f.source == Some("client")
        || f.error == Some("client_closed")
        || f.error.is_some_and(catalog::is_lifecycle_error)
    {
        return Outcome::Cancelled;
    }
    if f.error == Some("observation_incomplete") && f.source == Some("local") && f.status < 400 {
        return Outcome::Unknown;
    }
    if f.error.is_some() || f.status >= 400 {
        return Outcome::Failed;
    }
    match f.incomplete {
        Some(r) if r != INCOMPLETE_INTERRUPTED => Outcome::Incomplete,
        _ => Outcome::Completed,
    }
}

/// 报错 cause from a [`failure_class`]: `local` and `other` are the gateway.
pub(crate) fn error_cause(failure_class: &str) -> &'static str {
    match failure_class {
        "quota" => "quota",
        "rate_limit" => "rate_limit",
        "request" => "request",
        "upstream" => "upstream",
        "network" => "network",
        "stream" => "stream",
        _ => "gateway",
    }
}

pub(crate) fn upstream(f: &Facts<'_>, outcome: Outcome, cause: Option<&str>) -> (bool, bool) {
    let rescued = outcome == Outcome::Completed && (f.retries > 0 || f.switches > 0);
    let unrescued = outcome == Outcome::Failed
        && cause.is_some_and(|c| c != "request")
        && f.source.is_some_and(|s| UPSTREAM_SOURCES.contains(&s));
    (rescued, unrescued)
}

pub fn classify(f: &Facts) -> Class {
    let outcome = outcome(f);
    let (problem, cause) = match outcome {
        Outcome::Failed => {
            let class = failure_class(f.status, f.error, f.source, f.upstream_status);
            (Some("error"), Some(error_cause(class)))
        }
        Outcome::Cancelled if f.error.is_some_and(catalog::is_lifecycle_error) => {
            (Some("unfinished"), Some("reconnect"))
        }
        Outcome::Cancelled => (Some("unfinished"), Some("client_closed")),
        Outcome::Incomplete if f.incomplete == Some(INCOMPLETE_CONTENT_FILTER) => {
            (Some("unfinished"), Some("content_filter"))
        }
        Outcome::Incomplete => (Some("unfinished"), Some("truncated")),
        Outcome::Unknown => (Some("unfinished"), Some("unconfirmed")),
        Outcome::Completed | Outcome::Prewarm => (None, None),
    };
    let (rescued, unrescued) = upstream(f, outcome, cause);
    let upstream_fault = rescued || unrescued;
    let code = f.error.unwrap_or("");
    let auth = |s: Option<u16>| matches!(s, Some(401 | 403));
    let next: Vec<&'static str> = if catalog::is_egress_error(code) {
        vec!["egress"]
    } else if rescued {
        vec!["attempts"]
    } else {
        match cause {
            Some("quota") if code == "key_account_cap" => vec!["/ui/keys"],
            Some("quota") => vec!["refresh_quota", "account"],
            Some("rate_limit") => vec!["cooldown"],
            Some("upstream") if code == "invalid_encrypted_content" => vec!["new_session"],
            Some("upstream") if auth(Some(f.status)) || auth(f.upstream_status) => {
                vec!["account"]
            }
            Some("upstream" | "stream") => vec!["attempts"],
            Some("request") => vec!["detail"],
            Some("network") => vec!["egress", "attempts"],
            Some("gateway") if code == "key_subscriptions_unavailable" => vec!["/ui/keys"],
            Some("gateway") if catalog::is_account_error(code) => vec!["accounts"],
            Some("gateway" | "unconfirmed") => vec!["detail"],
            _ => vec![],
        }
    };
    Class {
        outcome,
        problem,
        cause,
        upstream_fault,
        rescued,
        next,
    }
}

/// Whether a classified row matches a `problem` (and optional `cause`) filter.
pub fn matches(c: &Class, problem: Problem, cause: Option<&str>) -> bool {
    let inb = match problem {
        Problem::All => true,
        Problem::Error => c.problem == Some("error"),
        Problem::Unfinished => c.problem == Some("unfinished"),
        Problem::Upstream => c.upstream_fault,
    };
    inb && match (problem, cause) {
        (_, None) => true,
        (Problem::Upstream, Some("rescued")) => c.rescued,
        (Problem::Upstream, Some("unrescued")) => !c.rescued,
        (Problem::Error | Problem::Unfinished, Some(x)) => c.cause == Some(x),
        _ => false,
    }
}

// The order is part of the v25 on-disk format.
pub(crate) fn cause_id(cause: &str) -> Option<i64> {
    ERROR_CAUSES
        .iter()
        .chain(UNFINISHED_CAUSES)
        .position(|&x| x == cause)
        .map(|n| n as i64)
}

pub(crate) fn cause_name(id: usize) -> Option<&'static str> {
    ERROR_CAUSES
        .iter()
        .chain(UNFINISHED_CAUSES)
        .nth(id)
        .copied()
}

/// Request counts per problem and cause under one query (the request list's chips).
#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct ProblemCounts {
    pub all: u64,
    pub error: u64,
    pub upstream: u64,
    pub unfinished: u64,
    /// `{problem: {cause: count}}`, every cause present (zero included).
    pub causes:
        std::collections::BTreeMap<&'static str, std::collections::BTreeMap<&'static str, u64>>,
}

impl ProblemCounts {
    /// Every count zero, every cause present.
    pub fn zero() -> Self {
        let mut out = Self::default();
        for p in [Problem::Error, Problem::Upstream, Problem::Unfinished] {
            out.causes
                .insert(p.name(), p.causes().iter().map(|&c| (c, 0)).collect());
        }
        out
    }

    pub(crate) fn add(&mut self, p: Problem, cause: &'static str, count: i64) {
        let n = count as u64;
        match p {
            Problem::Error => self.error += n,
            Problem::Upstream => self.upstream += n,
            Problem::Unfinished => self.unfinished += n,
            Problem::All => unreachable!("total has no causes"),
        }
        *self
            .causes
            .entry(p.name())
            .or_default()
            .entry(cause)
            .or_default() += n;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_account_cap_is_quota_with_a_key_settings_hint() {
        let class = classify(&Facts {
            status: 429,
            error: Some("key_account_cap"),
            source: Some("local"),
            ..Default::default()
        });
        assert_eq!(class.cause, Some("quota"));
        assert_eq!(class.next, ["/ui/keys"]);
        assert!(!class.upstream_fault);
    }

    #[test]
    fn key_subscriptions_unavailable_points_at_the_key_page() {
        let next = |code| {
            classify(&Facts {
                status: 503,
                error: Some(code),
                source: Some("local"),
                ..Default::default()
            })
            .next
        };
        assert_eq!(next("key_subscriptions_unavailable"), ["/ui/keys"]);
        assert_eq!(next("no_usable_account"), ["accounts"]);
    }
}
