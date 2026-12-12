//! Gateway observation times use the record's monotonic start; none measure client receipt.
//! None means unobserved or inapplicable and is never stored as zero.
use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;

/// Longest stored id string (bytes).
pub const MAX_ID_LEN: usize = 128;

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Observation {
    /// Ingress to the first upstream send (WS turn: first send or redial).
    pub prep_ms: Option<u32>,
    /// Total credential acquisition and forced refresh time across attempts.
    pub cred_ms: Option<u32>,
    /// Total cooldown, switch jitter and retry waits across attempts.
    pub hold_ms: Option<u32>,
    /// Final attempt headers (WS: 101), relative to ingress and to send start.
    pub headers_at_ms: Option<u32>,
    pub send_to_headers_ms: Option<u32>,
    /// `response.id` from `response.created` / the terminal event.
    pub response_id: Option<String>,
    /// Upstream `x-request-id` / `x-oai-request-id` / `cf-ray` (SSE response or WS handshake).
    pub upstream_request_id: Option<String>,

    /// SSE body dropped before EOF or a WS send failed.
    pub down_incomplete: Option<bool>,
}

impl Observation {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// Keep an id only if it is short and made of `[A-Za-z0-9._:-]`; else None.
pub fn clean_id(s: &str) -> Option<String> {
    let s = s.trim();
    (!s.is_empty()
        && s.len() <= MAX_ID_LEN
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-')))
    .then(|| s.to_string())
}

pub(crate) fn insert(c: &Connection, id: i64, o: &Observation) -> rusqlite::Result<()> {
    let mut st = c.prepare_cached(
        "INSERT INTO request_obs(id,prep_ms,cred_ms,hold_ms,headers_at_ms,send_to_headers_ms,
            response_id,up_req_id,down_incomplete) VALUES (?,?,?,?,?,?,?,?,?)",
    )?;
    st.execute(params![
        id,
        o.prep_ms,
        o.cred_ms,
        o.hold_ms,
        o.headers_at_ms,
        o.send_to_headers_ms,
        o.response_id.as_deref().and_then(clean_id),
        o.upstream_request_id.as_deref().and_then(clean_id),
        o.down_incomplete
    ])?;
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ObservationRow {
    pub request_id: String,
    pub ts_ms: i64,
    #[serde(flatten)]
    pub obs: Observation,
}

pub(crate) fn read(c: &Connection, id: i64) -> rusqlite::Result<Option<ObservationRow>> {
    c.query_row(
        "SELECT prep_ms,cred_ms,hold_ms,headers_at_ms,send_to_headers_ms,response_id,up_req_id,down_incomplete
         FROM request_obs WHERE id=?",
        [id],
        |r| {
            Ok(ObservationRow {
                request_id:format!("{id:016x}"),
                ts_ms:id >> crate::SEQ_BITS,
                obs: Observation {
                    prep_ms:r.get(0)?,cred_ms:r.get(1)?,hold_ms:r.get(2)?,
                    headers_at_ms:r.get(3)?,send_to_headers_ms:r.get(4)?,response_id:r.get(5)?,
                    upstream_request_id:r.get(6)?,down_incomplete:r.get(7)?,
                },
            })
        },
    ).optional()
}
