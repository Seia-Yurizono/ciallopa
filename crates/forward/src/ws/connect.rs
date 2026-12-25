use crate::attempt::{Accepted, Dialed, Loop, Phase, Policy, SendInfo, Transport};
use crate::headers::upstream_headers;
use crate::usage::{quota_obs, Tracker};
use crate::{errors, AppState};
use axum::response::Response;
use ciallopa_core::catalog::ErrorCode;
use ciallopa_core::{AccountId, Credentials, RouteRequest};
use ciallopa_upstream::ws::handshake_status;
use ciallopa_upstream::UpstreamWs;
use http::HeaderMap;
use std::time::Duration;

/// Accounts a downstream connection has served, for `x-codex-turn-state` of unknown owner:
/// the client's value can only belong to the account the connection was opened on.
#[derive(Clone, Copy)]
pub(super) enum TurnStateOrigin<'a> {
    /// The handshake: the first account tried may own it.
    Initial,
    /// A redial; the connection has only served this account so far.
    Pinned(&'a AccountId),
    /// A redial after the connection has served another account.
    Switched,
}

impl TurnStateOrigin<'_> {
    /// Whether an attempt on `id` with `route` has left the owner.
    fn switched(self, id: &AccountId, route: &RouteRequest) -> bool {
        match self {
            Self::Initial => !route.exclude.is_empty(),
            Self::Pinned(orig) => id != orig || !route.exclude.is_empty(),
            Self::Switched => true,
        }
    }
}

/// `held` is the time already spent waiting for a cooldown, out of one budget (`cooldown_wait`).
#[allow(clippy::too_many_arguments)]
pub(super) async fn connect(
    st: &AppState,
    path: &str,
    headers: &HeaderMap,
    origin: TurnStateOrigin<'_>,
    route: &mut RouteRequest,
    hold_cap: Duration,
    held: &mut Duration,
    tracker: Option<&mut Tracker>,
) -> Result<(UpstreamWs, HeaderMap, AccountId, u64), Response> {
    let mut policy = if hold_cap == crate::attempt::WS_HOLD_MAX {
        Policy::ws_handshake()
    } else {
        Policy::ws_redial()
    };
    policy.hold_cap = hold_cap;
    let transport = WsTransport {
        st,
        path,
        headers,
        origin,
    };
    let mut info = SendInfo::default();
    info.held = *held;
    let result = Loop {
        st,
        transport,
        policy,
        route,
        info: &mut info,
        tracker,
    }
    .run()
    .await;
    *held = info.held;
    let (accepted, id) = result?;
    match accepted {
        Accepted::Connected((ws, headers, generation)) => Ok((ws, headers, id, generation)),
        Accepted::Passthrough {
            status,
            headers,
            body,
        } => Err(crate::attempt::buffered(status, &headers, body)),
    }
}

struct WsTransport<'a> {
    st: &'a AppState,
    path: &'a str,
    headers: &'a HeaderMap,
    origin: TurnStateOrigin<'a>,
}

impl Transport for WsTransport<'_> {
    type Conn = (UpstreamWs, HeaderMap, u64);
    const IS_HANDSHAKE: bool = true;

    async fn dial(
        &mut self,
        id: &AccountId,
        creds: &Credentials,
        route: &RouteRequest,
        phase: &mut Phase,
        policy: &Policy,
        mut tracker: Option<&mut Tracker>,
    ) -> Dialed<Self::Conn> {
        // Capture before the dial reads egress options.
        let generation = self.st.upstream.egress_gen();
        let headers = upstream_headers(
            &crate::turn_state::scope(self.headers, id, self.origin.switched(id, route)),
            creds,
        );
        let quota_id = self
            .st
            .usage
            .as_ref()
            .zip(route.attempt_at)
            .map(|(rec, at)| rec.ids.next_at_time(at));
        let sent = std::time::Instant::now();
        if let Some(t) = tracker.as_deref_mut() {
            t.prep(sent);
        }
        match self.st.upstream.ws_connect_as(id, self.path, headers).await {
            Ok((ws, response)) => {
                if let Some(t) = tracker {
                    t.received_headers(sent);
                }
                if let Some((rec, quota_id)) = self.st.usage.as_ref().zip(quota_id) {
                    if let Some(quota) = quota_obs(response.headers()) {
                        // A handshake can establish a cycle, but successful 101s are not request rows.
                        let cfg = self.st.config.load();
                        rec.observe_quota_with_id_at(
                            quota_id,
                            id,
                            &cfg.instance_id,
                            quota,
                            route.attempt_at.map(crate::usage::unix_ms),
                        );
                    }
                }
                if policy.note_successful_attempt {
                    self.st.router.note_attempt(id);
                }
                Dialed::Connected {
                    conn: (ws, response.headers().clone(), generation),
                    status: 101,
                }
            }
            Err(e) => {
                if let Some((status, headers, body)) = handshake_status(&e) {
                    self.st.router.note_attempt(id);
                    *phase = Phase::ReadingError {
                        account: id.clone(),
                        status,
                        request_id: errors::request_id(&headers),
                    };
                    Dialed::Refused {
                        status,
                        headers,
                        body: body.into(),
                    }
                } else {
                    let code = match &e {
                        ciallopa_upstream::UpstreamError::Proxy(_) => {
                            ErrorCode::ProxyConnect.as_str()
                        }
                        ciallopa_upstream::UpstreamError::ProxyTimeout(_) => {
                            ErrorCode::ProxyTimeout.as_str()
                        }
                        _ => errors::ws_connect_code(&e),
                    };
                    Dialed::Transport {
                        code,
                        cause: errors::chain(&e),
                    }
                }
            }
        }
    }

    fn headers(conn: &Self::Conn) -> &HeaderMap {
        &conn.1
    }
}
