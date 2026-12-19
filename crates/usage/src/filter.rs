use crate::problem::{cause_id, Outcome, Problem};

use crate::{UsageError, SEQ_BITS};
use rusqlite::{params_from_iter, types::Value, Connection, OptionalExtension};
use std::collections::HashMap;

/// A snapshot-local dictionary containing only ids encountered by the query.
pub(crate) struct LabelNames<'a> {
    conn: &'a Connection,
    values: HashMap<i64, Option<String>>,
}
impl<'a> LabelNames<'a> {
    pub fn new(conn: &'a Connection) -> Self {
        Self {
            conn,
            values: HashMap::new(),
        }
    }
    pub fn load(&mut self, ids: impl IntoIterator<Item = Option<i64>>) -> rusqlite::Result<()> {
        for id in ids.into_iter().flatten() {
            if let std::collections::hash_map::Entry::Vacant(entry) = self.values.entry(id) {
                let name = self
                    .conn
                    .prepare_cached("SELECT name FROM labels WHERE id=?1")?
                    .query_row([id], |r| r.get(0))
                    .optional()?;
                entry.insert(name);
            }
        }
        Ok(())
    }
    pub fn get(&self, id: &i64) -> Option<&String> {
        self.values.get(id).and_then(Option::as_ref)
    }
}

pub(crate) fn label_id(c: &Connection, name: &str) -> rusqlite::Result<Option<i64>> {
    c.prepare_cached("SELECT id FROM labels WHERE name = ?1")?
        .query_row([name], |r| r.get(0))
        .optional()
}

pub(crate) fn names_for(
    c: &Connection,
    table: &str,
    ids: impl IntoIterator<Item = i64>,
) -> rusqlite::Result<HashMap<i64, String>> {
    debug_assert!(matches!(table, "labels" | "threads"));
    let ids: std::collections::BTreeSet<_> = ids.into_iter().collect();
    let mut st = c.prepare_cached(&format!(
        "SELECT id,name FROM {table} WHERE id IN (SELECT value FROM json_each(?1))"
    ))?;
    let rows = st.query_map([serde_json::json!(ids).to_string()], |r| {
        Ok((r.get(0)?, r.get(1)?))
    })?;
    rows.collect()
}

/// Resolve literal, Unicode-lowercased substrings against the label dictionary, not
/// every request row. This matches the UI's `toLowerCase().includes()` semantics
/// (not locale-specific case folding or Unicode normalization). `%`, `_`, `\` and
/// SQL punctuation have no special meaning; user text never enters SQL.
///
/// Scan the distinct labels once for all active fields. Bind each matching-id set as
/// one JSON parameter so broad filters cannot exceed SQLite's bind-variable limit.
/// No UDF, schema change or search-index writes are needed. `col` is internal only.
pub(crate) fn contains_filters(
    c: &Connection,
    sql: &mut String,
    params: &mut Vec<Value>,
    fields: &[(&str, &[String])],
) -> rusqlite::Result<bool> {
    let mut active: Vec<_> = fields
        .iter()
        .map(|(col, values)| {
            let needles = values.iter().map(|v| v.to_lowercase()).collect::<Vec<_>>();
            (*col, needles, Vec::<i64>::new())
        })
        .collect();
    if active.is_empty() {
        return Ok(true);
    }
    let mut st = c.prepare("SELECT id, name FROM labels")?;
    let mut rows = st.query([])?;
    while let Some(row) = rows.next()? {
        let name = row.get::<_, String>(1)?.to_lowercase();
        for (_, needles, ids) in &mut active {
            if needles.iter().any(|needle| name.contains(needle)) {
                ids.push(row.get::<_, i64>(0)?);
            }
        }
    }
    for (col, _, ids) in active {
        if ids.is_empty() {
            return Ok(false);
        }
        sql.push_str(&format!(" AND {col} IN (SELECT value FROM json_each(?))"));
        params.push(serde_json::json!(ids).to_string().into());
    }
    Ok(true)
}

