use super::pump::{
    ensure_sse_content_type, is_sse, response_read_failure, stream_back_tracked, stream_body,
    Observation, Up,
};
use crate::attempt::{
    others_usable, overload_outcome, rebuild, report_cooling, send_info, Action, Next, Outbound,
    OverloadPlan, Policy, Preparation, SendInfo, MAX_MODEL_UNSUPPORTED_SWITCHES,
};
use crate::classify::{classify, Class, Terminal};
use crate::downstream::observed;
use crate::errors;
use crate::headers::downstream_headers;
use crate::limits::{read_body, BODY_TIMEOUT, ERROR_BODY_LIMIT};
use crate::sse::BOOTSTRAP_MAX;
use crate::timing::switch_jitter;
use crate::usage::{End, StreamObservation, Tracker};
use crate::AppState;
use axum::body::Body;
use axum::response::Response;
use bytes::BytesMut;
use ciallopa_core::catalog::ErrorCode;
use ciallopa_core::Outcome;
use futures::StreamExt;
use http::{HeaderMap, StatusCode};

#[derive(Debug)]
enum PreludeEnd {
    Commit(Commit),
    Quota(Outcome, &'static str),
    /// The code and the event's retry advice ([`crate::classify::frame_headers`]).
    Overloaded(String, HeaderMap),
    ModelUnsupported(String, HeaderMap),
    Encrypted {
        message: String,
        event: String,
    },
    ReadError(reqwest::Error),
    Idle,
}

#[derive(Debug, Clone, Copy)]
enum Commit {
    Content,
    Error,
    Oversize,
    UpstreamEof,
}

struct Prelude {
    buf: BytesMut,
    up: Up,
    progress: StreamObservation,
    /// It holds a `codex.rate_limits` event: the meter of this account.
    metered: bool,
}

impl Prelude {
    async fn read(
        up: Up,
        idle: std::time::Duration,
        mut observe: impl FnMut(&ciallopa_core::QuotaSnapshot),
    ) -> (Self, PreludeEnd) {
        let mut prelude = Self {
            buf: BytesMut::new(),
            up,
            progress: StreamObservation::new(),
            metered: false,
        };
        let mut parsed = 0;
        let end = loop {
            if prelude.buf.len() > BOOTSTRAP_MAX {
                break PreludeEnd::Commit(Commit::Oversize);
            }
            match tokio::time::timeout(idle, prelude.up.next()).await {
                Ok(Some(Ok(chunk))) => {
                    if !chunk.is_empty() {
                        prelude.progress.activity();
                    }
                    let search_from = prelude.buf.len().saturating_sub(3);
                    prelude.buf.extend_from_slice(&chunk);
                    let (events, used) =
                        crate::sse::sse_events_after(&prelude.buf, parsed, search_from);
                    parsed = used;
                    let end = events.into_iter().find_map(|event| {
                        let classified = classify(None, &event);
                        if let Some(ty) = classified.ty.as_deref() {
                            prelude.progress.event(ty);
                        }
                        prelude.metered |= matches!(classified.class, Class::RateLimits(_));
                        let advice = classified.frame_headers();
                        match classified.class {
                            Class::RateLimits(Some((quota, _))) => {
                                // A pre-output error may bypass the body pump entirely.
                                observe(&quota);
                                None
                            }
                            Class::Preamble | Class::RateLimits(None) | Class::Created => None,
                            Class::Terminal(Terminal::Quota(outcome, code)) => {
                                Some(PreludeEnd::Quota(outcome, code))
                            }
                            Class::Terminal(Terminal::Overloaded(code)) => {
                                Some(PreludeEnd::Overloaded(code, advice))
                            }
                            Class::Terminal(Terminal::ModelUnsupported(code)) => {
                                Some(PreludeEnd::ModelUnsupported(code, advice))
                            }
                            Class::Terminal(Terminal::Encrypted(message)) => {
                                Some(PreludeEnd::Encrypted {
                                    message,
                                    event: event.into_owned(),
                                })
                            }
                            Class::Output
                            | Class::Terminal(Terminal::Completed | Terminal::Incomplete) => {
                                Some(PreludeEnd::Commit(Commit::Content))
                            }
                            _ => Some(PreludeEnd::Commit(Commit::Error)),
                        }
                    });
                    if let Some(end) = end {
                        break end;
                    }
                }
                Ok(None) => break PreludeEnd::Commit(Commit::UpstreamEof),
                Ok(Some(Err(error))) => break PreludeEnd::ReadError(error),
                Err(_) => break PreludeEnd::Idle,
            }
        };
        (prelude, end)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Replay {
    SwitchAfterQuota,
    SwitchAfterOverload,
    SwitchAfterModelUnsupported,
    WaitRetry(std::time::Duration),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PreludeVerdict {
    Stream { account_reported: bool },
    Replay(Replay),
    Answer400Encrypted,
    DeliverBuffered,
    TruncatedTail { code: &'static str },
}

struct ReplayCtx {
    others: bool,
    overload_wait: Option<std::time::Duration>,
    quota_switches_left: bool,
    model_unsupported_switches_left: bool,
}

fn prelude_verdict(end: &PreludeEnd, ctx: &ReplayCtx) -> PreludeVerdict {
    match end {
        PreludeEnd::Commit(_) => PreludeVerdict::Stream {
            account_reported: false,
        },
        PreludeEnd::Encrypted { .. } => PreludeVerdict::Answer400Encrypted,
        PreludeEnd::Overloaded(..) if ctx.others => {
            PreludeVerdict::Replay(Replay::SwitchAfterOverload)
        }
        PreludeEnd::Overloaded(..) => match ctx.overload_wait {
            Some(wait) => PreludeVerdict::Replay(Replay::WaitRetry(wait)),
            None => PreludeVerdict::Stream {
                account_reported: true,
            },
        },
        PreludeEnd::ModelUnsupported(..) if ctx.model_unsupported_switches_left => {
            PreludeVerdict::Replay(Replay::SwitchAfterModelUnsupported)
        }
        PreludeEnd::ModelUnsupported(..) => PreludeVerdict::Stream {
            account_reported: true,
        },
        PreludeEnd::Quota(..) if ctx.quota_switches_left => {
            PreludeVerdict::Replay(Replay::SwitchAfterQuota)
        }
        PreludeEnd::Quota(..) => PreludeVerdict::DeliverBuffered,
        PreludeEnd::ReadError(error) => PreludeVerdict::TruncatedTail {
            code: response_read_failure(error).0,
        },
        PreludeEnd::Idle => PreludeVerdict::TruncatedTail {
            code: ErrorCode::IdleTimeout.as_str(),
        },
    }
}

pub(super) fn is_json(h: &HeaderMap) -> bool {
    h.get(http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.to_ascii_lowercase().contains("json"))
}

/// `send` + stream back, with an SSE bootstrap window: until the first meaningful event,
/// upstream bytes are held; a quota / usage-limit error inside that window cools the
/// account down and transparently replays the same request on another account.
pub(crate) async fn send_streaming(st: &AppState, ob: Outbound, trk: Option<Tracker>) -> Response {
    let record_id = trk.as_ref().map(Tracker::record_id);
    let mut response = send(st, ob, trk).await;
    if let Some(id) = record_id {
        errors::stamp_request_id(&mut response, &id);
    }
    response
}

/// Marks a buffered 200 stream that ended in a quota error, returned as it came.
#[derive(Clone)]
struct RawStream;

async fn refused(response: Response, trk: Option<&mut Tracker>) -> Response {
    let Some(t) = trk else { return response };
    let (parts, body) = response.into_parts();
    let b = axum::body::to_bytes(body, 1 << 20)
        .await
        .unwrap_or_default();
    t.record_response(&parts, &b);
    Response::from_parts(parts, Body::from(b))
}

async fn send(st: &AppState, mut ob: Outbound, mut trk: Option<Tracker>) -> Response {
    let mut budget = Preparation::new(st);
    let idle = budget.idle;
    let max_switches = st.accounts.len().max(1);
    let mut switches = 0usize;
    let mut info = SendInfo::default();
    // Keep the attempt chain even after each send_info batch has been consumed below.
    let mut chain = errors::Attempts::default();
    loop {
        let res = send_info(st, &ob, &mut info, &mut budget, trk.as_mut()).await;
        for a in info.attempts.list.drain(..) {
            chain.push(a);
        }
        if let Some(t) = trk.as_mut() {
            t.rec.retries = info.retries;
            t.attempts(&chain);
            // A failed request that never switched still ran on one account: log it.
            let last_tried = chain
                .list
                .last()
                .map(|a| a.account.clone())
                .filter(|a| !info.tried.contains(a));
            t.accounts(
                &info.tried,
                res.as_ref()
                    .ok()
                    .map(|c| &c.attempt.account)
                    .or(last_tried.as_ref()),
            );
            if let Ok(c) = &res {
                t.quota(c.resp.headers());
            }
        }
        let mut c = match res {
            Ok(c) => c,
            Err(r) => return refused(r, trk.as_mut()).await,
        };
        if c.resp.status().is_success()
            && is_json(c.resp.headers())
            && crate::usage_query(&ob.method, &ob.path)
        {
            let status = c.resp.status().as_u16();
            let mut h = c.resp.headers().clone();
            let body = match read_body(c.resp, ERROR_BODY_LIMIT, BODY_TIMEOUT).await {
                Ok(body) => body,
                Err(failure) => return failure.response(status, &h, false),
            };
            let shown = crate::pool::usage(st, &c.route, &c.attempt.account, &body);
            if shown.is_some() {
                // They describe the body of this one account.
                for name in ["content-length", "etag", "content-md5", "digest"] {
                    h.remove(name);
                }
            }
            c.resp = rebuild(status, &h, shown.unwrap_or(body));
        }
        if !c.resp.status().is_success() || !is_sse(c.resp.headers(), ob.expect_sse) {
            if let Some(t) = trk.as_mut() {
                t.ttft();
            }
            if c.resp.status() == StatusCode::BAD_REQUEST && is_json(c.resp.headers()) {
                // A plain 400 rejection of the encrypted history: same clear message.
                let h = c.resp.headers().clone();
                let b = c.resp.bytes().await.unwrap_or_default();
                let v = serde_json::from_slice::<serde_json::Value>(&b).ok();
                if let Some(msg) = v.as_ref().and_then(crate::encrypted::rejection) {
                    tracing::info!(account = %ciallopa_core::a(&c.attempt.account), "upstream rejected the encrypted content in the request history (HTTP 400)");
                    if let Some(t) = trk.as_mut() {
                        t.rec.status = 400;
                        t.rec.transport = ciallopa_usage::Transport::Http;
                        t.error_headers(&h);
                        t.upstream_error(400, &h);
                        t.encrypted_rejected(&msg, &b, &h);
                    }
                    return crate::encrypted::http_response(v.as_ref());
                }
                c.resp = rebuild(400, &h, b);
            }
            return stream_back_tracked(st, c, trk, ob.expect_sse, false);
        }
        let status = c.resp.status();
        let up_headers = c.resp.headers().clone();
        let mut headers = downstream_headers(c.resp.headers());
        ensure_sse_content_type(&mut headers);
        let (route, account) = (c.route, &c.attempt.account);
        crate::pool::headers(st, &route, account, &mut headers);
        let (prelude, end) = Prelude::read(Up::Live(c.resp.bytes_stream().boxed()), idle, |q| {
            if let Some(at) = route.attempt_at {
                st.router
                    .observe_quota_for_attempt(account, q, at, route.usage_request_id);
            }
        })
        .await;
        if matches!(end, PreludeEnd::Commit(Commit::Content)) {
            info.content_ok(st, &route, account);
        }
        let others = matches!(
            end,
            PreludeEnd::Overloaded(..) | PreludeEnd::ModelUnsupported(..) | PreludeEnd::Quota(..)
        ) && others_usable(st, &st.accounts.accounts(), &route, account);
        // The event's own retry advice wins over the response's headers.
        let advice = match &end {
            PreludeEnd::Overloaded(_, frame) | PreludeEnd::ModelUnsupported(_, frame) => {
                crate::classify::with_response_retry_headers(frame.clone(), &up_headers)
            }
            _ => HeaderMap::new(),
        };
        let overload = if matches!(end, PreludeEnd::Overloaded(..)) {
            Policy::http(&st.config.load().upstream_opts).overload_plan(
                others,
                info.overload_waited,
                &advice,
                st.config.load().upstream_opts.overload_retry_wait_secs,
                switches,
                max_switches,
            )
        } else {
            OverloadPlan::PassThrough
        };
        let confirmed = matches!(end, PreludeEnd::ModelUnsupported(..))
            && st
                .router
                .has_eligible_supporter(&route, account, &st.accounts.accounts());
        let ctx = ReplayCtx {
            others,
            overload_wait: match overload {
                OverloadPlan::WaitRetry(wait)
                    if !st.router.key_share_exhausted(&route, account) =>
                {
                    Some(wait)
                }
                _ => None,
            },
            // An account recovering within the hold is worth the same wait as after an HTTP 429.
            quota_switches_left: others
                || matches!(end, PreludeEnd::Quota(..))
                    && crate::pool::another_in_time(st, &route, account, info.held),
            model_unsupported_switches_left: confirmed
                || (others && info.model_unsupported_switches < MAX_MODEL_UNSUPPORTED_SWITCHES),
        };
        let verdict = prelude_verdict(&end, &ctx);
        // Report and record once, before choosing replay or downstream delivery.
        let failure = match &end {
            PreludeEnd::ModelUnsupported(code, _) => {
                let retry_after = ciallopa_routing::quota::header_retry_after(
                    &advice,
                    std::time::SystemTime::now(),
                );
                if confirmed {
                    Some((
                        Some(Outcome::ModelUnsupported { retry_after }),
                        code.clone(),
                        Next::Switch,
                    ))
                } else {
                    let next = if ctx.model_unsupported_switches_left {
                        info.model_unsupported_switches += 1;
                        switches += 1;
                        info.deferred_model_unsupported
                            .push((account.clone(), retry_after));
                        Next::Switch
                    } else {
                        Next::Stop
                    };
                    Some((None, code.clone(), next))
                }
            }
            PreludeEnd::Overloaded(code, _) => Some((
                Some(overload_outcome(
                    st,
                    &route,
                    account,
                    others,
                    ciallopa_upstream::retry::retry_after(&advice),
                )),
                code.clone(),
                overload.next(),
            )),
            PreludeEnd::Quota(outcome, code) => {
                switches += 1;
                Some((
                    Some(outcome.clone()),
                    (*code).into(),
                    if ctx.quota_switches_left {
                        Next::Switch
                    } else {
                        Next::Stop
                    },
                ))
            }
            _ => None,
        };
        if let Some((outcome, code, next)) = failure {
            let cooled = outcome.and_then(|o| report_cooling(st, &route, account, &o));
            let mut attempt = errors::attempt(account, "stream");
            attempt.upstream_request_id = errors::request_id(&up_headers);
            attempt.status = Some(status.as_u16());
            attempt.code = Some(code);
            attempt.body = errors::body_snippet(&prelude.buf);
            attempt.action = Action { cooled, next };
            chain.push(attempt);
            if let Some(t) = trk.as_mut() {
                t.attempts(&chain);
            }
        }
        match verdict {
            PreludeVerdict::Replay(replay) => {
                drop(prelude);
                let account = account.clone();
                match &end {
                    PreludeEnd::Overloaded(code, _) => {
                        info.transient = Some(errors::local(
                            StatusCode::SERVICE_UNAVAILABLE,
                            errors::SRC_STREAM,
                            code,
                            None,
                        ));
                    }
                    PreludeEnd::ModelUnsupported(..) => info.unfit.push(account.clone()),
                    _ => {}
                }
                drop(c.attempt);
                if let Some(t) = trk.as_mut() {
                    t.reset_attempt();
                }
                ob.route = route;
                match replay {
                    Replay::SwitchAfterQuota | Replay::SwitchAfterModelUnsupported => {
                        ob.route.exclude.push(account);
                    }
                    Replay::SwitchAfterOverload => {
                        ob.route.exclude.push(account);
                        let _ = budget
                            .run(Tracker::wait(trk.as_mut(), switch_jitter(st)))
                            .await;
                    }
                    Replay::WaitRetry(wait) => {
                        info.overload_waited = true;
                        let _ = budget
                            .run(Tracker::wait(trk.as_mut(), crate::timing::scale(st, wait)))
                            .await;
                    }
                }
            }
            PreludeVerdict::Answer400Encrypted => {
                let PreludeEnd::Encrypted { message, event } = end else {
                    unreachable!()
                };
                let value = serde_json::from_str::<serde_json::Value>(&event).ok();
                tracing::info!(account = %ciallopa_core::a(account), "upstream rejected the encrypted content in the request history");
                let mut attempt = errors::attempt(account, "stream");
                attempt.upstream_request_id = errors::request_id(&up_headers);
                attempt.status = Some(status.as_u16());
                attempt.code = Some(crate::encrypted::CODE.into());
                attempt.body = errors::body_snippet(event.as_bytes());
                attempt.action = Next::Stop.into();
                chain.push(attempt);
                if let Some(t) = trk.as_mut() {
                    t.attempts(&chain);
                    t.rec.status = 400;
                    t.rec.transport = ciallopa_usage::Transport::Http;
                    t.encrypted_rejected(&message, event.as_bytes(), &up_headers);
                }
                return crate::encrypted::http_response(value.as_ref());
            }
            PreludeVerdict::DeliverBuffered => {
                let PreludeEnd::Quota(outcome, code) = end else {
                    unreachable!()
                };
                let buf = prelude.buf.freeze();
                let mut response = Response::new(Body::from(buf.clone()));
                *response.status_mut() = status;
                *response.headers_mut() = headers;
                response.extensions_mut().insert(RawStream);
                response
                    .extensions_mut()
                    .insert(errors::Origin(account.clone()));
                if let Outcome::RateLimited {
                    retry_after,
                    usage_limit: true,
                    quota,
                } = outcome
                {
                    response.extensions_mut().insert(errors::Recovery {
                        usage_limit: true,
                        // Windows shown along with the error can reset later than it says.
                        after: retry_after.filter(|_| quota.is_none() && !prelude.metered),
                    });
                }
                let response = crate::pool::settle(st, &route, &mut info, response);
                if response.extensions().get::<RawStream>().is_none() {
                    return refused(response, trk.as_mut()).await;
                }
                if let Some(mut t) = trk.take() {
                    t.rec.status = status.as_u16();
                    t.error_body(&buf);
                    t.finish(End::Failed {
                        code: code.into(),
                        source: errors::SRC_STREAM,
                        message: Some(
                            match code {
                                "usage_limit" => "usage limit reached on every available account",
                                "turn_rate_limit_exceeded" => {
                                    "upstream at capacity (turn rate limit)"
                                }
                                _ => "upstream rate limited",
                            }
                            .into(),
                        ),
                    });
                }
                return response;
            }
            PreludeVerdict::TruncatedTail { code } => {
                let (source, message, warn, report) = match &end {
                    PreludeEnd::ReadError(error) => (
                        response_read_failure(error).1,
                        format!("upstream stream error: {error}"),
                        "read_error",
                        !crate::response_body::is_decode_error(error),
                    ),
                    _ => (
                        errors::SRC_NETWORK,
                        format!(
                            "upstream response body produced no data for {}s (idle timeout)",
                            idle.as_secs()
                        ),
                        ErrorCode::IdleTimeout.as_str(),
                        true,
                    ),
                };
                prelude.progress.warn(
                    None,
                    warn,
                    account,
                    errors::request_id(&up_headers).as_deref(),
                    trk.as_ref(),
                );
                if let Some(mut t) = trk.take() {
                    t.rec.status = status.as_u16();
                    t.finish(End::Failed {
                        code: code.into(),
                        source,
                        message: Some(message),
                    });
                }
                if report {
                    st.router.report(&route, account, &Outcome::Transport);
                }
                let meter = crate::pool::SseMeter {
                    st: st.clone(),
                    account: account.clone(),
                    route,
                };
                let buf = meter.rewrite_all(prelude.buf.freeze());
                let body = observed(st.upstream.drain.clone(), None, move |tx| async move {
                    if !buf.is_empty() {
                        let _ = tx.send(Ok(buf)).await;
                    }
                    let _ = tx.send(Ok(errors::truncated_event())).await;
                });
                let mut response = Response::new(body);
                *response.status_mut() = status;
                *response.headers_mut() = headers;
                return response;
            }
            PreludeVerdict::Stream { account_reported } => {
                if let Some(t) = trk.as_mut() {
                    t.rec.status = status.as_u16();
                    if let PreludeEnd::Overloaded(code, _) = &end {
                        t.fail_msg(code, "upstream overloaded on every usable account");
                        t.source(errors::SRC_STREAM);
                    }
                }
                return stream_body(
                    st,
                    status,
                    headers,
                    route,
                    c.tier,
                    c.attempt,
                    prelude.buf.freeze(),
                    prelude.up,
                    trk,
                    Observation::Responses(prelude.progress),
                    idle,
                    account_reported,
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    async fn read_error(decode: bool) -> reqwest::Error {
        let body = if decode {
            reqwest::Body::from("invalid gzip")
        } else {
            reqwest::Body::wrap_stream(futures::stream::iter([Err::<BytesMut, _>(
                std::io::Error::other("read failed"),
            )]))
        };
        let mut response = http::Response::new(body);
        if decode {
            response.headers_mut().insert(
                http::header::CONTENT_ENCODING,
                http::HeaderValue::from_static("gzip"),
            );
        }
        crate::response_body::prepare(response.into())
            .unwrap()
            .bytes()
            .await
            .unwrap_err()
    }

    #[tokio::test]
    async fn prelude_verdict_by_exit_and_available_action() {
        use PreludeVerdict::*;
        let wait = Duration::from_secs(2);
        let stop = ReplayCtx {
            others: false,
            overload_wait: None,
            quota_switches_left: false,
            model_unsupported_switches_left: false,
        };
        let switch = ReplayCtx {
            others: true,
            overload_wait: Some(wait),
            quota_switches_left: true,
            model_unsupported_switches_left: true,
        };
        let busy = PreludeEnd::Overloaded("overloaded".into(), HeaderMap::new());
        let denied = PreludeEnd::ModelUnsupported("model_not_found".into(), HeaderMap::new());
        let quota = PreludeEnd::Quota(
            Outcome::RateLimited {
                retry_after: None,
                usage_limit: true,
                quota: None,
            },
            "usage_limit",
        );
        let reported = Stream {
            account_reported: true,
        };
        for (end, ctx, expected) in [
            (&busy, &stop, reported),
            (
                &busy,
                &ReplayCtx {
                    overload_wait: Some(wait),
                    ..stop
                },
                Replay(super::Replay::WaitRetry(wait)),
            ),
            (&busy, &switch, Replay(super::Replay::SwitchAfterOverload)),
            (&denied, &stop, reported),
            (
                &denied,
                &switch,
                Replay(super::Replay::SwitchAfterModelUnsupported),
            ),
            (&quota, &stop, DeliverBuffered),
            (&quota, &switch, Replay(super::Replay::SwitchAfterQuota)),
            (
                &PreludeEnd::Encrypted {
                    message: String::new(),
                    event: String::new(),
                },
                &stop,
                Answer400Encrypted,
            ),
            (
                &PreludeEnd::Idle,
                &stop,
                TruncatedTail {
                    code: "idle_timeout",
                },
            ),
            (
                &PreludeEnd::ReadError(read_error(false).await),
                &stop,
                TruncatedTail {
                    code: "stream_read_error",
                },
            ),
            (
                &PreludeEnd::ReadError(read_error(true).await),
                &stop,
                TruncatedTail {
                    code: "response_decode_error",
                },
            ),
        ] {
            assert_eq!(prelude_verdict(end, ctx), expected, "{end:?}");
        }
        for commit in [
            Commit::Content,
            Commit::Error,
            Commit::Oversize,
            Commit::UpstreamEof,
        ] {
            assert_eq!(
                prelude_verdict(&PreludeEnd::Commit(commit), &switch),
                Stream {
                    account_reported: false
                }
            );
        }
    }

    /// The overload exit carries the event's retry advice; the response's headers only fill
    /// what the event lacks.
    #[tokio::test]
    async fn prelude_overload_carries_the_event_retry_advice() {
        let wire = concat!(
            "data: {\"type\":\"error\",\"error\":{\"code\":\"server_is_overloaded\",",
            "\"headers\":{\"retry-after\":\"2\"}},\"headers\":{\"retry-after\":\"8\",",
            "\"x-retry-metadata\":\"NO_MORE_RETRY\"}}\n\n"
        );
        let up = Up::Live(
            futures::stream::iter([Ok(bytes::Bytes::from_static(wire.as_bytes()))]).boxed(),
        );
        let (_, end) = Prelude::read(up, Duration::from_secs(1), |_| {}).await;
        let PreludeEnd::Overloaded(code, frame) = end else {
            panic!("{end:?}");
        };
        assert_eq!(code, "server_is_overloaded");
        let mut http = HeaderMap::new();
        http.insert("retry-after", "9".parse().unwrap());
        let advice = crate::classify::with_response_retry_headers(frame, &http);
        assert_eq!(
            ciallopa_upstream::retry::retry_after(&advice),
            Some(Duration::from_secs(2))
        );
        assert!(crate::attempt::no_more_retry(&advice));
    }

    #[tokio::test]
    async fn prelude_read_preserves_the_bootstrap_exit_and_bytes() {
        for (wire, expected) in [
            ("data: {\"type\":\"response.created\"}\n\n", "eof"),
            ("data: {\"type\":\"error\",\"error\":{\"code\":\"bad_input\"}}\n\n", "error"),
            ("data: {\"type\":\"response.failed\"}\n\n", "error"),
            ("data: {\"type\":\"response.completed\"}\n\n", "content"),
            ("data: {\"type\":\"response.incomplete\"}\n\n", "content"),
            ("data: {\"type\":\"response.output_text.delta\",\"delta\":\"hi\"}\n\n", "content"),
            ("data: {\"type\":\"response.failed\",\"response\":{\"error\":{\"code\":\"usage_limit_reached\"}}}\n\n", "quota"),
            ("data: {\"type\":\"service_unavailable_error\"}\n\n", "overload"),
        ] {
            let up = Up::Live(futures::stream::iter(wire.bytes().map(|byte| Ok(bytes::Bytes::from(vec![byte]))).collect::<Vec<_>>()).boxed());
            let (prelude, end) = Prelude::read(up, Duration::from_secs(1), |_| {}).await;
            let actual = match end {
                PreludeEnd::Commit(Commit::UpstreamEof) => "eof",
                PreludeEnd::Commit(Commit::Content) => "content",
                PreludeEnd::Commit(Commit::Error) => "error",
                PreludeEnd::Quota(..) => "quota",
                PreludeEnd::Overloaded(..) => "overload",
                other => panic!("unexpected exit: {other:?}"),
            };
            assert_eq!(actual, expected);
            assert_eq!(prelude.buf, wire);
            assert_eq!(prelude.progress.events, 1);
            if expected == "eof" {
                assert!(matches!(prelude.up, Up::Ended));
            }
        }
        let wire = bytes::Bytes::from(vec![b'x'; BOOTSTRAP_MAX + 1]);
        let up = Up::Live(
            futures::stream::iter([Ok(wire.clone())])
                .chain(futures::stream::pending())
                .boxed(),
        );
        let (prelude, end) = Prelude::read(up, Duration::from_secs(1), |_| {}).await;
        assert!(matches!(end, PreludeEnd::Commit(Commit::Oversize)));
        assert_eq!(prelude.buf, wire);
    }
}
