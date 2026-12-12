//! OpenAI Images API on top of Codex, mirroring CPA `executor/codex_openai_images.go`:
//! Native models use `/codex/images/{generations,edits}` (multipart edits become JSON).
//! Custom models use `/codex/responses` with the `image_generation` tool.
mod request;
mod wrapper;

use self::request::Kind;
use self::wrapper::run;
use crate::{
    errors,
    usage::{End, Tracker},
    AppState,
};
use axum::body::Body;
use axum::extract::State;
use axum::response::Response;
use bytes::Bytes;
use http::HeaderMap;
use hyper::body::{Body as HttpBody, Frame, SizeHint};
use std::{
    pin::Pin,
    task::{Context, Poll},
};

pub(crate) async fn generations(
    st: State<AppState>,
    key: crate::Key,
    h: HeaderMap,
    b: crate::reqbody::ReqBody,
) -> Response {
    tracked(st.0, key, h, b, Kind::Generate).await
}

pub(crate) async fn edits(
    st: State<AppState>,
    key: crate::Key,
    h: HeaderMap,
    b: crate::reqbody::ReqBody,
) -> Response {
    tracked(st.0, key, h, b, Kind::Edit).await
}

fn tracker(
    st: &AppState,
    key: &crate::Key,
    h: &HeaderMap,
    b: &crate::reqbody::ReqBody,
) -> Option<Tracker> {
    let mut trk = b.started.and_then(|start| {
        Tracker::start_at(
            st,
            ciallopa_usage::Transport::Http,
            "images",
            crate::key_label(key),
            start,
        )
    });
    if let Some(t) = trk.as_mut() {
        t.headers(h);
    }
    trk
}

/// Inspect metadata only. Codex already chose its wire format, headers and endpoint.
pub(crate) async fn native(
    st: AppState,
    key: crate::Key,
    path: String,
    headers: HeaderMap,
    req: crate::reqbody::ReqBody,
) -> Response {
    let mut trk = tracker(&st, &key, &headers, &req);
    let limit = st.config.load().max_body_mb.saturating_mul(1024 * 1024);
    let parsed = crate::reqbody::inspect_json(&headers, &req.bytes, limit);
    if let Some(t) = &mut trk {
        t.meta(parsed.as_ref());
    }
    let mut route = crate::session_route(&headers, parsed.as_ref(), &key);
    route.images = true;
    let expect_sse = crate::client_wants_sse(&headers, parsed.as_ref());
    let tier = crate::usage::request_tier(parsed.as_ref());
    drop(parsed);
    let ob = crate::attempt::Outbound {
        method: http::Method::POST,
        path,
        headers,
        body: req.bytes,
        route,
        expect_sse,
        decode_response: false,
        tier,
    };
    let r = direct(&st, ob, &mut trk).await;
    recorded(r, trk, None)
}

async fn direct(
    st: &AppState,
    ob: crate::attempt::Outbound,
    trk: &mut Option<Tracker>,
) -> Response {
    let expect_sse = ob.expect_sse;
    match crate::attempt::send_tracked(st, ob, trk).await {
        Ok(c) => crate::http::pump::stream_back_tracked(st, c, trk.take(), expect_sse, true),
        Err(r) => r,
    }
}

/// One tracker: streaming branches take it into their producer; buffered responses retain
/// it here until their body is consumed or dropped. Header arrival is never completion.
async fn tracked(
    st: AppState,
    key: crate::Key,
    h: HeaderMap,
    b: crate::reqbody::ReqBody,
    kind: Kind,
) -> Response {
    let mut trk = tracker(&st, &key, &h, &b);
    // The rest of ReqBody holds the budget reservation through forwarding.
    let r = run(st, h, b.bytes, kind, &key, &mut trk).await;
    recorded(r, trk, None)
}

fn recorded(
    mut r: Response,
    mut trk: Option<Tracker>,
    pending: Option<(wrapper::ImageAttempt, ciallopa_usage::ImageUsage)>,
) -> Response {
    if trk.is_none() && pending.is_none() {
        return r;
    }
    if let Some(t) = trk.as_mut() {
        errors::stamp_request_id(&mut r, &t.record_id());
        t.rec.status = r.status().as_u16();
        t.rec.transport = ciallopa_usage::Transport::Http;
        if let Some(meta) = r.extensions().get::<errors::ErrMeta>() {
            t.meta_err(meta);
        }
    }
    let capture_error = r.status().as_u16() >= 400;
    let (parts, body) = r.into_parts();
    if body.is_end_stream() {
        if let Some(t) = trk {
            t.finish(End::Completed);
        }
        return Response::from_parts(parts, body);
    }
    Response::from_parts(
        parts,
        Body::new(RecordedBody {
            body,
            tracker: trk,
            pending,
            capture_error,
        }),
    )
}

// Buffered responses keep their tracker until body completion or drop.
struct RecordedBody {
    body: Body,
    tracker: Option<Tracker>,
    pending: Option<(wrapper::ImageAttempt, ciallopa_usage::ImageUsage)>,
    capture_error: bool,
}

impl HttpBody for RecordedBody {
    type Data = Bytes;
    type Error = axum::Error;
    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Self::Error>>> {
        let this = &mut *self;
        let frame = Pin::new(&mut this.body).poll_frame(cx);
        if this.tracker.is_some() || this.pending.is_some() {
            let end = match &frame {
                Poll::Ready(Some(Ok(frame))) => {
                    if this.capture_error {
                        if let (Some(data), Some(tracker)) =
                            (frame.data_ref(), this.tracker.as_mut())
                        {
                            tracker.error_body(data);
                        }
                    }
                    this.body.is_end_stream().then_some(End::Completed)
                }
                Poll::Ready(Some(Err(e))) => Some(End::Failed {
                    code: "stream_read_error".into(),
                    source: errors::SRC_NETWORK,
                    message: Some(format!("response body error: {e}")),
                }),
                Poll::Ready(None) => Some(End::Completed),
                Poll::Pending => None,
            };
            if let Some(end) = end {
                if let (End::Completed, Some((attempt, usage))) = (&end, this.pending.take()) {
                    attempt.attribution().settle_image(&usage);
                }
                if let Some(t) = this.tracker.take() {
                    t.finish(end);
                }
            }
        }
        frame
    }
    fn is_end_stream(&self) -> bool {
        self.pending.is_none() && self.tracker.is_none() && self.body.is_end_stream()
    }
    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }
}

fn fail(trk: &mut Option<Tracker>, code: &str, source: &'static str, message: impl Into<String>) {
    if let Some(t) = trk.as_mut() {
        t.fail_msg(code, message);
        t.source(source);
    }
}
