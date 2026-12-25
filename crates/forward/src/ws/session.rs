use super::connect::{connect, TurnStateOrigin};
use super::frames::{busy_frame, error_event, stamp_error_frame, to_up, Head, Message};
use super::Ctx;
use crate::attempt::{quota_plan, Next, OverloadPlan, Policy, MAX_MODEL_UNSUPPORTED_SWITCHES};
use crate::budget::PreparationBudget;
use crate::classify::{classify, Class, Terminal};
use crate::timing;
use crate::usage::{
    endpoint_of, start_attempt, Created, End, QuotaAttempt, StreamObservation, Tracker, WsEnd,
};
use crate::ws_upgrade::DownWs;
use crate::AppState;
use ciallopa_core::catalog::ErrorCode;
use ciallopa_core::{
    Account, AccountId, CooldownReason, Outcome, PoolRecovery, RouteError, RouteRequest,
};
use ciallopa_upstream::drain::{Phase, CUT_FLUSH_MAX};
use ciallopa_upstream::ws::send_message;
use ciallopa_upstream::ws_close::{CloseCode, CloseFrame as UpCloseFrame};
use ciallopa_upstream::{UpstreamWs, WsMessage};
use ciallopa_usage::Transport;
use futures::{SinkExt, StreamExt};
use http::HeaderMap;
use std::time::{Duration, Instant};

/// Codex retries 1012 by reconnecting and replaying full input after an unreplayable quota failure.
const CLOSE_REPLAY: u16 = 1012;

const CLOSE_REPLAY_REASON: &str = "upstream requires HTTP replay";

const CLOSE_INTERNAL: u16 = 1011;

const CLOSE_TOO_BIG: u16 = 1009;

/// How long a failed upstream write waits for the upstream's close frame. An upstream over
/// its message limit (16 MiB for chatgpt.com) often closes before reading the rest, so the
/// send fails first and the 1009 is still unread.
const TOO_BIG_PEEK: Duration = Duration::from_millis(200);

/// Upstream frames kept while a client message is still being written upstream. Reading
/// pauses at either bound until the write finishes (bounded lookahead, like the client side).
const UP_LOOKAHEAD_FRAMES: usize = 64;
const UP_LOOKAHEAD_BYTES: usize = 1 << 20;

struct UpIo {
    tx: futures::stream::SplitSink<UpstreamWs, WsMessage>,
    rx: futures::stream::SplitStream<UpstreamWs>,
}

struct UpLink {
    /// The socket halves; `None` once retired after a refused turn (the socket is then owned
    /// by a bounded background close and is never read or written again).
    io: Option<UpIo>,
    /// Frames read during a pending upstream write, replayed to the relay loop in order.
    queue: UpQueue<tungstenite::Error>,
    account: AccountId,
    gen: u64,
    request_id: Option<String>,
    connected_at: Instant,
}

impl UpLink {
    fn new(ws: UpstreamWs, quota: HeaderMap, account: AccountId, gen: u64) -> Self {
        let (tx, rx) = ws.split();
        Self {
            io: Some(UpIo { tx, rx }),
            queue: UpQueue::default(),
            account,
            gen,
            request_id: crate::errors::request_id(&quota),
            connected_at: Instant::now(),
        }
    }
}

enum Redial<'a> {
    /// The pinned account was disabled, marked needs_relogin, or removed from auth_dir.
    AccountUnavailable,
    ModelCooldown,
    KeyShare,
    /// The pinned account's window is full (serving from purchased credits) while another
    /// account has quota: move at the start of a turn, before anything is sent.
    QuotaFull,
    Overload {
        code: &'a str,
        wait: Option<Duration>,
    },
    ModelUnsupported {
        code: &'a str,
    },
    Quota {
        code: &'static str,
    },
}

enum RedialFailed {
    Budget,
    Refused(axum::response::Response),
    Close(Close),
    WriteFailed,
}

/// The relay observes shutdown between frames, but a send/connect branch can itself be
/// stuck. Give it time to write the normal close frame, then drop it before the process
/// finishes its three-second close grace and flushes the usage writer.
pub(super) async fn finish_on_shutdown(
    drain: std::sync::Arc<ciallopa_upstream::drain::Drain>,
    grace: Duration,
    relay: impl std::future::Future<Output = ()>,
) {
    tokio::pin!(relay);
    tokio::select! {
        _ = &mut relay => {}
        _ = drain.forced() => {
            if tokio::time::timeout(grace, &mut relay).await.is_err() {
                tracing::warn!("shutdown close grace reached; dropping blocked websocket relay");
            }
        }
    }
}

fn close_frame(code: u16, reason: &str) -> Message {
    Message::Close(Some(UpCloseFrame {
        code: CloseCode::from(code),
        reason: reason.into(),
    }))
}

struct Down {
    tx: DownTx,
    rx: DownRx,
    queued: Option<Message>,
}

enum Conn {
    Idle,
    Turn(Turn),
    Cutting {
        turn: Turn,
        until: tokio::time::Instant,
    },
}

impl Conn {
    fn turn(&self) -> Option<&Turn> {
        match self {
            Self::Idle => None,
            Self::Turn(t) | Self::Cutting { turn: t, .. } => Some(t),
        }
    }

    fn turn_mut(&mut self) -> Option<&mut Turn> {
        match self {
            Self::Idle => None,
            Self::Turn(t) | Self::Cutting { turn: t, .. } => Some(t),
        }
    }

    fn take_turn(&mut self) -> Option<Turn> {
        match std::mem::replace(self, Self::Idle) {
            Self::Idle => None,
            Self::Turn(t) | Self::Cutting { turn: t, .. } => Some(t),
        }
    }

    fn cut_until(&self) -> Option<tokio::time::Instant> {
        match self {
            Self::Cutting { until, .. } => Some(*until),
            _ => None,
        }
    }

    fn cut(&mut self, until: tokio::time::Instant) {
        if let Some(turn) = self.take_turn() {
            *self = Self::Cutting { turn, until };
        }
    }
}

struct Turn {
    // An unknown data frame can start a response or be a silent control message.
    // Keep the prior model until the upstream confirms which it was.
    provisional_previous_model: Option<String>,
    is_prewarm: bool,
    created: Option<Created>,
    tier: ciallopa_usage::Tier,
    attempt: Option<QuotaAttempt>,
    _slot: ciallopa_upstream::drain::Lease,
    tracker: Option<Tracker>,
    budget: PreparationBudget,
    /// Time spent waiting for a cooldown, over all redials of the turn.
    held: Duration,
    switches: usize,
    model_unsupported_switches: usize,
    deferred_model_unsupported: Vec<(AccountId, Option<Duration>)>,
    overload_waited: bool,
    overload_reported: bool,
    progress: StreamObservation,
    output_seen: bool,
    phase: TurnPhase,
}

enum TurnPhase {
    Prelude {
        request: Option<Replayable>,
        held: Held,
    },
    /// Output reached the client, so the turn can no longer be replayed: its request copy
    /// and budget reservation are released at once (`Turn::_slot` stays until the turn ends).
    Committed,
}

struct Replayable {
    text: tungstenite::Utf8Bytes,
    _permit: ciallopa_upstream::drain::BodyPermit,
}

#[derive(Default)]
struct Held {
    frames: Vec<Message>,
    bytes: usize,
}

impl Held {
    fn push(&mut self, message: Message) {
        self.bytes += match &message {
            Message::Text(t) => t.len(),
            Message::Binary(b) => b.len(),
            _ => 0,
        };
        self.frames.push(message);
    }
}

impl Turn {
    fn start(&mut self, st: &AppState, account: &AccountId, route: &mut RouteRequest) {
        start_attempt(route, self.tracker.as_mut(), !self.is_prewarm);
        self.attempt = Some(QuotaAttempt::new(st, account.clone(), route));
    }

    fn request(&self) -> Option<tungstenite::Utf8Bytes> {
        match &self.phase {
            TurnPhase::Prelude {
                request: Some(r), ..
            } => Some(r.text.clone()),
            _ => None,
        }
    }

    fn discard_request(&mut self) {
        if let TurnPhase::Prelude { request, .. } = &mut self.phase {
            *request = None;
        }
    }

    fn held(&mut self) -> Vec<Message> {
        match &mut self.phase {
            TurnPhase::Prelude { held, .. } => std::mem::take(held).frames,
            TurnPhase::Committed => Vec::new(),
        }
    }

    /// Drops the replay copy with its reservation and returns the held frames to send.
    fn commit(&mut self) -> Vec<Message> {
        match std::mem::replace(&mut self.phase, TurnPhase::Committed) {
            TurnPhase::Prelude { held, .. } => held.frames,
            TurnPhase::Committed => Vec::new(),
        }
    }
}

enum Flow {
    Continue,
    Close(Close),
}

struct Session {
    st: AppState,
    ctx: Ctx,
    /// `exclude` holds the accounts left during the current turn only.
    route: RouteRequest,
    /// The account the connection was opened on, while it has served no other.
    initial_account: Option<AccountId>,
    up: UpLink,
    down: Down,
    state: Conn,
    max_switches: usize,
    idle: Duration,
    sleep: std::pin::Pin<Box<tokio::time::Sleep>>,
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn relay(
    st: AppState,
    ctx: Ctx,
    route: RouteRequest,
    account: AccountId,
    initial_account: Option<AccountId>,
    down: DownWs,
    up: UpstreamWs,
    gen: u64,
    idle: Duration,
    handshake: HeaderMap,
    handoff: Option<ciallopa_upstream::drain::Lease>,
) {
    let _session = st.upstream.drain.enter();
    drop(handoff);
    let (tx, rx) = down.split();
    let max_switches = st.accounts.len().max(1);
    Session {
        st,
        ctx,
        route,
        initial_account,
        up: UpLink::new(up, handshake, account, gen),
        down: Down {
            tx,
            rx,
            queued: None,
        },
        state: Conn::Idle,
        max_switches,
        idle,
        sleep: Box::pin(tokio::time::sleep(idle)),
    }
    .run()
    .await;
}

impl Session {
    async fn run(mut self) {
        let mut egress = self.st.upstream.egress_watch();
        let mut drain = self.st.upstream.drain.watch();
        drain.mark_changed();
        let reason = loop {
            if self.up.queue.torn && self.up.queue.items.is_empty() {
                // A write was abandoned mid-message and the upstream's answer is handled:
                // the link may hold a partial frame, so it is never written to again.
                self.fail(
                    ErrorCode::UpstreamWsSendError.as_str(),
                    crate::errors::SRC_UPSTREAM,
                    "upstream answered before the client message was fully written; connection not reused",
                );
                break Close::Replay;
            }
            // Upstream frames read during a write go first: they arrived before any client
            // message still waiting behind that write.
            let client_turn = self.state.cut_until().is_none() && self.up.queue.items.is_empty();
            let flow = tokio::select! {
                m = next_downstream(&mut self.down.rx, &mut self.down.queued), if client_turn => self.on_client(m).await,
                m = next_live_upstream(self.up.io.as_mut(), &mut self.up.queue, self.state.cut_until()), if self.up.io.is_some() => self.on_upstream(m).await,
                _ = egress.changed() => self.on_egress(*egress.borrow_and_update()),
                _ = drain.changed(), if self.state.cut_until().is_none() => self.on_drain(*drain.borrow_and_update()),
                _ = &mut self.sleep, if self.state.turn().is_some() => self.on_idle(),
            };
            if let Flow::Close(reason) = flow {
                break reason;
            }
        };
        self.finish_turn(End::ClientGone);
        close(
            reason,
            self.down.tx,
            self.down.rx,
            self.up,
            timing::scale(&self.st, Duration::from_secs(2)),
        )
        .await;
    }

