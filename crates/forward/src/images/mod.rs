//! OpenAI Images API on top of Codex, mirroring CPA `executor/codex_openai_images.go`:
//! (a) gpt-image-* models → direct `/codex/images/{generations,edits}` (multipart edits → JSON);
//! (b) anything else → `/codex/responses` with the `image_generation` tool, results reassembled.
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
use ciallopa_core::catalog::ErrorCode;
use http::HeaderMap;
use hyper::body::{Body as HttpBody, Frame, SizeHint};
use serde_json::Value;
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

/// One tracker: streaming branches take it into their producer; buffered responses retain
/// it here until their body is consumed or dropped. Header arrival is never completion.
async fn tracked(
    st: AppState,
    key: crate::Key,
    h: HeaderMap,
    b: crate::reqbody::ReqBody,
    kind: Kind,
) -> Response {
    let mut trk = b.started.and_then(|start| {
        Tracker::start_at(
            &st,
            ciallopa_usage::Transport::Http,
            "images",
            crate::key_label(&key),
            start,
        )
    });
    let b = b.bytes;
    if let Some(t) = trk.as_mut() {
        t.headers(&h);
        t.meta(serde_json::from_slice::<Value>(&b).ok().as_ref());
    }
    let mut r = run(st, h, b, kind, &key, &mut trk).await;
    let Some(mut t) = trk else { return r };
    errors::stamp_request_id(&mut r, &t.record_id());
    t.rec.status = r.status().as_u16();
    t.rec.transport = ciallopa_usage::Transport::Http;
    if let Some(meta) = r.extensions().get::<errors::ErrMeta>() {
        t.meta_err(meta);
    }
    let capture_error = r.status().as_u16() >= 400;
    let (parts, body) = r.into_parts();
    if body.is_end_stream() {
        t.finish(End::Completed);
        return Response::from_parts(parts, body);
    }
    Response::from_parts(
        parts,
        Body::new(RecordedBody {
            body,
            tracker: Some(t),
            capture_error,
        }),
    )
}

// Buffered responses keep their tracker until body completion or drop.
struct RecordedBody {
    body: Body,
    tracker: Option<Tracker>,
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
        if let Some(tracker) = this.tracker.as_mut() {
            let end = match &frame {
                Poll::Ready(Some(Ok(frame))) => {
                    if this.capture_error {
                        if let Some(data) = frame.data_ref() {
                            tracker.error_body(data);
                        }
                    }
                    this.body.is_end_stream().then_some(End::Completed)
                }
                Poll::Ready(Some(Err(e))) => Some(End::Failed {
                    code: ErrorCode::StreamReadError.as_str().into(),
                    source: errors::SRC_NETWORK,
                    message: Some(format!("response body error: {e}")),
                }),
                Poll::Ready(None) => Some(End::Completed),
                Poll::Pending => None,
            };
            if let Some(end) = end {
                this.tracker.take().expect("active tracker").finish(end);
            }
        }
        frame
    }
    fn is_end_stream(&self) -> bool {
        self.tracker.is_none() && self.body.is_end_stream()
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