/// Account is exact; model, key label and instance are literal, case-insensitive
/// substrings unless the respective exact flag is set. A row must match at least
/// one value in each nonempty dimension.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Filters {
    pub exact_model: bool,
    pub exact_key: bool,
    pub exact_instance: bool,
    pub account: Vec<String>,
    pub model: Vec<String>,
    pub key: Vec<String>,
    /// Exact caller restriction, independent of any requested key fragments.
    pub key_scope: Option<String>,
    pub instance: Vec<String>,
}
impl Filters {
    pub(crate) fn sql(&self, c: &Connection) -> rusqlite::Result<Option<(String, Vec<Value>)>> {
        let mut s = String::new();
        let mut p = vec![];
        let mut partial = Vec::new();
        for (col, value, exact) in [
            ("account", self.account.as_slice(), true),
            ("key", self.key_scope.as_slice(), true),
            ("model", &self.model, self.exact_model),
            ("key", &self.key, self.exact_key),
            ("instance", &self.instance, self.exact_instance),
        ] {
            match value {
                [] => {}
                values if !exact => partial.push((col, values)),
                [v] => {
                    let Some(id) = label_id(c, v)? else {
                        return Ok(None);
                    };
                    s.push_str(&format!(" AND {col} = ?"));
                    p.push(id.into());
                }
                values => {
                    s.push_str(&format!(
                        " AND {col} IN (SELECT id FROM labels WHERE name IN (SELECT value FROM json_each(?)))"
                    ));
                    p.push(serde_json::json!(values).to_string().into());
                }
            }
        }
        if !contains_filters(c, &mut s, &mut p, &partial)? {
            return Ok(None);
        }
        Ok(Some((s, p)))
    }
}

#[derive(Debug, Clone, Default)]
pub struct RecentQuery {
    pub limit: usize,
    /// Only rows started before this time (ms); pagination cursor.
    pub before_ms: Option<i64>,
    /// Exclusive id cursor; unlike a millisecond cursor, preserves rows sharing a timestamp.
    pub before_id: Option<i64>,
    pub since_ms: Option<i64>,
    pub filters: Filters,
    pub errors_only: bool,
    /// Rows to skip (offset paging; `before_id` preserves rows sharing a timestamp).
    pub offset: usize,
    /// Served tier: `priority` (`fast`), `flex` or `standard`.
    pub tier: Option<String>,
    /// Only rows whose requested priority/flex tier was not served.
    pub downgraded: bool,
    /// Error sources (`client`, `local`, `network`, `upstream`, `stream`); empty = any.
    pub sources: Vec<String>,
    /// Exact error code.
    pub error: Option<String>,
    /// Only rows that retried or switched accounts.
    pub retried: bool,
    /// Mutually exclusive request outcome. Prewarm is excluded from the other outcomes.
    pub outcome: Option<Outcome>,
    /// Business requests only, matching summary.count; composes with other filters.
    pub exclude_prewarm: bool,
    /// Only failures of this [`failure_class`] (implies `outcome = failed`; another outcome
    /// matches nothing). An unknown class matches nothing.
    pub failure_class: Option<String>,
    /// Problem bucket ([`crate::problem`]).
    pub problem: Option<Problem>,
    /// Cause within `problem`; a cause that `problem` does not have matches nothing.
    pub cause: Option<String>,
    /// Exact Codex thread (session) id; resolve a fragment first with [`resolve_thread`].
    pub thread: Option<String>,
}

// Both tables use label ids. A missing tier is NULL on requests and 0 on
// rollups, so both match the standard tier and neither matches a named tier.
fn dimensions(c: &Connection, q: &RecentQuery) -> rusqlite::Result<Option<(String, Vec<Value>)>> {
    let Some((mut s, mut ps)) = q.filters.sql(c)? else {
        return Ok(None);
    };
    let Some(tier) = q.tier.as_deref().map(str::trim).filter(|t| !t.is_empty()) else {
        return Ok(Some((s, ps)));
    };
    // Unknown label ⇒ -1 (never a valid id).
    let prio = label_id(c, "priority")?.unwrap_or(-1);
    let flex = label_id(c, "flex")?.unwrap_or(-1);
    match tier.to_ascii_lowercase().as_str() {
        "priority" | "fast" => {
            s.push_str(" AND tier = ?");
            ps.push(prio.into());
        }
        "flex" => {
            s.push_str(" AND tier = ?");
            ps.push(flex.into());
        }
        _ => {
            s.push_str(" AND (tier IS NULL OR tier NOT IN (?, ?))");
            ps.extend([Value::from(prio), Value::from(flex)]);
        }
    }
    Ok(Some((s, ps)))
}