    fn tracker(&self) -> Option<&Tracker> {
        self.state.turn().and_then(|t| t.tracker.as_ref())
    }
    fn tracker_mut(&mut self) -> Option<&mut Tracker> {
        self.state.turn_mut().and_then(|t| t.tracker.as_mut())
    }

    fn finish_turn(&mut self, end: End) {
        if let Some(mut turn) = self.state.take_turn() {
            if let Some(tracker) = turn.tracker.take() {
                tracker.finish(end);
            }
        }
    }

    fn fail(
        &mut self,
        code: impl Into<std::borrow::Cow<'static, str>>,
        source: &'static str,
        message: impl Into<String>,
    ) {
        self.finish_turn(End::Failed {
            code: code.into(),
            source,
            message: Some(message.into()),
        });
    }

    fn reset_idle(&mut self) {
        self.sleep
            .as_mut()
            .reset(tokio::time::Instant::now() + self.idle);
    }

    /// Upstream frames read during a write count as activity from when they arrived; the
    /// relay loop accounts each one (`activity()`, tracker) when it handles them.
    fn renew_idle_after_write(&mut self) {
        if let Some(seen) = self.up.queue.seen.take() {
            let at = (seen + self.idle).max(self.sleep.deadline());
            self.sleep.as_mut().reset(at);
        }
    }

    fn warn(&self, class: &'static str, close_code: Option<u16>) {
        if let Some(turn) = self.state.turn() {
            turn.progress.warn(
                Some(WsEnd {
                    connected_at: self.up.connected_at,
                    close_code,
                    turn_phase: match turn.phase {
                        TurnPhase::Prelude { .. } => "prelude",
                        TurnPhase::Committed => "committed",
                    },
                    output_seen: turn.output_seen,
                }),
                class,
                &self.up.account,
                self.up.request_id.as_deref(),
                turn.tracker.as_ref(),
            );
        }
    }

    async fn send(&mut self, message: Message) -> Flow {
        let tracker = self.state.turn_mut().and_then(|t| t.tracker.as_mut());
        match send_down(&mut self.down.tx, message, tracker).await {
            Ok(()) => Flow::Continue,
            Err(_) => Flow::Close(Close::ClientGone),
        }
    }

    async fn flush_held(&mut self, commit: bool) -> Flow {
        let frames = self
            .state
            .turn_mut()
            .map(|t| if commit { t.commit() } else { t.held() })
            .unwrap_or_default();
        for frame in frames {
            if let Flow::Close(reason) = self.send(frame).await {
                return Flow::Close(reason);
            }
        }
        Flow::Continue
    }

    async fn redial(&mut self, why: Redial<'_>) -> Result<(), RedialFailed> {
        let turn = self.state.turn_mut().expect("redial needs a running turn");
        let mut model_route;
        let route = if matches!(why, Redial::ModelCooldown) {
            model_route = self.route.clone();
            if crate::attempt::others_usable(
                &self.st,
                &self.st.accounts.accounts(),
                &model_route,
                &self.up.account,
            ) {
                model_route.exclude.push(self.up.account.clone());
            }
            &mut model_route
        } else {
            &mut self.route
        };
        let (hold, wait) = match why {
            Redial::AccountUnavailable | Redial::QuotaFull | Redial::KeyShare => {
                (crate::attempt::WS_HOLD_MAX, None)
            }
            Redial::Overload { wait, .. } => (Duration::MAX, wait),
            Redial::ModelCooldown | Redial::ModelUnsupported { .. } | Redial::Quota { .. } => {
                (Duration::MAX, None)
            }
        };
        let (ws, headers, account, gen) = turn
            .budget
            .run(async {
                if let Some(wait) = wait {
                    Tracker::wait(turn.tracker.as_mut(), wait).await;
                }
                connect(
                    &self.st,
                    &self.ctx.path,
                    &self.ctx.headers,
                    self.initial_account
                        .as_ref()
                        .map_or(TurnStateOrigin::Switched, TurnStateOrigin::Pinned),
                    route,
                    hold,
                    &mut turn.held,
                    turn.tracker.as_mut(),
                )
                .await
            })
            .await
            .map_err(|_| RedialFailed::Budget)?
            .map_err(RedialFailed::Refused)?;
        let replacement = UpLink::new(ws, headers, account, gen);
        turn.created = None;
        if self.initial_account.as_ref() != Some(&replacement.account) {
            self.initial_account = None;
        }
        let code = match why {
            Redial::AccountUnavailable if !self.route.allows(&self.up.account) => {
                ErrorCode::KeySubscriptionsUnavailable.as_str()
            }
            Redial::AccountUnavailable => ErrorCode::NoUsableAccount.as_str(),
            Redial::ModelCooldown => ErrorCode::ModelCooldown.as_str(),
            Redial::QuotaFull => ErrorCode::QuotaFull.as_str(),
            Redial::KeyShare => ErrorCode::KeyAccountCap.as_str(),
            Redial::Overload { code, .. } => code,
            Redial::ModelUnsupported { code } => code,
            Redial::Quota { code } => code,
        };
        tracing::info!(from = %self.up.account, to = %replacement.account, code, "ws redialed before output");
        if let Some(tracker) = turn.tracker.as_mut() {
            if !matches!(why, Redial::ModelCooldown) || replacement.account != self.up.account {
                tracker.replay(&self.up.account, &replacement.account, code);
            }
            tracker.obs_upstream_request_id(replacement.request_id.as_deref());
        }
        let old = std::mem::replace(&mut self.up, replacement);
        if let Some(io) = old.io.filter(|_| !old.queue.torn) {
            tokio::spawn(drain_close(
                io.tx,
                io.rx,
                timing::scale(&self.st, Duration::from_secs(2)),
            ));
        }
        Ok(())
    }

    async fn replay(
        &mut self,
        mut request: tungstenite::Utf8Bytes,
        why: Redial<'_>,
    ) -> Result<(), RedialFailed> {
        // Redial replaces both the account and the attempt metadata.
        self.state
            .turn_mut()
            .expect("replay needs a running turn")
            .attempt = None;
        self.redial(why).await?;
        Head::parse(&request)
            .ok_or(RedialFailed::WriteFailed)?
            .scope_turn_state(
                &mut request,
                &self.up.account,
                self.initial_account.is_none(),
            )
            .map_err(|_| RedialFailed::WriteFailed)?;
        self.st.router.note_attempt(&self.up.account);
        let turn = self.state.turn_mut().expect("replay needs a running turn");
        turn.overload_reported = false;
        turn.held();
        turn.start(&self.st, &self.up.account, &mut self.route);
        let up = &mut self.up;
        let io = up.io.as_mut().expect("a redialed link is live");
        let result = write_replay(
            send_message(&mut io.tx, WsMessage::Text(request)),
            &mut self.down.rx,
            &mut self.down.queued,
            &mut io.rx,
            &mut up.queue,
            &self.st.upstream.drain,
            &mut turn.progress,
            up.connected_at,
            &up.account,
            up.request_id.as_deref(),
            turn.tracker.as_mut(),
        )
        .await;
        self.renew_idle_after_write();
        match result {
            // The relay loop handles the upstream's answer (it may redial again or close).
            WriteResult::Sent(Ok(())) | WriteResult::UpstreamEnded => {
                self.reset_idle();
                Ok(())
            }
            WriteResult::Close(reason) => Err(RedialFailed::Close(reason)),
            WriteResult::Sent(Err(_)) => {
                if self.st.upstream.drain.phase() == Phase::Force {
                    self.finish_turn(End::Forced);
                }
                Err(RedialFailed::WriteFailed)
            }
        }
    }

    fn replay_failed(&mut self, failure: RedialFailed, code: &str, message: &str) -> Flow {
        match failure {
            RedialFailed::Close(reason) => Flow::Close(reason),
            RedialFailed::Budget => {
                self.fail(
                    ErrorCode::PreparationTimeout.as_str(),
                    crate::errors::SRC_LOCAL,
                    "websocket preparation budget exhausted across retries/account switches",
                );
                Flow::Close(Close::Replay)
            }
            RedialFailed::Refused(_) | RedialFailed::WriteFailed => {
                self.fail(code.to_owned(), crate::errors::SRC_STREAM, message);
                Flow::Close(Close::Replay)
            }
        }
    }

    // Incremental input cannot move to another account: close for a full replay, or refuse the
    // turn. A used-up account stays unusable for hours, so any other account that may serve the
    // model now or within the hold is worth the replay, and a refusal speaks for the pool. After
    // a short per-model cooldown only a known supporter that can take it now is.
    fn incremental_cooling(&self, accounts: &[Account]) -> Option<axum::response::Response> {
        let router = &self.st.router;
        if router.cooling_reason(&self.up.account) == Some(CooldownReason::UsageLimit.as_str()) {
            let mut route = self.route.clone();
            route.exclude.clear();
            match router.pool_recovery(&route, accounts) {
                Some(PoolRecovery::Usable) => return None,
                Some(PoolRecovery::Cooling { retry_after, .. })
                    if retry_after <= crate::pool::hold_budget(&self.st) =>
                {
                    return None;
                }
                Some(PoolRecovery::Cooling {
                    retry_after,
                    quota,
                    reason,
                }) => {
                    return Some(crate::pool::refusal(&self.st, retry_after, quota, reason));
                }
                None => {}
            }
        }
        if router.has_usable_supporter(&self.route, &self.up.account, accounts) {
            return None;
        }
        let mut route = self.route.clone();
        route.exclude.extend(
            accounts
                .iter()
                .filter(|a| {
                    a.id != self.up.account && !router.is_known_supporter(&a.id, &self.route.model)
                })
                .map(|a| a.id.clone()),
        );
        let Err(RouteError::AllCoolingDown {
            retry_after,
            quota,
            reason,
        }) = router.select(&route, accounts)
        else {
            return None;
        };
        Some(crate::pool::refusal(&self.st, retry_after, quota, reason))
    }

