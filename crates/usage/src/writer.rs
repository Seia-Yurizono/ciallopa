//! The single writer thread: batch inserts + periodic retention purge.
use crate::{write, Counters, Msg, QuotaSnapshot, Record, UsageError};
use rusqlite::{Connection, Transaction};
use std::sync::atomic::Ordering;
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

pub(crate) const PURGE_CHUNK: u64 = 20_000;
const PURGE_EVERY: Duration = Duration::from_secs(3600);

enum PurgeState {
    Idle(Instant),
    Backlog(Instant),
    Disabled(Instant),
}
impl PurgeState {
    fn deadline(&self) -> Instant {
        match self {
            Self::Idle(t) | Self::Backlog(t) | Self::Disabled(t) => *t,
        }
    }
    fn tick(&mut self, days: u32, mut purge: impl FnMut() -> bool) -> Instant {
        let now = Instant::now();
        if now >= self.deadline() {
            *self = if days == 0 {
                Self::Disabled(now + Duration::from_secs(60))
            } else if purge() {
                Self::Backlog(Instant::now() + Duration::from_millis(5))
            } else {
                Self::Idle(Instant::now() + PURGE_EVERY)
            };
        }
        self.deadline()
    }
}

#[derive(Default)]
struct Batch {
    rows: Vec<Record>,
    quotas: Vec<QuotaSnapshot>,
    acks: Vec<SyncSender<Result<(), UsageError>>>,
    stop: bool,
}
impl Batch {
    fn take(&mut self, msg: Msg) {
        match msg {
            Msg::Rec(row) => self.rows.push(*row),
            Msg::Quota(q) => self.quotas.push(*q),
            Msg::Flush(ack) => self.acks.push(ack),
            Msg::Stop => self.stop = true,
        }
    }
}

pub(crate) struct Writer {
    pub cycle_share: Arc<OnceLock<crate::cycle_share::Source>>,
    pub conn: Connection,
    pub rx: Receiver<Msg>,
    pub batch_size: usize,
    pub flush: Duration,
    pub retention_days: Arc<std::sync::atomic::AtomicU32>,
    pub counters: Arc<Counters>,
    pub state: write::WriterState,
    pub prices: Arc<arc_swap::ArcSwap<crate::PriceTable>>,
}

impl Writer {
    pub fn run(mut self) {
        let cycle_share = self.cycle_share.clone();
        let mut saved_checkpoints = None;
        let mut purge = PurgeState::Idle(Instant::now());
        let mut next_checkpoint = Instant::now() + Duration::from_secs(60);
        let mut batch = Batch::default();
        loop {
            if Instant::now() >= next_checkpoint {
                if let Some(source) = cycle_share.get() {
                    let _ = source.flush(&self.conn, &mut saved_checkpoints);
                }
                next_checkpoint = Instant::now() + Duration::from_secs(60);
            }
            // Invariant: the first purge chunk runs before receiving or acknowledging Flush.
            let days = self.retention_days.load(Ordering::Relaxed);
            let next_purge = purge.tick(days, || self.purge(days));
            let wait = next_purge
                .min(next_checkpoint)
                .saturating_duration_since(Instant::now())
                .max(Duration::from_millis(1));
            let first = match self.rx.recv_timeout(wait) {
                Ok(msg) => msg,
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => return,
            };
            self.collect_batch(first, &mut batch);
            if !batch.rows.is_empty() || !batch.quotas.is_empty() {
                let n = batch.rows.len() as u64;
                let prices = self.prices.load_full();
                let result = self.in_tx(|tx, state| {
                    write::insert_batch(tx, state, &batch.rows, &batch.quotas, &prices)?;
                    match cycle_share.get() {
                        Some(source) => source.persist(tx, saved_checkpoints.as_ref()),
                        None => Ok(None),
                    }
                });
                match result {
                    Ok(changed) => {
                        // Only a committed checkpoint can suppress a later write.
                        saved_checkpoints = changed.or(saved_checkpoints);
                        self.counters.written.fetch_add(n, Ordering::Relaxed);
                    }
                    Err(error) => {
                        self.counters.write_errors.fetch_add(n, Ordering::Relaxed);
                        tracing::warn!(%error, rows=n, quotas=batch.quotas.len(), "usage batch write failed; rows dropped");
                    }
                }
            }
            batch.rows.clear();
            batch.quotas.clear();
            for ack in batch.acks.drain(..) {
                let result = cycle_share.get().map_or(Ok(()), |source| {
                    source.flush(&self.conn, &mut saved_checkpoints)
                });
                let _ = ack.send(result);
            }
            if batch.stop {
                if let Some(source) = cycle_share.get() {
                    let _ = source.flush(&self.conn, &mut saved_checkpoints);
                }
                let _ = self.conn.execute_batch("PRAGMA optimize");
                return;
            }
        }
    }

    fn collect_batch(&self, first: Msg, batch: &mut Batch) {
        batch.take(first);
        let deadline = Instant::now() + self.flush;
        while !batch.stop
            && batch.rows.len() + batch.quotas.len() < self.batch_size
            && batch.acks.is_empty()
        {
            match self.rx.try_recv() {
                Ok(msg) => batch.take(msg),
                Err(_) => {
                    let left = deadline.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        break;
                    }
                    match self.rx.recv_timeout(left) {
                        Ok(msg) => batch.take(msg),
                        Err(_) => break,
                    }
                }
            }
        }
        if batch.stop {
            while let Ok(msg) = self.rx.try_recv() {
                batch.take(msg);
            }
        }
    }

    fn in_tx<T, E: From<rusqlite::Error>>(
        &mut self,
        f: impl FnOnce(&Transaction<'_>, &mut write::WriterState) -> Result<T, E>,
    ) -> Result<T, E> {
        let result = (|| {
            // IMMEDIATE: the first statement reads `data_version`; a deferred read that later
            // upgrades to a write fails at once (no busy wait) if another connection wrote.
            let tx = self
                .conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            self.state.refresh(&tx)?;
            let value = f(&tx, &mut self.state)?;
            tx.commit()?;
            Ok(value)
        })();
        if result.is_err() {
            self.state.reset();
        }
        result
    }

    fn purge(&mut self, days: u32) -> bool {
        let cutoff = crate::now_ms() - i64::from(days) * 86_400_000;
        match write::purge_step(&mut self.conn, cutoff, PURGE_CHUNK) {
            Ok(progress) => {
                self.state.reset(); // A finished purge can remove cached dictionary ids.
                self.counters
                    .purged
                    .fetch_add(progress.removed, Ordering::Relaxed);
                if !progress.more {
                    let _ = self.conn.execute_batch("PRAGMA optimize");
                }
                progress.more
            }
            Err(error) => {
                tracing::warn!(%error,"usage purge failed");
                false
            }
        }
    }
}