/// WHERE clause (without ORDER/LIMIT) + params for [`recent`] / [`recent_count`].
/// `None` ⇒ nothing can match.
pub(crate) fn recent_where(
    c: &Connection,
    q: &RecentQuery,
) -> rusqlite::Result<Option<(String, Vec<Value>)>> {
    let Some((fsql, fparams)) = dimensions(c, q)? else {
        return Ok(None);
    };
    let hi = q.before_ms.map(|b| (b << SEQ_BITS) - 1).unwrap_or(i64::MAX);
    let lo = q.since_ms.map(|s| s << SEQ_BITS).unwrap_or(0);
    let mut s = format!("id BETWEEN ? AND ?{fsql}");
    let mut ps: Vec<Value> = vec![lo.into(), hi.into()];
    ps.extend(fparams);
    if let Some(t) = q.thread.as_deref().map(str::trim).filter(|t| !t.is_empty()) {
        // Served by the partial `requests_thread` index.
        match c
            .prepare_cached("SELECT id FROM threads WHERE name=?1")?
            .query_row([t], |r| r.get::<_, i64>(0))
            .optional()?
        {
            Some(id) => {
                s.push_str(" AND thread = ?");
                ps.push(id.into());
            }
            None => return Ok(None),
        }
    }
    if let Some(id) = q.before_id {
        s.push_str(" AND id < ?");
        ps.push(id.into());
    }
    if q.errors_only {
        s.push_str(" AND (error IS NOT NULL OR status >= 400)");
    }
    if q.downgraded {
        let prio = label_id(c, "priority")?.unwrap_or(-1);
        let flex = label_id(c, "flex")?.unwrap_or(-1);
        s.push_str(" AND req_tier IN (?, ?) AND (tier IS NULL OR tier != req_tier)");
        ps.extend([Value::from(prio), Value::from(flex)]);
    }
    if !q.sources.is_empty() {
        let ids: Vec<i64> = q
            .sources
            .iter()
            .take(8)
            .map(|n| label_id(c, n.trim()).map(|x| x.unwrap_or(-1)))
            .collect::<rusqlite::Result<_>>()?;
        s.push_str(&format!(
            " AND err_source IN ({})",
            vec!["?"; ids.len()].join(",")
        ));
        ps.extend(ids.into_iter().map(Value::from));
    }
    if let Some(e) = q.error.as_deref().map(str::trim).filter(|e| !e.is_empty()) {
        s.push_str(" AND error = ?");
        ps.push(label_id(c, e)?.unwrap_or(-1).into());
    }
    if q.retried {
        s.push_str(" AND (retries > 0 OR switches > 0)");
    }
    if q.exclude_prewarm {
        s.push_str(" AND outcome != ?");
        ps.push((Outcome::Prewarm as i64).into());
    }
    if let Some(outcome) = q.outcome {
        s.push_str(" AND outcome = ?");
        ps.push((outcome as i64).into());
    }
    if let Some(class) = q.failure_class.as_deref() {
        if !crate::FAILURE_CLASSES.contains(&class) {
            return Ok(None);
        }
        s.push_str(" AND outcome = ? AND cause = ?");
        ps.push((Outcome::Failed as i64).into());
        ps.push(
            cause_id(crate::problem::error_cause(class))
                .expect("known failure class")
                .into(),
        );
        if matches!(class, "local" | "other") {
            s.push_str(if class == "local" {
                " AND err_source = ?"
            } else {
                " AND err_source IS NOT ?"
            });
            ps.push(label_id(c, "local")?.unwrap_or(-1).into());
        }
    }
    if let Some(problem) = q.problem {
        let cause = q.cause.as_deref().map(str::trim).filter(|x| !x.is_empty());
        if cause.is_some_and(|x| !problem.causes().contains(&x)) {
            return Ok(None);
        }
        match problem {
            Problem::All => {}
            Problem::Upstream => {
                let pred = match cause {
                    Some("rescued") => RESCUED,
                    Some(_) => UNRESCUED,
                    None => {
                        s.push_str(&format!(" AND ({RESCUED} OR {UNRESCUED})"));
                        return Ok(Some((s, ps)));
                    }
                };
                s.push_str(&format!(" AND {pred}"));
            }
            Problem::Error | Problem::Unfinished => {
                s.push_str(if problem == Problem::Error {
                    " AND outcome=1"
                } else {
                    " AND outcome IN (2,3,4)"
                });
                if let Some(id) = cause.and_then(cause_id) {
                    s.push_str(" AND cause=?");
                    ps.push(id.into());
                }
            }
        }
    }
    Ok(Some((s, ps)))
}