    async fn admit_turn(&mut self, known_turn: bool) -> Result<(), Flow> {
        let replayable = self.state.turn().and_then(Turn::request).is_some();
        let accounts = self.st.accounts.accounts();
        let router = &self.st.router;
        let id = &self.up.account;
        let disallowed = !self.route.allows(id);
        let (why, code, reason) = if disallowed {
            (
                Redial::AccountUnavailable,
                ErrorCode::KeySubscriptionsUnavailable.as_str(),
                "account removed from key allowlist",
            )
        } else if self.up.io.is_none() || !accounts.iter().any(|a| a.id == *id && !a.disabled) {
            (
                Redial::AccountUnavailable,
                ErrorCode::NoUsableAccount.as_str(),
                if self.up.io.is_none() {
                    "upstream connection closed after a refused turn"
                } else {
                    "account disabled or removed"
                },
            )
        } else if router.key_share_exhausted(&self.route, id) {
            let held = self.state.turn().map_or(Duration::ZERO, |t| t.held);
            if !replayable && !crate::pool::another_in_time(&self.st, &self.route, id, held) {
                return Err(self.refuse_turn(crate::errors::key_account_cap()).await);
            }
            (
                Redial::KeyShare,
                ErrorCode::KeyAccountCap.as_str(),
                "key quota share reached",
            )
        } else if known_turn
            && !self.route.model.is_empty()
            && router.model_cooling_until(id, &self.route.model).is_some()
        {
            if !replayable {
                if let Some(response) = self.incremental_cooling(&accounts) {
                    return Err(self.refuse_turn(response).await);
                }
            }
            (
                Redial::ModelCooldown,
                ErrorCode::ModelCooldown.as_str(),
                "account cooling down for this model",
            )
        } else if known_turn && router.prefer_other(&self.route, id, &accounts) {
            (
                Redial::QuotaFull,
                ErrorCode::QuotaFull.as_str(),
                "account window full (purchased credits)",
            )
        } else {
            return Ok(());
        };
        if !replayable {
            self.fail(
                code,
                crate::errors::SRC_LOCAL,
                format!("{reason}; closed for client replay"),
            );
            return Err(Flow::Close(Close::Replay));
        }
        // A failed redial leaves the old upstream connection intact for the next turn, except
        // one pinned to an account the key may no longer use: that idle socket is closed.
        match self.redial(why).await {
            Ok(()) => Ok(()),
            Err(RedialFailed::Refused(response)) => {
                if disallowed {
                    self.retire_up();
                }
                Err(self.refuse_turn(response).await)
            }
            Err(failure) => Err(self.replay_failed(failure, code, reason)),
        }
    }

    async fn refuse_model(
        &mut self,
        code: &str,
        message: &Message,
        response: axum::response::Response,
    ) -> Flow {
        if let Some(tracker) = self.state.turn_mut().and_then(|t| t.tracker.as_mut()) {
            tracker.stream_refusal(
                &self.up.account,
                code,
                message.to_text().unwrap_or_default().as_bytes(),
            );
        }
        self.refuse_turn(response).await
    }

    /// Hands the idle upstream socket to a bounded background close (a stalled peer cannot
    /// hold it open); the next turn must redial before it sends anything.
    fn retire_up(&mut self) {
        if let Some(io) = self.up.io.take() {
            if !self.up.queue.torn {
                tokio::spawn(drain_close(
                    io.tx,
                    io.rx,
                    timing::scale(&self.st, Duration::from_secs(2)),
                ));
            }
        }
    }

    async fn refuse_turn(&mut self, response: axum::response::Response) -> Flow {
        let tracker = self
            .state
            .take_turn()
            .and_then(|mut turn| turn.tracker.take());
        // The HTTP layer bounds this advice for responses; frames copy it from the headers.
        let max = self
            .st
            .config
            .load()
            .upstream_opts
            .overload_cooldown_max_secs;
        let response = crate::errors::clamp_retry_after(response, max);
        self.send(error_event(response, tracker).await).await
    }

    async fn on_client(&mut self, item: Option<Result<Message, tungstenite::Error>>) -> Flow {
        let mut message = match item {
            Some(Ok(message)) => message,
            Some(Err(error)) => return Flow::Close(client_read_error(error)),
            None => return Flow::Close(Close::Interrupted),
        };
        if matches!(message, Message::Close(_)) {
            return Flow::Close(Close::ClientGone);
        }
        let size = match &message {
            Message::Text(t) => Some(t.len()),
            Message::Binary(b) => Some(b.len()),
            _ => None,
        };
        if size.is_some() {
            if let Some(model) = self
                .state
                .turn_mut()
                .and_then(|t| t.provisional_previous_model.take())
            {
                if let Flow::Close(reason) = self.flush_held(false).await {
                    return Flow::Close(reason);
                }
                self.route.model = model;
                self.state = Conn::Idle;
            }
        }
        let started = if size.is_some() && self.state.turn().is_none() {
            crate::usage::Started::capture(&self.st)
        } else {
            None
        };
        let head = match &message {
            Message::Text(text) if self.state.turn().is_none() => Head::parse(text.as_str()),
            _ => None,
        };
        let mut permit;
        if let Some(size) = size {
            if let Some(turn) = self.state.turn_mut() {
                turn.discard_request();
            }
            permit = crate::reqbody::reserve_message(&self.st, size).await;
            if permit.is_none() {
                return match self.down.tx.send(busy_frame()).await {
                    Ok(()) => Flow::Continue,
                    Err(_) => Flow::Close(Close::ClientGone),
                };
            }
            if self.state.turn().is_none() {
                let limit = self.st.config.load().max_inflight_requests;
                let slot = match self.st.upstream.drain.admit(limit) {
                    Ok(slot) => slot,
                    Err(ciallopa_upstream::drain::Refused::Busy) => {
                        return match self.down.tx.send(busy_frame()).await {
                            Ok(()) => Flow::Continue,
                            Err(_) => Flow::Close(Close::ClientGone),
                        };
                    }
                    Err(ciallopa_upstream::drain::Refused::Draining) => {
                        return Flow::Close(Close::Shutdown(ShutdownClose::Refused))
                    }
                };
                let request = match &message {
                    Message::Text(text) if head.as_ref().is_some_and(Head::replayable) => {
                        Some(Replayable {
                            text: text.clone(),
                            _permit: permit.take().expect("reserved message"),
                        })
                    }
                    _ => None,
                };
                let known_turn = head.as_ref().is_some_and(Head::starts_turn);
                let provisional_previous_model = (!known_turn).then(|| self.route.model.clone());
                let is_prewarm = head.as_ref().is_some_and(Head::is_prewarm);
                if let Some(model) = head
                    .as_ref()
                    .and_then(Head::model)
                    .filter(|m| !m.is_empty())
                {
                    self.route.model = model.to_owned();
                }
                let tracker = endpoint_of(&self.ctx.path)
                    .and_then(|ep| {
                        Tracker::start_at(
                            &self.st,
                            Transport::Ws,
                            ep,
                            self.ctx.key.as_deref(),
                            started?,
                        )
                    })
                    .map(|mut tr| {
                        tr.headers(&self.ctx.headers);
                        if let Some(head) = &head {
                            head.record(&mut tr);
                        }
                        if !known_turn {
                            tr.require_terminal();
                        }
                        // Incremental turns may inherit the model used for live pricing.
                        if tr.rec.model.as_deref().is_none_or(str::is_empty)
                            && !self.route.model.is_empty()
                        {
                            tr.rec.model = Some(self.route.model.clone());
                        }
                        if is_prewarm {
                            tr.rec.endpoint = ciallopa_usage::PREWARM_ENDPOINT;
                        }
                        tr.accounts(&[], Some(&self.up.account));
                        tr.rec.status = 200;
                        tr.obs_upstream_request_id(self.up.request_id.as_deref());
                        tr
                    });
                // A new turn may use every account again (turn state scoping keeps its own
                // history in `initial_account`).
                self.route.exclude.clear();
                self.state = Conn::Turn(Turn {
                    provisional_previous_model,
                    is_prewarm,
                    created: None,
                    tier: ciallopa_usage::Tier::from_service_tier(
                        head.as_ref().and_then(Head::tier),
                    ),
                    attempt: None,
                    _slot: slot,
                    tracker,
                    budget: PreparationBudget::new(self.ctx.preparation_limit),
                    held: Duration::ZERO,
                    switches: 0,
                    model_unsupported_switches: 0,
                    deferred_model_unsupported: Vec::new(),
                    overload_waited: false,
                    overload_reported: false,
                    progress: StreamObservation::new(),
                    output_seen: false,
                    phase: TurnPhase::Prelude {
                        request,
                        held: Held::default(),
                    },
                });
                self.reset_idle();
                if !crate::refresh_live_key(&self.st.config, &mut self.route) {
                    return self.refuse_turn(crate::errors::invalid_api_key()).await;
                }
                if let Err(flow) = self.admit_turn(known_turn).await {
                    return flow;
                }
                if let (Some(head), Message::Text(text)) = (&head, &mut message) {
                    if head
                        .scope_turn_state(text, &self.up.account, self.initial_account.is_none())
                        .is_err()
                    {
                        return Flow::Close(Close::Replay);
                    }
                }
                if known_turn {
                    self.st.router.note_attempt(&self.up.account);
                }
                // A handshake can predate a reset by many turns. From here onward
                // all reports and token attribution belong to this send.
                self.state.turn_mut().expect("admitted turn").start(
                    &self.st,
                    &self.up.account,
                    &mut self.route,
                );
            }
        }
        if let Some(message) = to_up(message) {
            // Only control frames (Ping/Pong) reach here without a turn; a retired upstream
            // has no socket to carry them, and the downstream connection stays open.
            if self.up.io.is_none() {
                return Flow::Continue;
            }
            if started.is_some() {
                if let Some(tracker) = self.tracker_mut() {
                    tracker.prep(std::time::Instant::now());
                }
            }
            let io = self.up.io.as_mut().expect("checked live above");
            let result = write_watched(
                send_message(&mut io.tx, message),
                &mut self.down.rx,
                &mut self.down.queued,
                &mut io.rx,
                &mut self.up.queue,
            )
            .await;
            self.renew_idle_after_write();
            match result {
                // Torn link: the relay loop handles the queued answer, then closes or redials.
                WriteResult::Sent(Ok(())) | WriteResult::UpstreamEnded => {}
                WriteResult::Close(reason) => return Flow::Close(reason),
                WriteResult::Sent(Err(error)) => {
                    let forced = self.st.upstream.drain.phase() == Phase::Force;
                    let io = self.up.io.as_mut().expect("written link is live");
                    if !forced
                        && upstream_close_code(&mut io.rx, &mut self.up.queue, TOO_BIG_PEEK).await
                            == Some(CLOSE_TOO_BIG)
                    {
                        // The upstream refused the message as too big: a property of the
                        // request, not of this account. No cooldown, no switch; 1009 lets
                        // Codex 0.170+ send the turn over HTTP at once.
                        tracing::warn!(account = %ciallopa_core::a(&self.up.account), %error, "upstream closed 1009 (message too big) after a failed send; closing 1009");
                        self.fail(
                            ErrorCode::UpstreamWsTooBig.as_str(),
                            crate::errors::SRC_UPSTREAM,
                            format!("upstream closed with 1009 (message too big) after a failed send (transport error: {error})"),
                        );
                        return Flow::Close(Close::Upstream(Some(UpCloseFrame {
                            code: CloseCode::from(CLOSE_TOO_BIG),
                            reason: "message too big".into(),
                        })));
                    }
                    if !forced {
                        self.warn("write_error", None);
                        self.fail(
                            ErrorCode::UpstreamWsSendError.as_str(),
                            crate::errors::SRC_NETWORK,
                            format!("upstream websocket send failed (transport error: {error})"),
                        );
                    }
                    return Flow::Close(Close::Internal("upstream gone"));
                }
            }
        }
        Flow::Continue
    }

