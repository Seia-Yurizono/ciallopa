//! SSE yield means handed to hyper; WS send completion means accepted by the OS buffer.
use axum::body::Body;
use bytes::Bytes;
use ciallopa_usage::{Record, Recorder};
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::task::Poll;
use std::time::Instant;

pub(crate) fn ms_since(start: Instant, at: Instant) -> u32 {
    at.saturating_duration_since(start)
        .as_millis()
        .min(u128::from(u32::MAX)) as u32
}

#[derive(Default)]
pub(crate) struct DownLink(Mutex<LinkPhase>);

// The record stays inline in the existing shared allocation.
#[allow(clippy::large_enum_variant)]
#[derive(Default)]
enum LinkPhase {
    #[default]
    Streaming,
    BodyEnded {
        eof: bool,
    },
    Parked(Record, Arc<Recorder>),
    Emitted,
}

impl DownLink {
    pub(crate) fn new() -> Arc<Self> {
        Arc::default()
    }

    /// Emit a parked record when its body ends or is dropped.
    fn body_done(&self, eof: bool) {
        let parked = {
            let mut s = self.0.lock().unwrap_or_else(|e| e.into_inner());
            match std::mem::replace(&mut *s, LinkPhase::Emitted) {
                LinkPhase::Streaming => {
                    *s = LinkPhase::BodyEnded { eof };
                    None
                }
                LinkPhase::Parked(mut r, sink) => {
                    r.obs.get_or_insert_with(Default::default).down_incomplete = Some(!eof);
                    Some((r, sink))
                }
                phase => {
                    *s = phase;
                    None
                }
            }
        };
        if let Some((r, sink)) = parked {
            sink.record(r);
        }
    }

    /// Wait for downstream observation after upstream completion, except during force drain.
    pub(crate) fn finish(&self, mut rec: Record, sink: Arc<Recorder>, now: bool) {
        let mut s = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(*s, LinkPhase::Streaming) && !now {
            *s = LinkPhase::Parked(rec, sink);
        } else if !matches!(*s, LinkPhase::Emitted) {
            if let LinkPhase::BodyEnded { eof } = *s {
                rec.obs.get_or_insert_with(Default::default).down_incomplete = Some(!eof);
            }
            *s = LinkPhase::Emitted;
            drop(s);
            sink.record(rec);
        }
    }
}

pub(crate) type ObsTx = tokio::sync::mpsc::Sender<Result<Bytes, std::io::Error>>;

/// A single producer can reserve the full queue only after Hyper has polled
/// every chunk. A dropped body closes the receiver instead.
pub(crate) async fn wait_delivered(tx: &ObsTx) -> bool {
    tx.reserve_many(tx.max_capacity()).await.is_ok()
}

struct BodyEnd(Arc<DownLink>);
impl Drop for BodyEnd {
    fn drop(&mut self) {
        self.0.body_done(false);
    }
}

/// Track whether the body reached EOF when `link` is set.
pub(crate) fn observed<F, Fut>(
    drain: Arc<ciallopa_upstream::drain::Drain>,
    link: Option<Arc<DownLink>>,
    f: F,
) -> Body
where
    F: FnOnce(ObsTx) -> Fut,
    Fut: Future<Output = ()> + Send + 'static,
{
    let (tx, mut rx) = tokio::sync::mpsc::channel(16);
    let closed = tx.clone();
    let produce = f(tx);
    let worker = drain.worker();
    tokio::spawn(async move {
        let _worker = worker;
        tokio::select! {
            biased;
            _ = drain.forced() => {}
            _ = closed.closed() => {}
            _ = produce => {}
        }
    });
    let end = link.map(BodyEnd);
    Body::from_stream(futures::stream::poll_fn(move |cx| {
        let r = rx.poll_recv(cx);
        if let (Some(e), Poll::Ready(None)) = (&end, &r) {
            e.0.body_done(true);
        }
        r
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Tmp(std::path::PathBuf);
    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    fn recorder(tag: &str) -> (Tmp, Arc<Recorder>) {
        let dir = std::env::temp_dir().join(format!(
            "cpa-obs-{tag}-{}-{:?}",
            std::process::id(),
            Instant::now()
        ));
        let r = Recorder::open(&ciallopa_core::config::UsageConfig {
            path: dir.join("u.db"),
            ..Default::default()
        })
        .unwrap();
        (Tmp(dir), r)
    }
    async fn obs(r: &Recorder, id: i64) -> Option<ciallopa_usage::Observation> {
        r.flush_blocking().unwrap();
        r.observation(id).await.unwrap().map(|o| o.obs)
    }
    fn chunks(
        n: usize,
    ) -> impl FnOnce(ObsTx) -> std::pin::Pin<Box<dyn Future<Output = ()> + Send>> {
        move |tx| {
            Box::pin(async move {
                for _ in 0..n {
                    if tx
                        .send(Ok(Bytes::from_static(b"0123456789")))
                        .await
                        .is_err()
                    {
                        return;
                    }
                }
            })
        }
    }

    #[tokio::test]
    async fn record_waits_for_body_eof() {
        use futures::StreamExt;
        let (_d, r) = recorder("slow");
        let link = DownLink::new();
        let body = observed(Arc::default(), Some(link.clone()), chunks(40));
        let id = r.ids.next();
        let mut rec = Record::new(id, ciallopa_usage::Transport::Sse, "responses");
        rec.status = 200;
        // Tracker finished first (like a terminal event before the client drained it).
        link.finish(rec, r.clone(), false);
        drop(link);
        assert!(obs(&r, id).await.is_none(), "parked until the body ends");
        let mut s = body.into_data_stream();
        let mut n = 0;
        while let Some(c) = s.next().await {
            n += c.unwrap().len();
        }
        assert_eq!(n, 400);
        let o = obs(&r, id).await.expect("emitted at body EOF");
        assert_eq!(o.down_incomplete, Some(false));
        r.shutdown();
    }

    /// Client gone (body dropped) before the tracker finished: the producer's next send
    /// fails, and the record is emitted immediately when the tracker finishes.
    #[tokio::test]
    async fn dropped_body_marks_failed_send_and_emits() {
        let (_d, r) = recorder("drop");
        let link = DownLink::new();
        let body = observed(Arc::default(), Some(link.clone()), chunks(40));
        drop(body);
        let id = r.ids.next();
        link.finish(
            Record::new(id, ciallopa_usage::Transport::Sse, "responses"),
            r.clone(),
            false,
        );
        let o = obs(&r, id).await.expect("emitted at once");
        assert_eq!(o.down_incomplete, Some(true));
        r.shutdown();
    }

    /// Force drain: emit without waiting for the body.
    #[tokio::test]
    async fn force_emits_without_body_end() {
        let (_d, r) = recorder("force");
        let link = DownLink::new();
        let _body = observed(Arc::default(), Some(link.clone()), chunks(1));
        let id = r.ids.next();
        link.finish(
            Record::new(id, ciallopa_usage::Transport::Sse, "responses"),
            r.clone(),
            true,
        );
        r.flush_blocking().unwrap();
        assert_eq!(r.recent_count(Default::default()).await.unwrap(), 1);
        r.shutdown();
    }
}