/// Result of [`resolve_thread`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ThreadMatch {
    /// The full thread id (input was the id itself or a unique fragment of it).
    Exact(String),
    /// No recorded request carries such a thread.
    None,
    /// The fragment fits more than one recorded thread.
    Ambiguous,
}

/// Shortest fragment accepted in place of a full thread id.
pub const THREAD_FRAGMENT_MIN: usize = 8;

/// Resolve a pasted session id: the full id, or a fragment of at least
/// [`THREAD_FRAGMENT_MIN`] chars (`[A-Za-z0-9-]`, ASCII case-insensitive, anywhere in the id,
/// since UUIDv7 ids of one minute share their leading chars). A leading `…` is ignored, so
/// the short form the UI shows can be pasted back.
pub(crate) fn resolve_thread(c: &Connection, input: &str) -> rusqlite::Result<ThreadMatch> {
    let t = input.trim();
    let t = t
        .strip_prefix('…')
        .or_else(|| t.strip_prefix("..."))
        .unwrap_or(t)
        .trim();
    if t.is_empty() || t.len() > 128 {
        return Ok(ThreadMatch::None);
    }
    let used = |id: i64| -> rusqlite::Result<bool> {
        c.query_row(
            "SELECT 1 FROM requests WHERE thread = ?1 LIMIT 1",
            [id],
            |_| Ok(true),
        )
        .optional()
        .map(|x| x.unwrap_or(false))
    };
    if let Some(id) = c
        .prepare_cached("SELECT id FROM threads WHERE name=?1")?
        .query_row([t], |r| r.get::<_, i64>(0))
        .optional()?
    {
        if used(id)? {
            return Ok(ThreadMatch::Exact(t.to_string()));
        }
    }
    if t.len() < THREAD_FRAGMENT_MIN || !t.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
        return Ok(ThreadMatch::None);
    }
    // One scan of `labels` (one row per distinct name); the EXISTS probe uses the thread index.
    let mut st = c.prepare_cached(
        "SELECT l.name FROM threads l WHERE l.name LIKE '%' || ?1 || '%' \
         AND EXISTS(SELECT 1 FROM requests r WHERE r.thread = l.id) LIMIT 2",
    )?;
    let names: Vec<String> = st
        .query_map([t], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut names = names.into_iter();
    Ok(match (names.next(), names.next()) {
        (None, _) => ThreadMatch::None,
        (Some(n), None) => ThreadMatch::Exact(n),
        (Some(_), Some(_)) => ThreadMatch::Ambiguous,
    })
}

// Only dimensions in the hourly primary key can be intersected freely.
// All other predicates keep the exact request-level WHERE clause.
fn count_ranges(
    c: &Connection,
    q: &RecentQuery,
    mut visit: impl FnMut(bool, &str, &[Value]) -> rusqlite::Result<()>,
) -> rusqlite::Result<()> {
    let supported = q.before_id.is_none()
        && q.thread.is_none()
        && q.error.is_none()
        && q.sources.is_empty()
        && !q.errors_only
        && !q.retried
        && !q.downgraded
        && q.failure_class.is_none()
        && matches!(q.problem, None | Some(Problem::All))
        && q.cause.is_none()
        && matches!(q.outcome, None | Some(Outcome::Prewarm));
    // Unlike legacy rollups, hourly_send covers exactly the retained requests.
    // Its earliest hour skips any archived, summary-only prefix.
    let first: Option<i64> = if supported {
        c.prepare_cached("SELECT min(hour_ms) FROM hourly_send")?
            .query_row([], |r| r.get(0))?
    } else {
        None
    };
    let Some(first) = first else {
        if let Some((sql, args)) = recent_where(c, q)? {
            visit(false, &sql, &args)?;
        }
        return Ok(());
    };
    let Some((filter, args)) = dimensions(c, q)? else {
        return Ok(());
    };
    let from = q.since_ms.unwrap_or(0).max(first);
    let to = q
        .before_ms
        .map_or(i64::MAX >> SEQ_BITS, |ms| ms.saturating_sub(1));
    let mut ps = vec![Value::Null; 2];
    ps.extend(args);
    for (agg, lo, hi) in crate::summary::ranges(from, to, true) {
        let column = if agg { "hour_ms" } else { "id" };
        let prewarm = match (agg, q.exclude_prewarm, q.outcome) {
            (_, true, Some(_)) => return Ok(()),
            (true, true, _) => " AND prewarm=0",
            (false, true, _) => " AND outcome!=5",
            (true, _, Some(_)) => " AND prewarm=1",
            (false, _, Some(_)) => " AND outcome=5",
            _ => "",
        };
        let sql = format!("{column} BETWEEN ? AND ?{filter}{prewarm}");
        [ps[0], ps[1]] = crate::summary::bounds(agg, lo, hi).map(Value::from);
        visit(agg, &sql, &ps)?;
    }
    Ok(())
}