    async fn on_upstream(&mut self, item: Upstream<Result<Message, tungstenite::Error>>) -> Flow {
        let item = match item {
            Upstream::Next(item) => item,
            Upstream::CutDone => {
                let _ = self.flush_held(false).await;
                self.fail(
                    ErrorCode::Shutdown.as_str(),
                    crate::errors::SRC_LOCAL,
                    "closed by server shutdown before the turn finished",
                );
                return Flow::Close(Close::Shutdown(ShutdownClose::Cut));
            }
        };
        self.reset_idle();
        let message = match item {
            Some(Ok(Message::Close(frame))) => {
                let code = frame.as_ref().map(|f| u16::from(f.code));
                self.warn("close_frame", code);
                // 1009 is about the message, not the account (forwarded as is).
                if code.is_some_and(|c| c != 1000 && c != CLOSE_TOO_BIG) {
                    self.st
                        .router
                        .report(&self.route, &self.up.account, &Outcome::Transport);
                }
                let _ = self.flush_held(false).await;
                let reason = frame.as_ref().map(|f| f.reason.as_str()).unwrap_or("");
                if code == Some(CLOSE_TOO_BIG) {
                    self.fail(
                        ErrorCode::UpstreamWsTooBig.as_str(),
                        crate::errors::SRC_UPSTREAM,
                        format!("upstream closed with 1009 (message too big) {reason}").trim_end(),
                    );
                } else {
                    let message = match code {
                        Some(code) => {
                            format!("upstream websocket closed mid-turn (code {code}) {reason}")
                        }
                        None => {
                            "upstream websocket closed mid-turn without a status code".to_owned()
                        }
                    };
                    self.fail(
                        ErrorCode::UpstreamWsClose.as_str(),
                        crate::errors::SRC_STREAM,
                        message.trim_end(),
                    );
                }
                return Flow::Close(Close::Upstream(frame));
            }
            Some(Ok(message)) => message,
            other => {
                let (class, code, message) = upstream_end(&other);
                self.warn(class, None);
                self.fail(code, crate::errors::SRC_NETWORK, message);
                self.st
                    .router
                    .report(&self.route, &self.up.account, &Outcome::Transport);
                return Flow::Close(Close::Internal("upstream disconnected"));
            }
        };
        if let Some(turn) = self.state.turn_mut() {
            turn.progress.activity();
            if let Some(tracker) = turn.tracker.as_mut() {
                tracker.upstream_activity();
            }
        }
        let classified = match &message {
            Message::Text(text) => {
                let event = classify(None, text.as_str()).ws_view(text.as_str());
                if event.ty.as_deref() == Some("response.metadata") {
                    if let Some(value) = event.value() {
                        crate::turn_state::learn_metadata(value, &self.up.account);
                    }
                }
                Some(event)
            }
            _ => None,
        };
        let class = classified
            .as_ref()
            .map(|c| &c.class)
            .unwrap_or(&Class::Preamble);
        let done = classified.as_ref().is_some_and(|c| c.ends_ws_turn());
        if let Some(turn) = self.state.turn_mut() {
            turn.output_seen |= matches!(class, Class::Output);
            if let Some(ty) = classified.as_ref().and_then(|c| c.ty.as_deref()) {
                turn.progress.observe_event(ty, done);
                if let Some(tracker) = turn.tracker.as_mut() {
                    tracker.obs_event(ty);
                }
            }
        }
        if (done || matches!(class, Class::Created | Class::Output))
            && self
                .state
                .turn_mut()
                .and_then(|t| t.provisional_previous_model.take())
                .is_some()
        {
            self.st.router.note_attempt(&self.up.account);
        }
        if let Class::RateLimits(Some((quota, headers))) = class {
            if let Some(at) = self.route.attempt_at {
                self.st.router.observe_quota_for_attempt(
                    &self.up.account,
                    quota,
                    at,
                    self.state.turn().and(self.route.usage_request_id),
                );
            }
            if let Some(tracker) = self.tracker_mut() {
                tracker.quota(headers);
            }
        }
        if matches!(
            class,
            Class::SoftError | Class::Terminal(Terminal::Quota(..))
        ) {
            if let (Some(tracker), Message::Text(text)) = (self.tracker_mut(), &message) {
                tracker.error_text(text.as_bytes());
            }
        }
        if matches!(class, Class::SoftError) {
            tracing::warn!(account = %ciallopa_core::a(&self.up.account), record_id = self.tracker().map(Tracker::record_id), "upstream websocket error frame without status; forwarded, turn continues");
        }
        if let (Class::Terminal(Terminal::Overloaded(code)), Some(turn)) = (
            class,
            self.state.turn_mut().filter(|t| !t.overload_reported),
        ) {
            turn.overload_reported = true;
            let accounts = self.st.accounts.accounts();
            let others =
                crate::attempt::others_usable(&self.st, &accounts, &self.route, &self.up.account);
            // The frame's own retry advice: a WS turn has no response headers.
            let advice = classified
                .as_ref()
                .map(|c| c.frame_headers())
                .unwrap_or_default();
            self.st.router.report(
                &self.route,
                &self.up.account,
                &crate::attempt::overload_outcome(
                    &self.st,
                    &self.route,
                    &self.up.account,
                    others,
                    ciallopa_upstream::retry::retry_after(&advice),
                ),
            );
            if let Some(request) = self.state.turn().and_then(Turn::request) {
                let turn = self.state.turn_mut().expect("replayable turn");
                let plan = Policy::ws_redial().overload_plan(
                    others,
                    turn.overload_waited,
                    &advice,
                    self.st.config.load().upstream_opts.overload_retry_wait_secs,
                    turn.switches,
                    self.max_switches,
                );
                let wait = match plan {
                    OverloadPlan::WaitRetry(wait) => Some(timing::scale(&self.st, wait)),
                    _ => None,
                };
                if plan != OverloadPlan::PassThrough {
                    if wait.is_some() {
                        turn.overload_waited = true;
                    } else {
                        turn.switches += 1;
                        self.route.exclude.push(self.up.account.clone());
                    }
                    return match self.replay(request, Redial::Overload { code, wait }).await {
                        Ok(()) => Flow::Continue,
                        Err(failure) => self.replay_failed(
                            failure,
                            code,
                            "upstream overloaded; redial failed, closed for client replay",
                        ),
                    };
                }
            }
            if let Some(tracker) = self.tracker_mut() {
                if let Message::Text(text) = &message {
                    tracker.error_text(text.as_bytes());
                }
                tracker.fail_msg(code, "upstream overloaded");
                tracker.source(crate::errors::SRC_STREAM);
            }
        }
        if let Class::Terminal(Terminal::Quota(outcome, code)) = class {
            self.st
                .router
                .report(&self.route, &self.up.account, outcome);
            let code = *code;
            let message = match code {
                "usage_limit" => "usage limit reached mid-turn; closed for client replay",
                "turn_rate_limit_exceeded" => {
                    "upstream at capacity (turn rate limit); closed for client replay"
                }
                _ => "upstream rate limited; closed for client replay",
            };
            if let Some(turn) = self.state.turn_mut() {
                if quota_plan(&mut turn.switches, self.max_switches) == Next::Switch {
                    if let Some(request) = turn.request() {
                        self.route.exclude.push(self.up.account.clone());
                        return match self.replay(request, Redial::Quota { code }).await {
                            Ok(()) => Flow::Continue,
                            Err(failure) => self.replay_failed(failure, code, message),
                        };
                    }
                }
            }
            self.fail(code, crate::errors::SRC_STREAM, message);
            return Flow::Close(Close::Replay);
        }
        if let Class::Terminal(Terminal::ModelUnsupported(code)) = class {
            let accounts = self.st.accounts.accounts();
            let others =
                crate::attempt::others_usable(&self.st, &accounts, &self.route, &self.up.account);
            let in_prelude = matches!(
                self.state.turn().map(|t| &t.phase),
                Some(TurnPhase::Prelude { .. })
            );
            let confirmed = in_prelude
                && self
                    .st
                    .router
                    .has_eligible_supporter(&self.route, &self.up.account, &accounts);
            if in_prelude && (confirmed || others) {
                let advice = classified
                    .as_ref()
                    .map(|c| c.frame_headers())
                    .unwrap_or_default();
                let retry_after = ciallopa_routing::quota::header_retry_after(
                    &advice,
                    std::time::SystemTime::now(),
                );
                if confirmed {
                    self.st.router.report(
                        &self.route,
                        &self.up.account,
                        &Outcome::ModelUnsupported { retry_after },
                    );
                }
                let replay_req = self.state.turn_mut().and_then(|turn| {
                    let req = turn.request()?;
                    if !confirmed {
                        if turn.model_unsupported_switches >= MAX_MODEL_UNSUPPORTED_SWITCHES {
                            return None;
                        }
                        turn.model_unsupported_switches += 1;
                        turn.deferred_model_unsupported
                            .push((self.up.account.clone(), retry_after));
                    }
                    Some(req)
                });
                if let Some(request) = replay_req {
                    self.route.exclude.push(self.up.account.clone());
                    return match self
                        .replay(request, Redial::ModelUnsupported { code })
                        .await
                    {
                        Ok(()) => Flow::Continue,
                        Err(RedialFailed::Refused(response)) if confirmed => {
                            self.refuse_model(code, &message, response).await
                        }
                        Err(failure) => self.replay_failed(
                            failure,
                            code,
                            "model unavailable on this account; redial failed, closed for client replay",
                        ),
                    };
                }
                if self.state.turn().and_then(Turn::request).is_none() {
                    if confirmed {
                        if let Some(response) = self.incremental_cooling(&accounts) {
                            return self.refuse_model(code, &message, response).await;
                        }
                    }
                    self.fail(
                        code.clone(),
                        crate::errors::SRC_STREAM,
                        "model unavailable on this account; closed for client replay on another account",
                    );
                    return Flow::Close(Close::Replay);
                }
            }
        }
        if matches!(
            class,
            Class::Output | Class::Terminal(Terminal::Completed | Terminal::Incomplete)
        ) && matches!(
            self.state.turn().map(|t| &t.phase),
            Some(TurnPhase::Prelude { .. })
        ) {
            self.st
                .router
                .content_ok(&self.up.account, &self.route.model);
            let deferred = self
                .state
                .turn_mut()
                .map(|t| std::mem::take(&mut t.deferred_model_unsupported))
                .unwrap_or_default();
            for (failed_id, retry_after) in deferred {
                self.st.router.report(
                    &self.route,
                    &failed_id,
                    &Outcome::ModelUnsupported { retry_after },
                );
            }
        }
        let preamble = matches!(
            class,
            Class::Preamble | Class::Created | Class::RateLimits(_) | Class::SoftError
        ) && !done;
        let encrypted = matches!(class, Class::Terminal(Terminal::Encrypted(_)));
        if let (Some(turn), Some(event)) = (self.state.turn_mut(), classified.as_ref()) {
            if event.class == Class::Created {
                event.observe(&mut turn.created, turn.tracker.as_mut(), None);
            }
        }
        let value = classified.as_ref().and_then(|c| c.value());
        let rewritten = if encrypted {
            value.map(crate::encrypted::ws_frame)
        } else if matches!(class, Class::RateLimits(_)) {
            value
                .and_then(|v| crate::pool::event(&self.st, &self.route, &self.up.account, v))
                .map(|v| v.to_string())
        } else {
            None
        };
        if preamble {
            if let Some(Turn {
                phase: TurnPhase::Prelude { held, .. },
                ..
            }) = self.state.turn_mut()
            {
                if let Some(frame) = to_up(rewritten.map(Message::text).unwrap_or(message)) {
                    held.push(frame);
                }
                if held.bytes > crate::sse::BOOTSTRAP_MAX {
                    return self.flush_held(true).await;
                }
                return Flow::Continue;
            }
        }
        if let Flow::Close(reason) = self.flush_held(true).await {
            return Flow::Close(reason);
        }
        if done {
            if let (Some(turn), Some(event)) = (self.state.turn_mut(), classified.as_ref()) {
                let attribution = crate::usage::Attribution {
                    router: self.st.router.as_ref(),
                    account: &self.up.account,
                    route: &self.route,
                    tier: turn.tier,
                };
                event.observe(
                    &mut turn.created,
                    turn.tracker.as_mut(),
                    (!turn.is_prewarm).then_some(&attribution),
                );
            }
        }
        let mut finished = if done {
            self.state.take_turn().and_then(|mut t| t.tracker.take())
        } else {
            None
        };
        if let Some(tracker) = finished.as_mut() {
            tracker.freeze_duration();
        }
        let error_frame = classified
            .as_ref()
            .is_some_and(|c| c.ty.as_deref() == Some("error"));
        let mut message = rewritten.map(Message::text).unwrap_or(message);
        if error_frame {
            let id = finished
                .as_ref()
                .or_else(|| self.tracker())
                .map(Tracker::record_id);
            if let (Some(id), Message::Text(text)) = (id, &message) {
                if let Some(stamped) = stamp_error_frame(text.as_str(), &id) {
                    message = Message::text(stamped);
                }
            }
        }
        let sent = match to_up(message) {
            Some(message) => {
                let tracker = finished
                    .as_mut()
                    .or_else(|| self.state.turn_mut().and_then(|t| t.tracker.as_mut()));
                send_down(&mut self.down.tx, message, tracker).await.is_ok()
            }
            None => true,
        };
        if let Some(tracker) = finished {
            tracker.finish(if sent {
                End::Completed
            } else {
                End::ClientGone
            });
        }
        if !sent {
            return Flow::Close(Close::ClientGone);
        }
        if done {
            if self.st.upstream.egress_gen() != self.up.gen {
                return Flow::Close(Close::Egress);
            }
            if self.st.upstream.drain.phase() != Phase::Running {
                return Flow::Close(Close::Shutdown(ShutdownClose::BetweenTurns));
            }
        }
        Flow::Continue
    }

    fn on_egress(&self, generation: u64) -> Flow {
        if self.state.turn().is_none() && generation != self.up.gen {
            Flow::Close(Close::Egress)
        } else {
            Flow::Continue
        }
    }

    fn on_drain(&mut self, phase: Phase) -> Flow {
        match (phase, self.state.turn().is_some()) {
            (Phase::Force, true) => {
                self.state
                    .cut(tokio::time::Instant::now() + timing::scale(&self.st, CUT_FLUSH_MAX));
                Flow::Continue
            }
            (Phase::Force | Phase::Draining, false) => {
                Flow::Close(Close::Shutdown(ShutdownClose::BetweenTurns))
            }
            _ => Flow::Continue,
        }
    }

    fn on_idle(&mut self) -> Flow {
        self.warn("idle_timeout", None);
        self.fail(
            ErrorCode::IdleTimeout.as_str(),
            crate::errors::SRC_NETWORK,
            format!(
                "upstream websocket idle for {}s (timeout)",
                self.idle.as_secs()
            ),
        );
        self.st
            .router
            .report(&self.route, &self.up.account, &Outcome::Transport);
        Flow::Close(Close::Internal("stream idle timeout"))
    }
}

/// Downstream send of a turn's message, observed on its tracker (`sink.send` completion:
/// frame written and tungstenite's flush returned; not a client receive).
async fn send_down<S>(dtx: &mut S, m: Message, t: Option<&mut Tracker>) -> Result<(), S::Error>
where
    S: futures::Sink<Message> + Unpin,
{
    let data = matches!(m, Message::Text(_) | Message::Binary(_));
    let result = dtx.send(m).await;
    if let Some(t) = t.filter(|_| data) {
        t.obs_ws_sent(result.is_ok());
    }
    result
}

enum WriteResult<T> {
    Sent(T),
    Close(Close),
    /// The upstream closed, failed or sent a turn-ending error mid-write; the write was
    /// dropped (possibly mid-frame), the item is queued and the link is torn.
    UpstreamEnded,
}

type UpItem<E> = Option<Result<WsMessage, E>>;

/// Upstream items read while a write was pending, in arrival order.
struct UpQueue<E> {
    items: std::collections::VecDeque<UpItem<E>>,
    bytes: usize,
    /// When the last of them arrived (renews the idle timer).
    seen: Option<tokio::time::Instant>,
    /// A write was dropped part-way: the link must be dropped, never written to or closed
    /// with a frame (a partial frame or fragmented message may be pending on it).
    torn: bool,
}

impl<E> Default for UpQueue<E> {
    fn default() -> Self {
        Self {
            items: Default::default(),
            bytes: 0,
            seen: None,
            torn: false,
        }
    }
}

impl<E> UpQueue<E> {
    fn has_room(&self) -> bool {
        self.items.len() < UP_LOOKAHEAD_FRAMES && self.bytes < UP_LOOKAHEAD_BYTES
    }

    fn push(&mut self, item: UpItem<E>) {
        self.bytes += item
            .as_ref()
            .map_or(0, |r| r.as_ref().map_or(0, WsMessage::len));
        self.seen = Some(tokio::time::Instant::now());
        self.items.push_back(item);
    }

    fn pop(&mut self) -> Option<UpItem<E>> {
        let item = self.items.pop_front()?;
        self.bytes -= item
            .as_ref()
            .map_or(0, |r| r.as_ref().map_or(0, WsMessage::len));
        Some(item)
    }