/// Total rows matching `q` (ignores `limit`/`offset`).
pub(crate) fn recent_count(c: &Connection, q: &RecentQuery) -> Result<u64, UsageError> {
    let mut total = 0;
    count_ranges(c, q, |agg, w, ps| {
        let select = if agg {
            "SELECT coalesce(sum(req_count+prewarm_count),0) FROM hourly_rollup"
        } else {
            "SELECT count(*) FROM requests"
        };
        total += c
            .prepare_cached(&format!("{select} WHERE {w}"))?
            .query_row(params_from_iter(ps), |r| r.get::<_, i64>(0))? as u64;
        Ok(())
    })?;
    Ok(total)
}

// Materialized outcomes (v25). A completed retry also counts as an upstream fault.
const RESCUED: &str = "(outcome=0 AND (retries>0 OR switches>0))";
const UNRESCUED: &str = "(outcome=1 AND cause != 2 AND err_source IN (SELECT id FROM labels WHERE name IN ('upstream','network','stream')))";

pub(crate) fn problem_counts(
    c: &Connection,
    q: &RecentQuery,
) -> Result<crate::ProblemCounts, UsageError> {
    let q = RecentQuery {
        before_id: None,
        problem: None,
        cause: None,
        ..q.clone()
    };
    let mut out = crate::ProblemCounts::zero();
    count_ranges(c, &q, |agg, w, ps| {
        if agg {
            // Columns after the total follow ERROR_CAUSES, UNFINISHED_CAUSES,
            // then UPSTREAM_CAUSES. Gateway combines the two local classes.
            let mut st = c.prepare_cached(&format!(
                "SELECT sum(req_count+prewarm_count),
                 sum(fc_quota),sum(fc_rate_limit),sum(fc_request),sum(fc_upstream),
                 sum(fc_network),sum(fc_local+fc_other),sum(fc_stream),
                 sum(cancel_count-reconnect_count),sum(reconnect_count),
                 sum(incomplete_count-content_filter_count),sum(content_filter_count),sum(unknown_count),
                 sum(unrescued_count),sum(rescued_count)
                 FROM hourly_rollup WHERE {w} HAVING count(*)>0"
            ))?;
            let mut rows = st.query(params_from_iter(ps))?;
            if let Some(r) = rows.next()? {
                out.all += r.get::<_, i64>(0)? as u64;
                let mut col = 1;
                for problem in [Problem::Error, Problem::Unfinished, Problem::Upstream] {
                    for cause in problem.causes() {
                        out.add(problem, cause, r.get(col)?);
                        col += 1;
                    }
                }
            }
        } else {
            let mut st = c.prepare_cached(&format!(
                "SELECT cause, {RESCUED}, coalesce({UNRESCUED},0), count(*)
                 FROM requests WHERE {w} GROUP BY 1,2,3"
            ))?;
            let mut rows = st.query(params_from_iter(ps))?;
            while let Some(r) = rows.next()? {
                let n: i64 = r.get(3)?;
                out.all += n as u64;
                if let Some(id) = r.get::<_, Option<u8>>(0)?.map(usize::from) {
                    let problem = if id < crate::problem::ERROR_CAUSES.len() {
                        Problem::Error
                    } else {
                        Problem::Unfinished
                    };
                    let cause =
                        crate::problem::cause_name(id).ok_or(rusqlite::Error::InvalidQuery)?;
                    out.add(problem, cause, n);
                }
                if r.get(1)? {
                    out.add(Problem::Upstream, "rescued", n);
                } else if r.get(2)? {
                    out.add(Problem::Upstream, "unrescued", n);
                }
            }
        }
        Ok(())
    })?;
    Ok(out)
}