    /// The code of a queued upstream close frame, if one was read.
    fn close_code(&self) -> Option<Option<u16>> {
        self.items.iter().find_map(|item| match item {
            Some(Ok(WsMessage::Close(f))) => Some(f.as_ref().map(|f| u16::from(f.code))),
            _ => None,
        })
    }
}

/// Upstream items that stop a pending write: the connection ended, or the upstream refused
/// the turn in a way the relay answers by redialing (overload, quota). Anything else
/// (ping/pong, rate limits, preamble) is only queued.
fn ends_write<E>(item: &UpItem<E>) -> bool {
    match item {
        None | Some(Err(_)) | Some(Ok(WsMessage::Close(_))) => true,
        Some(Ok(WsMessage::Text(text))) => matches!(
            classify(None, text.as_str()).ws_view(text.as_str()).class,
            Class::Terminal(
                Terminal::Overloaded(_) | Terminal::Quota(..) | Terminal::ModelUnsupported(_)
            )
        ),
        Some(Ok(_)) => false,
    }
}

/// A replay starts a new observed attempt even if its first write fails. Keep the
/// old terminal error from suppressing that failure, and preserve cancellation.
#[allow(clippy::too_many_arguments)]
async fn write_replay<F, R, U, UE, W>(
    write: F,
    rx: &mut R,
    queued: &mut Option<WsMessage>,
    up: &mut U,
    up_queue: &mut UpQueue<UE>,
    drain: &ciallopa_upstream::drain::Drain,
    progress: &mut StreamObservation,
    connected_at: Instant,
    account: &str,
    upstream_request_id: Option<&str>,
    tracker: Option<&mut Tracker>,
) -> WriteResult<Result<(), W>>
where
    F: std::future::Future<Output = Result<(), W>>,
    R: futures::Stream<Item = Result<WsMessage, tungstenite::Error>> + Unpin,
    U: futures::Stream<Item = Result<WsMessage, UE>> + Unpin,
{
    *progress = StreamObservation::new();
    let result = write_watched(write, rx, queued, up, up_queue).await;
    if matches!(&result, WriteResult::Sent(Err(_))) && drain.phase() != Phase::Force {
        progress.warn(
            Some(WsEnd {
                connected_at,
                close_code: None,
                turn_phase: "prelude",
                output_seen: false,
            }),
            "write_error",
            account,
            upstream_request_id,
            tracker.as_deref(),
        );
    }
    result
}

async fn next_downstream<R, E>(
    rx: &mut R,
    queued: &mut Option<WsMessage>,
) -> Option<Result<WsMessage, E>>
where
    R: futures::Stream<Item = Result<WsMessage, E>> + Unpin,
{
    match queued.take() {
        Some(message) => Some(Ok(message)),
        None => rx.next().await,
    }
}

/// Keep both peers visible while an upstream write is backpressured.
///
/// Client side: a Close/EOF ends the write; one following message may be retained in
/// order, then client reading pauses until the write finishes.
///
/// Upstream side: frames are queued in order (bounded by [`UP_LOOKAHEAD_FRAMES`] /
/// [`UP_LOOKAHEAD_BYTES`], then upstream reading pauses). Only an item for which
/// [`ends_write`] holds drops the write; it is queued last and the link marked torn.
///
/// Both are bounded lookahead, not a promise to find a Close behind arbitrarily many
/// frames. A write is never timed out, and a dropped one is never resumed or restarted.
async fn write_watched<F, R, U, UE>(
    write: F,
    rx: &mut R,
    queued: &mut Option<WsMessage>,
    up: &mut U,
    up_queue: &mut UpQueue<UE>,
) -> WriteResult<F::Output>
where
    F: std::future::Future,
    R: futures::Stream<Item = Result<WsMessage, tungstenite::Error>> + Unpin,
    U: futures::Stream<Item = Result<WsMessage, UE>> + Unpin,
{
    tokio::pin!(write);
    loop {
        tokio::select! {
            biased;
            result = &mut write => return WriteResult::Sent(result),
            message = rx.next(), if queued.is_none() => match message {
                Some(Err(error)) => return WriteResult::Close(client_read_error(error)),
                Some(Ok(WsMessage::Close(_))) | None => return WriteResult::Close(Close::Interrupted),
                Some(Ok(message)) => *queued = Some(message),
            },
            item = up.next(), if up_queue.has_room() => {
                let ends = ends_write(&item);
                up_queue.push(item);
                if ends {
                    up_queue.torn = true;
                    return WriteResult::UpstreamEnded;
                }
            }
        }
    }
}

enum Close {
    ClientGone,
    /// A cancelled upstream write may contain a partial frame and must never be flushed.
    Interrupted,
    Upstream(Option<UpCloseFrame>),
    Replay,
    Internal(&'static str),
    TooBig(tungstenite::error::CapacityError),
    Egress,
    Shutdown(ShutdownClose),
}

type DownTx = futures::stream::SplitSink<DownWs, Message>;
type DownRx = futures::stream::SplitStream<DownWs>;

fn client_read_error(error: tungstenite::Error) -> Close {
    match error {
        tungstenite::Error::Capacity(error) => Close::TooBig(error),
        _ => Close::Interrupted,
    }
}

fn downstream_close_frame(reason: &Close, account: &str) -> Message {
    match reason {
        Close::ClientGone | Close::Interrupted => Message::Close(None),
        Close::Upstream(frame) => Message::Close(frame.clone()),
        Close::Replay => close_frame(CLOSE_REPLAY, CLOSE_REPLAY_REASON),
        Close::Internal(reason) => close_frame(CLOSE_INTERNAL, reason),
        Close::TooBig(error) => {
            tracing::warn!(account = %ciallopa_core::a(account), %error, "websocket message over ws_max_message_mb; closing 1009");
            close_frame(CLOSE_TOO_BIG, "message too big")
        }
        Close::Egress => {
            tracing::info!(account = %ciallopa_core::a(account), "egress proxy changed; closing the idle websocket session");
            close_frame(1000, "")
        }
        Close::Shutdown(ShutdownClose::BetweenTurns) => close_frame(1000, ""),
        Close::Shutdown(ShutdownClose::Cut | ShutdownClose::Refused) => close_frame(1001, ""),
    }
}

async fn close(reason: Close, tx: DownTx, rx: DownRx, up: UpLink, grace: Duration) {
    let mut down = tx
        .reunite(rx)
        .expect("downstream halves belong to this session");
    let frame = downstream_close_frame(&reason, &up.account);
    let downstream = async {
        let _ = tokio::time::timeout(grace, async {
            if matches!(
                reason,
                Close::Shutdown(ShutdownClose::Cut | ShutdownClose::Refused)
            ) {
                let _ = down
                    .send(Message::text(
                        crate::http::pump::shutdown_failed_event().to_string(),
                    ))
                    .await;
            }
            close_downstream(&mut down, frame, matches!(reason, Close::TooBig(_))).await;
        })
        .await;
    };
    let upstream = async {
        match (&reason, up.io) {
            (_, None) | (Close::Interrupted | Close::TooBig(_), _) => {}
            _ if up.queue.torn => {}
            (_, Some(io)) => drain_close(io.tx, io.rx, grace).await,
        }
    };
    tokio::join!(downstream, upstream);
}

/// Flush our Close, then consume in-flight client data until the reply or EOF.
async fn close_downstream<S>(
    down: &mut tokio_tungstenite::WebSocketStream<S>,
    frame: Message,
    capacity_error: bool,
) where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    // A peer Close already queued its reply; send then reports SendAfterClosing.
    let _ = down.send(frame).await;
    if down.flush().await.is_err() {
        return;
    }
    while let Some(Ok(message)) = down.next().await {
        if matches!(message, Message::Close(_)) {
            return;
        }
    }
    // Stream ended normally (handshake done or EOF): the server closes TCP first, so do not
    // wait for the client's EOF. Only a Capacity error leaves unread client bytes behind.
    if !capacity_error {
        return;
    }
    // tokio-tungstenite fuses its Stream after Capacity (including oversized compressed
    // messages). Read the transport directly so unread TCP bytes cannot reset our Close.
    let mut discard = [0; 8192];
    loop {
        match tokio::io::AsyncReadExt::read(down.get_mut(), &mut discard).await {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
    }
}

/// How a session ends on server shutdown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ShutdownClose {
    /// No turn running (or it just finished): normal close 1000.
    BetweenTurns,
    /// The drain bound cut a running turn: retryable `response.failed`, then 1001.
    Cut,
    /// A new turn arrived while draining: retryable `response.failed`, then 1001.
    Refused,
}

/// Next upstream item for the relay loop, or the end of a shutdown cut.
enum Upstream<T> {
    Next(Option<T>),
    /// The flush window of a cut closed: finish the cut.
    CutDone,
}

/// Upstream frames for the relay loop, those queued during a write first. While a turn is
/// being cut (`cut` is its flush deadline), frames keep coming in order until the deadline,
/// then [`Upstream::CutDone`]. A torn link is not read past its queue.
async fn next_upstream<R, E>(
    rx: &mut R,
    queue: &mut UpQueue<E>,
    cut: Option<tokio::time::Instant>,
) -> Upstream<Result<WsMessage, E>>
where
    R: futures::Stream<Item = Result<WsMessage, E>> + Unpin,
{
    if let Some(item) = queue.pop() {
        return Upstream::Next(item);
    }
    if queue.torn {
        return std::future::pending().await;
    }
    let Some(deadline) = cut else {
        return Upstream::Next(rx.next().await);
    };
    match tokio::time::timeout_at(deadline, rx.next()).await {
        Ok(item) => Upstream::Next(item),
        Err(_) => Upstream::CutDone,
    }
}

/// [`next_upstream`] of a live link; a retired link (no socket) never yields.
async fn next_live_upstream<E>(
    io: Option<&mut UpIo>,
    queue: &mut UpQueue<E>,
    cut: Option<tokio::time::Instant>,
) -> Upstream<Result<WsMessage, E>>
where
    futures::stream::SplitStream<UpstreamWs>: futures::Stream<Item = Result<WsMessage, E>>,
{
    match io {
        Some(io) => next_upstream(&mut io.rx, queue, cut).await,
        None => std::future::pending().await,
    }
}

/// After a failed upstream write: the code of an upstream close frame already queued or read
/// within `window` (frames before it are dropped; the turn is over either way), or `None`.
async fn upstream_close_code<R, E>(
    rx: &mut R,
    queue: &mut UpQueue<E>,
    window: Duration,
) -> Option<u16>
where
    R: futures::Stream<Item = Result<WsMessage, E>> + Unpin,
{
    if let Some(code) = queue.close_code() {
        return code;
    }
    tokio::time::timeout(window, async {
        while let Some(Ok(m)) = rx.next().await {
            if let WsMessage::Close(f) = m {
                return f.map(|f| u16::from(f.code));
            }
        }
        None
    })
    .await
    .ok()
    .flatten()
}

/// Send Close and wait for its reply within one bound, then drop both halves.
async fn drain_close<T, R, E>(mut tx: T, mut rx: R, grace: Duration)
where
    T: futures::Sink<WsMessage> + Unpin,
    R: futures::Stream<Item = Result<WsMessage, E>> + Unpin,
{
    // Closing the abandoned connection must not hold up preparing its replacement.
    let _ = tokio::time::timeout(grace, async {
        let _ = tx.send(WsMessage::Close(None)).await;
        while let Some(Ok(m)) = rx.next().await {
            if matches!(m, WsMessage::Close(_)) {
                break;
            }
        }
    })
    .await;
}

/// How an upstream read ended without a frame: `(diagnostic class, record code, message)`.
/// The peer dropping TCP without a close handshake (tungstenite reports a clean EOF as
/// `ResetWithoutClosingHandshake`) is `upstream_ws_eof`; a reset, TLS or protocol failure
/// while reading is `upstream_ws_read_error`. An upstream close frame is `upstream_ws_close`
/// and a failed forward of a client frame `upstream_ws_send_error` (both at their call site).
fn upstream_end(
    r: &Option<Result<WsMessage, tokio_tungstenite::tungstenite::Error>>,
) -> (&'static str, &'static str, String) {
    use tokio_tungstenite::tungstenite::error::{Error as E, ProtocolError};
    match r {
        None => (
            "eof",
            ErrorCode::UpstreamWsEof.as_str(),
            "upstream websocket ended without a close frame (connection closed)".into(),
        ),
        Some(Err(
            e @ (E::ConnectionClosed
            | E::AlreadyClosed
            | E::Protocol(ProtocolError::ResetWithoutClosingHandshake)),
        )) => (
            "eof",
            ErrorCode::UpstreamWsEof.as_str(),
            format!("upstream websocket ended without a close frame ({e})"),
        ),
        Some(Err(e)) => (
            "read_error",
            ErrorCode::UpstreamWsReadError.as_str(),
            format!("upstream websocket read failed (transport error: {e})"),
        ),
        // Callers handle every message; kept total for the signature.
        Some(Ok(_)) => (
            "eof",
            ErrorCode::UpstreamWsEof.as_str(),
            "upstream websocket ended without a close frame".into(),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn upstream_close_code_after_a_failed_write() {
        use tokio_tungstenite::tungstenite::Error as E;
        type Item = Result<WsMessage, E>;
        let close = |code: u16| {
            WsMessage::Close(Some(UpCloseFrame {
                code: CloseCode::from(code),
                reason: "message too big".into(),
            }))
        };
        let peek = |items: Vec<Item>| async move {
            let mut rx = futures::stream::iter(items);
            upstream_close_code(&mut rx, &mut UpQueue::default(), TOO_BIG_PEEK).await
        };
        assert_eq!(peek(vec![Ok(close(1009))]).await, Some(1009));
        // Frames before the close are skipped.
        assert_eq!(
            peek(vec![
                Ok(WsMessage::text("{}")),
                Ok(WsMessage::Ping(Vec::new().into())),
                Ok(close(1009))
            ])
            .await,
            Some(1009)
        );
        assert_eq!(peek(vec![Ok(close(1011))]).await, Some(1011));
        assert_eq!(peek(vec![Ok(WsMessage::Close(None))]).await, None);
        assert_eq!(
            peek(vec![Err(E::ConnectionClosed), Ok(close(1009))]).await,
            None
        );
        assert_eq!(peek(vec![]).await, None);
        // Nothing within the window: bounded.
        let mut pending = futures::stream::pending::<Item>();
        let t = tokio::time::Instant::now();
        assert_eq!(
            upstream_close_code(
                &mut pending,
                &mut UpQueue::default(),
                Duration::from_millis(50)
            )
            .await,
            None
        );
        assert!(t.elapsed() < Duration::from_secs(2));
        // A close frame already read during the write counts without reading again.
        let mut queue = UpQueue::<E>::default();
        queue.push(Some(Ok(WsMessage::text("{}"))));
        queue.push(Some(Ok(close(1009))));
        assert_eq!(
            upstream_close_code(&mut pending, &mut queue, Duration::from_millis(50)).await,
            Some(1009)
        );
    }

    #[tokio::test]
    async fn close_drains_inflight_data_even_after_capacity_fuses_the_stream() {
        use tungstenite::protocol::{Role, WebSocketConfig};
        for capacity in [false, true] {
            let (server, client) = tokio::io::duplex(64);
            let mut cfg = WebSocketConfig::default();
            if capacity {
                cfg.max_message_size = Some(8);
                cfg.max_frame_size = Some(8);
            }
            let mut server = tokio_tungstenite::WebSocketStream::from_raw_socket(
                server,
                Role::Server,
                Some(cfg),
            )
            .await;
            let mut client =
                tokio_tungstenite::WebSocketStream::from_raw_socket(client, Role::Client, None)
                    .await;
            let code = if capacity { 1009 } else { 1011 };
            let closing = async {
                if capacity {
                    assert!(matches!(
                        server.next().await,
                        Some(Err(tungstenite::Error::Capacity(_)))
                    ));
                }
                close_downstream(&mut server, close_frame(code, "test"), capacity).await;
            };
            let sending = async {
                client
                    .send(Message::text("x".repeat(64 * 1024)))
                    .await
                    .unwrap();
                assert!(
                    matches!(client.next().await, Some(Ok(Message::Close(Some(f)))) if u16::from(f.code) == code)
                );
                client.flush().await.unwrap();
                drop(client);
            };
            tokio::time::timeout(Duration::from_secs(1), async {
                tokio::join!(closing, sending);
            })
            .await
            .expect("close must drain bytes while the client is still sending");
        }
    }

    #[test]
    fn upstream_end_splits_eof_from_read_error() {
        use tokio_tungstenite::tungstenite::error::{Error as E, ProtocolError};
        let eof = |r: Option<Result<WsMessage, E>>| upstream_end(&r);
        assert_eq!(eof(None).0, "eof");
        assert_eq!(eof(None).1, "upstream_ws_eof");
        assert_eq!(
            eof(Some(Err(E::Protocol(
                ProtocolError::ResetWithoutClosingHandshake
            ))))
            .1,
            "upstream_ws_eof"
        );
        assert_eq!(eof(Some(Err(E::ConnectionClosed))).1, "upstream_ws_eof");
        let reset = eof(Some(Err(E::Io(std::io::Error::from(
            std::io::ErrorKind::ConnectionReset,
        )))));
        assert_eq!((reset.0, reset.1), ("read_error", "upstream_ws_read_error"));
        assert!(reset
            .2
            .starts_with("upstream websocket read failed (transport error: "));
    }

    #[derive(Clone, Default)]
    struct StreamWarnings(std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>);
    impl tracing::Subscriber for StreamWarnings {
        fn enabled(&self, m: &tracing::Metadata<'_>) -> bool {
            m.fields().field("terminal_received").is_some()
        }
        fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }
        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
        fn enter(&self, _: &tracing::span::Id) {}
        fn exit(&self, _: &tracing::span::Id) {}
        fn event(&self, event: &tracing::Event<'_>) {
            struct Fields(serde_json::Map<String, serde_json::Value>);
            impl tracing::field::Visit for Fields {
                fn record_u64(&mut self, f: &tracing::field::Field, v: u64) {
                    self.0.insert(f.name().into(), v.into());
                }
                fn record_bool(&mut self, f: &tracing::field::Field, v: bool) {
                    self.0.insert(f.name().into(), v.into());
                }
                fn record_str(&mut self, f: &tracing::field::Field, v: &str) {
                    self.0.insert(f.name().into(), v.into());
                }
                fn record_debug(&mut self, f: &tracing::field::Field, v: &dyn std::fmt::Debug) {
                    self.0.insert(f.name().into(), format!("{v:?}").into());
                }
            }
            let mut fields = Fields(serde_json::Map::new());
            event.record(&mut fields);
            self.0.lock().unwrap().push(fields.0.into());
        }
    }

    #[tokio::test]
    // Tungstenite's handshake callback requires its concrete HTTP error response.
    #[allow(clippy::result_large_err)]
    async fn replay_write_failure_has_fresh_progress_and_preserves_cancellation() {
        let warnings = StreamWarnings::default();
        // Retain both dispatchers, as in server/tests/it/forward.rs: parallel tests
        // must not cache `never` for this shared diagnostic callsite.
        let _ordinary = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
        let _capture = tracing::subscriber::set_default(warnings.clone());
        tokio::time::timeout(Duration::from_secs(3), async {
            for cause in ["write_error", "force", "client_close"] {
                warnings.0.lock().unwrap().clear();
                let mut progress = StreamObservation::new();
                progress.activity();
                for text in [
                    r#"{"type":"response.created"}"#,
                    r#"{"type":"error","error":{"code":"server_is_overloaded"}}"#,
                ] {
                    let classified = classify(None, text).ws_view(text);
                    progress.event(classified.ty.as_deref().unwrap());
                }
                assert_eq!(progress.events, 2);

                // A real WS handshake on a tiny in-memory transport. The redialed
                // server stops reading, so a small request deterministically blocks.
                let (client, server) = tokio::io::duplex(64);
                let (up, server) = tokio::join!(
                    tokio_tungstenite::client_async("ws://127.0.0.1/replay", client),
                    tokio_tungstenite::accept_hdr_async(
                        server,
                        |_: &tungstenite::handshake::server::Request,
                         mut r: tungstenite::handshake::server::Response| {
                            r.headers_mut()
                                .insert("x-request-id", "replay-handshake-id".parse().unwrap());
                            Ok(r)
                        }
                    )
                );
                let (mut up, handshake) = up.unwrap();
                let server = server.unwrap();
                let request_id = crate::errors::request_id(handshake.headers());
                let drain = ciallopa_upstream::drain::Drain::default();
                let (client_tx, mut client_rx) = futures::channel::mpsc::unbounded();
                let mut queued = None;
                let request = format!(
                    r#"{{"type":"response.create","input":"{}"}}"#,
                    "private-input".repeat(16)
                );
                let outcome = {
                    let mut up_rx = futures::stream::pending::<Result<WsMessage, ()>>();
                    let mut up_queue = UpQueue::default();
                    let send = write_replay(
                        up.send(WsMessage::text(request)),
                        &mut client_rx,
                        &mut queued,
                        &mut up_rx,
                        &mut up_queue,
                        &drain,
                        &mut progress,
                        Instant::now(),
                        "b",
                        request_id.as_deref(),
                        None,
                    );
                    tokio::pin!(send);
                    assert!(
                        futures::poll!(&mut send).is_pending(),
                        "fixture must backpressure the replay write"
                    );
                    if cause == "client_close" {
                        client_tx
                            .unbounded_send(Ok(WsMessage::Close(None)))
                            .unwrap();
                        let outcome = send.await;
                        drop(server);
                        outcome
                    } else {
                        if cause == "force" {
                            drain.force();
                        }
                        drop(server);
                        send.await
                    }
                };
                if cause == "client_close" {
                    assert!(matches!(outcome, WriteResult::Close(Close::Interrupted)));
                } else {
                    assert!(matches!(outcome, WriteResult::Sent(Err(_))));
                }
                assert_eq!(progress.events, 0);
                let logs = warnings.0.lock().unwrap().clone();
                if cause != "write_error" {
                    assert!(logs.is_empty(), "{cause}: {logs:?}");
                    continue;
                }
                assert_eq!(logs.len(), 1, "{logs:?}");
                let log = &logs[0];
                assert_eq!(log["transport"], "ws");
                assert_eq!(log["error_class"], "write_error");
                assert_eq!(log["account"], "b");
                assert_eq!(log["upstream_request_id"], "replay-handshake-id");
                assert_eq!(log["event_count"], 0);
                assert_eq!(log["terminal_received"], false);
                assert_eq!(log["activity_received"], false);
                assert!(log["last_event"].is_null());
                assert!(log.get("error").is_none());
                assert!(!log.to_string().contains("private-input"));
            }
        })
        .await
        .expect("replay write fixtures must finish within one bound");
    }

    #[tokio::test]
    async fn pending_upstream_write_closes_oversized_client_message_with_1009() {
        use tungstenite::protocol::{Role, WebSocketConfig};
        let (server, client) = tokio::io::duplex(1024);
        let config = WebSocketConfig::default().max_message_size(Some(8));
        let mut server =
            tokio_tungstenite::WebSocketStream::from_raw_socket(server, Role::Server, Some(config))
                .await;
        let mut client =
            tokio_tungstenite::WebSocketStream::from_raw_socket(client, Role::Client, None).await;
        client.send(Message::text("too large")).await.unwrap();
        let result = tokio::time::timeout(
            Duration::from_secs(1),
            write_watched(
                std::future::pending::<()>(),
                &mut server,
                &mut None,
                &mut futures::stream::pending::<Result<WsMessage, ()>>(),
                &mut UpQueue::default(),
            ),
        )
        .await
        .expect("capacity must interrupt a blocked send");
        let WriteResult::Close(reason) = result else {
            panic!("expected downstream close");
        };
        server
            .send(downstream_close_frame(&reason, "a"))
            .await
            .unwrap();
        assert!(matches!(client.next().await,
            Some(Ok(Message::Close(Some(f)))) if u16::from(f.code) == 1009));
    }

    #[tokio::test]
    async fn pending_upstream_write_observes_client_close_or_eof() {
        for messages in [vec![Ok(WsMessage::Close(None))], vec![]] {
            let mut rx = futures::stream::iter(messages);
            let mut queued = None;
            let outcome = tokio::time::timeout(
                Duration::from_secs(1),
                write_watched(
                    std::future::pending::<()>(),
                    &mut rx,
                    &mut queued,
                    &mut futures::stream::pending::<Result<WsMessage, ()>>(),
                    &mut UpQueue::default(),
                ),
            )
            .await
            .expect("client cancellation must not wait for a blocked write");
            assert!(matches!(outcome, WriteResult::Close(Close::Interrupted)));
            assert!(queued.is_none());
        }
    }

    #[tokio::test]
    async fn pending_upstream_write_keeps_one_following_message_in_order() {
        let mut rx =
            futures::stream::iter([Ok(WsMessage::text("first")), Ok(WsMessage::text("second"))]);
        let mut queued = None;
        let outcome = write_watched(
            tokio::time::sleep(Duration::from_millis(20)),
            &mut rx,
            &mut queued,
            &mut futures::stream::pending::<Result<WsMessage, ()>>(),
            &mut UpQueue::default(),
        )
        .await;
        assert!(matches!(outcome, WriteResult::Sent(())));
        assert_eq!(queued.as_ref().unwrap().to_text().unwrap(), "first");
        let first = next_downstream(&mut rx, &mut queued)
            .await
            .unwrap()
            .unwrap();
        let second = next_downstream(&mut rx, &mut queued)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(first.to_text().unwrap(), "first");
        assert_eq!(second.to_text().unwrap(), "second");
        assert!(queued.is_none());
    }

    /// A write that finishes only when released, observing whether it was dropped early.
    fn gated_write() -> (
        futures::channel::oneshot::Sender<()>,
        std::sync::Arc<std::sync::atomic::AtomicBool>,
        impl std::future::Future<Output = ()>,
    ) {
        let (release, gate) = futures::channel::oneshot::channel::<()>();
        let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = done.clone();
        let write = async move {
            let _ = gate.await;
            flag.store(true, std::sync::atomic::Ordering::SeqCst);
        };
        (release, done, write)
    }

    fn text_of(item: &UpItem<()>) -> String {
        match item {
            Some(Ok(WsMessage::Text(t))) => t.to_string(),
            Some(Ok(WsMessage::Ping(_))) => "ping".into(),
            Some(Ok(WsMessage::Pong(_))) => "pong".into(),
            Some(Ok(WsMessage::Close(_))) => "close".into(),
            Some(Ok(_)) => "other".into(),
            Some(Err(())) => "err".into(),
            None => "eof".into(),
        }
    }

    #[tokio::test]
    async fn pending_write_queues_non_terminal_upstream_frames_without_cancelling() {
        let rate_limits =
            r#"{"type":"codex.rate_limits","rate_limits":{"primary":{"used_percent":5}}}"#;
        let (up_tx, mut up_rx) = futures::channel::mpsc::unbounded::<Result<WsMessage, ()>>();
        for frame in [
            WsMessage::Ping(Vec::new().into()),
            WsMessage::Pong(Vec::new().into()),
            WsMessage::text(rate_limits),
        ] {
            up_tx.unbounded_send(Ok(frame)).unwrap();
        }
        let (release, done, write) = gated_write();
        let mut queue = UpQueue::default();
        let mut client = futures::stream::pending();
        let mut queued = None;
        let outcome = {
            let send = write_watched(write, &mut client, &mut queued, &mut up_rx, &mut queue);
            tokio::pin!(send);
            assert!(futures::poll!(&mut send).is_pending());
            release.send(()).unwrap();
            tokio::time::timeout(Duration::from_secs(1), send)
                .await
                .expect("write finishes once released")
        };
        assert!(matches!(outcome, WriteResult::Sent(())));
        assert!(
            done.load(std::sync::atomic::Ordering::SeqCst),
            "write ran to completion"
        );
        assert!(!queue.torn);
        assert!(
            queue.seen.is_some(),
            "frames during the write renew the idle timer"
        );
        let order: Vec<_> = queue.items.iter().map(text_of).collect();
        assert_eq!(order, ["ping", "pong", rate_limits]);
        // The relay loop reads the queue first, in order, then the live stream.
        up_tx.unbounded_send(Ok(WsMessage::text("live"))).unwrap();
        let mut seen = Vec::new();
        for _ in 0..4 {
            match next_upstream(&mut up_rx, &mut queue, None).await {
                Upstream::Next(item) => seen.push(text_of(&item)),
                Upstream::CutDone => unreachable!(),
            }
        }
        assert_eq!(seen, ["ping", "pong", rate_limits, "live"]);
        assert_eq!(queue.bytes, 0);
    }

    #[tokio::test]
    async fn pending_write_stops_only_on_upstream_end_or_redial_error() {
        let overloaded = r#"{"type":"error","error":{"type":"service_unavailable_error","code":"server_is_overloaded"}}"#;
        let usage_limit = r#"{"type":"error","status":429,"error":{"type":"usage_limit_reached","message":"limit"}}"#;
        let cases: Vec<(&str, Option<Result<WsMessage, ()>>)> = vec![
            ("close", Some(Ok(WsMessage::Close(None)))),
            ("err", Some(Err(()))),
            ("eof", None),
            (overloaded, Some(Ok(WsMessage::text(overloaded)))),
            (usage_limit, Some(Ok(WsMessage::text(usage_limit)))),
        ];
        for (name, end) in cases {
            let (up_tx, mut up_rx) = futures::channel::mpsc::unbounded::<Result<WsMessage, ()>>();
            up_tx
                .unbounded_send(Ok(WsMessage::Ping(Vec::new().into())))
                .unwrap();
            match end {
                Some(item) => up_tx.unbounded_send(item).unwrap(),
                None => drop(up_tx),
            }
            let (_release, done, write) = gated_write();
            let mut queue = UpQueue::default();
            let mut client = futures::stream::pending();
            let mut queued = None;
            let outcome = tokio::time::timeout(
                Duration::from_secs(1),
                write_watched(write, &mut client, &mut queued, &mut up_rx, &mut queue),
            )
            .await
            .unwrap_or_else(|_| panic!("{name}: an upstream end must not wait for the write"));
            assert!(matches!(outcome, WriteResult::UpstreamEnded), "{name}");
            assert!(!done.load(std::sync::atomic::Ordering::SeqCst), "{name}");
            assert!(queue.torn, "{name}: a dropped write tears the link");
            let order: Vec<_> = queue.items.iter().map(text_of).collect();
            assert_eq!(
                order,
                ["ping", name],
                "{name}: the end is queued last, in order"
            );
            // A torn link is read only up to its queue.
            for _ in 0..2 {
                assert!(matches!(
                    next_upstream(&mut up_rx, &mut queue, None).await,
                    Upstream::Next(_)
                ));
            }
            assert!(
                tokio::time::timeout(
                    Duration::from_millis(20),
                    next_upstream(&mut up_rx, &mut queue, None)
                )
                .await
                .is_err(),
                "{name}: nothing is read past a torn link's queue"
            );
        }
    }

    #[tokio::test]
    async fn pending_write_upstream_lookahead_is_bounded() {
        let mut up_rx =
            futures::stream::repeat_with(|| Ok::<_, ()>(WsMessage::Ping(Vec::new().into())));
        let (release, done, write) = gated_write();
        let mut queue = UpQueue::default();
        let mut client = futures::stream::pending();
        let mut queued = None;
        let outcome = {
            let send = write_watched(write, &mut client, &mut queued, &mut up_rx, &mut queue);
            tokio::pin!(send);
            assert!(futures::poll!(&mut send).is_pending());
            release.send(()).unwrap();
            send.await
        };
        assert!(matches!(outcome, WriteResult::Sent(())));
        assert!(done.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(queue.items.len(), UP_LOOKAHEAD_FRAMES);
        assert!(!queue.torn);
    }

    #[tokio::test]
    async fn force_releases_a_relay_stuck_inside_a_send_or_connect() {
        let drain = std::sync::Arc::new(ciallopa_upstream::drain::Drain::default());
        let session = drain.enter();
        let lease = drain.admit(1).expect("one available slot");
        let (started, ready) = tokio::sync::oneshot::channel();
        let blocked = async move {
            let (_session, _lease) = (session, lease);
            let _ = started.send(());
            std::future::pending::<()>().await;
        };
        let task = tokio::spawn(finish_on_shutdown(
            drain.clone(),
            Duration::from_millis(20),
            blocked,
        ));
        ready.await.expect("relay entered its blocked branch");
        drain.force();
        tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .expect("force must bound a branch that cannot observe drain itself")
            .expect("relay task");
        assert_eq!(drain.inflight(), 0);
        assert_eq!(drain.active(), 0);
    }
}
