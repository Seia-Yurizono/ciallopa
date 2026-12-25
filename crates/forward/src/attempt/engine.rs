use super::policy::{classify, decide, Ctx, Final, RetryWait, Seen, Verdict};
use super::*;
use crate::classify::log_account_error;
use crate::timing::{scale, switch_jitter};
use ciallopa_core::catalog::ErrorCode;
use ciallopa_core::Credentials;
use std::future::Future;
use std::time::SystemTime;

pub(crate) enum Dialed<C> {
    Connected {
        conn: C,
        status: u16,
    },
    Refused {
        status: u16,
        headers: HeaderMap,
        body: Bytes,
    },
    BodyIncomplete {
        status: u16,
        headers: HeaderMap,
        failure: crate::limits::BodyFailure,
    },
    UnsupportedEncoding {
        status: u16,
        request_id: Option<String>,
        message: String,
    },
    Transport {
        code: &'static str,
        cause: String,
    },
}

#[derive(Debug, PartialEq)]
pub(super) enum Refusal {
    Overloaded { code: String },
    Unauthorized,
    Account(Outcome),
    ModelUnsupported { retry_after: Option<Duration> },
    EgressBlocked(crate::egress::Block),
    Server { retry_after: Option<Duration> },
    Client,
}

// Ordinary 429s report their snapshot under the cooldown lock. Image-only
// limits never update the account quota or key-share baseline.
fn refusal_quota(seen: &Seen, headers: &HeaderMap) -> Option<ciallopa_core::QuotaSnapshot> {
    (!is_rate_limit(seen))
        .then(|| ciallopa_routing::parse_quota(headers))
        .flatten()
}

fn is_rate_limit(seen: &Seen) -> bool {
    matches!(
        seen,
        Seen::Refused(Refusal::Account(
            Outcome::RateLimited { .. } | Outcome::ImageRateLimited { .. },
        ))
    )
}

pub(crate) trait Transport {
    type Conn;
    const IS_HANDSHAKE: bool = false;
    fn dial(
        &mut self,
        id: &AccountId,
        creds: &Credentials,
        route: &RouteRequest,
        phase: &mut Phase,
        policy: &Policy,
        tracker: Option<&mut Tracker>,
    ) -> impl Future<Output = Dialed<Self::Conn>> + Send;
    fn headers(conn: &Self::Conn) -> &HeaderMap;
}

pub(crate) enum Accepted<C> {
    Connected(C),
    Passthrough {
        status: u16,
        headers: HeaderMap,
        body: Bytes,
    },
}

/// The account/headers of an interrupted operation, without independent optional fields.
#[derive(Default)]
pub(crate) enum Phase {
    #[default]
    Selecting,
    Holding,
    Credentials {
        account: AccountId,
    },
    Dialing {
        account: AccountId,
    },
    ReadingError {
        account: AccountId,
        status: u16,
        request_id: Option<String>,
    },
}

impl Phase {
    pub(super) fn timeout(&self, attempts: &mut errors::Attempts, response: &mut Response) {
        let (account, head) = match self {
            Self::Credentials { account } | Self::Dialing { account } => (account, None),
            Self::ReadingError {
                account,
                status,
                request_id,
            } => (account, Some((*status, request_id))),
            Self::Selecting | Self::Holding => return,
        };
        let mut a = errors::attempt(account, "preparation");
        a.code = Some(ErrorCode::PreparationTimeout.as_str().into());
        a.action = Next::Stop.into();
        if let Some((status, request_id)) = head {
            a.status = Some(status);
            a.upstream_request_id.clone_from(request_id);
            if let Some(meta) = response.extensions_mut().get_mut::<errors::ErrMeta>() {
                meta.upstream_status = Some(status);
                meta.upstream_request_id.clone_from(request_id);
                meta.message = Some(format!("HTTP preparation budget exhausted after upstream HTTP {status}; no complete response forwarded"));
            }
        }
        attempts.push(a);
    }
}

pub(crate) struct Loop<'a, T> {
    pub st: &'a AppState,
    pub transport: T,
    pub policy: Policy,
    pub route: &'a mut RouteRequest,
    pub info: &'a mut SendInfo,
    pub tracker: Option<&'a mut Tracker>,
}

impl<T: Transport> Loop<'_, T> {
    /// Every error is checked against the pool: one account's exhaustion is not the pool's.
    pub async fn run(mut self) -> Result<(Accepted<T::Conn>, AccountId), Response> {
        let result = self.attempts().await;
        result.map_err(|response| crate::pool::settle(self.st, self.route, self.info, response))
    }

    async fn attempts(&mut self) -> Result<(Accepted<T::Conn>, AccountId), Response> {
        let mut best = Best::default();
        let mut last_net = None;
        'select: loop {
            self.info.leave_account();
            // Every attempt (retry, hold wake-up, WS handshake and redial) re-reads the live
            // key: a deleted key stops, a narrowed allowlist applies before the next dial.
            if !crate::refresh_live_key(&self.st.config, self.route) {
                return Err(errors::invalid_api_key());
            }
            let accounts = self.st.accounts.accounts();
            let id = match self.st.router.select(self.route, &accounts) {
                Ok(s) => s.account,
                Err(RouteError::AllCoolingDown {
                    retry_after,
                    quota,
                    reason,
                }) => {
                    let cooling = Cooling::decide(
                        crate::pool::hold_budget(self.st),
                        retry_after,
                        reason,
                        self.info.held,
                        self.policy.hold_cap,
                    );
                    if let Cooling::Hold(wait) = cooling {
                        self.info.leave_account();
                        self.info.phase = Phase::Holding;
                        hold(wait, &mut self.info.held, self.tracker.as_deref_mut()).await;
                        continue;
                    }
                    return Err(best.or(|| match (&cooling, last_net) {
                        (Cooling::Quota, _) | (_, None) => {
                            cooling.respond(self.st, retry_after, quota)
                        }
                        (_, Some(code)) => errors::network(code),
                    }));
                }
                Err(RouteError::KeyQuotaShareExhausted) => return Err(best.on_key_cap(last_net)),
                Err(RouteError::NoAccounts) => {
                    // A confirmed rejection after prelude failover leaves the
                    // known supporter excluded for this request only.
                    let code = if self.route.exclude.last().is_some_and(|last| {
                        let model = ciallopa_routing::canonical_model_key(&self.route.model);
                        self.st
                            .router
                            .has_eligible_supporter(self.route, last, &accounts)
                            && self.st.router.model_cooldowns(last).iter().any(|c| {
                                c.reason == CooldownReason::ModelUnsupported && c.model == model
                            })
                    }) {
                        "server_is_overloaded"
                    } else if self.route.allowed_accounts.is_some() {
                        // Never names or counts the allowed subscriptions to the API key caller.
                        ErrorCode::KeySubscriptionsUnavailable.as_str()
                    } else if accounts.is_empty() {
                        ErrorCode::NoAccount.as_str()
                    } else {
                        ErrorCode::NoUsableAccount.as_str()
                    };
                    if code != "server_is_overloaded" {
                        errors::warn_unroutable(code, accounts.len());
                    }
                    return Err(best.or(|| match last_net {
                        Some(code) => errors::network(code),
                        None => errors::local(
                            StatusCode::SERVICE_UNAVAILABLE,
                            errors::SRC_LOCAL,
                            code,
                            None,
                        ),
                    }));
                }
            };
            self.info.phase = Phase::Credentials {
                account: id.clone(),
            };
            if let Some(t) = self.tracker.as_deref_mut() {
                // Active WS turns adopt a new account only after a successful redial.
                if t.rec.transport != ciallopa_usage::Transport::Ws || t.rec.status == 0 {
                    t.accounts(&self.route.exclude, Some(&id));
                }
            }
            let mut creds = match Tracker::credential_time(
                self.tracker.as_deref_mut(),
                self.st.accounts.credentials(&id),
            )
            .await
            {
                Ok(c) => c,
                Err(e) => {
                    tracing::warn!(account = %ciallopa_core::a(&id), error = %e, "credentials unavailable");
                    let revoked = cools_on_credentials_error(&e);
                    self.record(&id, "refresh", |a| {
                        a.code = Some(
                            if revoked {
                                "refresh_revoked"
                            } else {
                                "refresh_transient"
                            }
                            .into(),
                        );
                        a.action = Next::Switch.into();
                    });
                    if revoked {
                        self.st.router.report(self.route, &id, &Outcome::AuthFailed);
                        self.info.unfit.push(id.clone());
                    }
                    self.route.exclude.push(id);
                    continue;
                }
            };
            let mut refreshed = false;
            loop {
                // Credentials, a refresh or an overload wait may have outlived the key itself:
                // a deleted key stops, and an account dropped from the allowlist is never
                // dialed again — the request reselects from the narrowed list instead.
                if !crate::refresh_live_key(&self.st.config, self.route) {
                    return Err(errors::invalid_api_key());
                }
                if !self.route.allows(&id) {
                    continue 'select;
                }
                // Credentials, a refresh or an overload wait may have outlived the key's budget.
                if self.st.router.key_share_exhausted(self.route, &id) {
                    if others_usable(self.st, &self.st.accounts.accounts(), self.route, &id) {
                        self.route.exclude.push(id);
                    }
                    continue 'select;
                }
                // A redial is a separate handshake. The active WS row belongs to the
                // turn and gets its timestamp only when the frame is actually sent.
                crate::usage::start_attempt(
                    self.route,
                    self.tracker.as_deref_mut().filter(|t| {
                        t.rec.transport != ciallopa_usage::Transport::Ws || t.rec.status == 0
                    }),
                    !T::IS_HANDSHAKE,
                );
                self.info.phase = Phase::Dialing {
                    account: id.clone(),
                };
                if let Some(t) = self.tracker.as_deref_mut() {
                    t.reset_headers();
                }
                let dialed = self
                    .transport
                    .dial(
                        &id,
                        &creds,
                        self.route,
                        &mut self.info.phase,
                        &self.policy,
                        self.tracker.as_deref_mut(),
                    )
                    .await;
                let mut seen = classify(
                    &dialed,
                    &self.st.config.load().upstream_opts,
                    self.route.images,
                );
                // A known supporter confirms the rejection even while it is cooling.
                if let Seen::Refused(Refusal::ModelUnsupported { retry_after }) = seen {
                    if self
                        .st
                        .router
                        .has_eligible_supporter(self.route, &id, &accounts)
                    {
                        seen = Seen::Refused(Refusal::Account(Outcome::ModelUnsupported {
                            retry_after,
                        }));
                    }
                }
                let others = matches!(
                    seen,
                    Seen::Transport(_)
                        | Seen::Refused(
                            Refusal::Overloaded { .. }
                                | Refusal::Server { .. }
                                | Refusal::ModelUnsupported { .. }
                        )
                ) && others_usable(self.st, &accounts, self.route, &id);
                let mut ctx = Ctx {
                    images: self.route.images,
                    others,
                    transient: self.info.retries,
                    model_unsupported_switches: self.info.model_unsupported_switches,
                    refreshed,
                    refresh_failed: false,
                    overload: OverloadPlan::PassThrough,
                    no_more_retry: false,
                };
                if let Dialed::Refused { headers, .. } = &dialed {
                    if let Some(quota) = refusal_quota(&seen, headers) {
                        // A refusal cannot complete, even if a retry of the same
                        // request succeeds on this account.
                        self.st.router.observe_quota(
                            &id,
                            &quota,
                            self.route.attempt_at.expect("dial started"),
                        );
                    }
                    if !is_rate_limit(&seen) {
                        crate::pool::observe_limit_headers(
                            self.st,
                            &id,
                            headers,
                            self.route.attempt_at,
                        );
                    }
                    ctx.no_more_retry = matches!(seen, Seen::Refused(Refusal::Server { .. }))
                        && no_more_retry(headers);
                    if matches!(seen, Seen::Refused(Refusal::Overloaded { .. })) {
                        // Handshakes have no frame replay counter; exclusion bounds their switches.
                        ctx.overload = self.policy.overload_plan(
                            others,
                            self.info.overload_waited,
                            headers,
                            self.st.config.load().upstream_opts.overload_retry_wait_secs,
                            0,
                            usize::MAX,
                        );
                    }
                }
                let mut verdict = decide(&self.policy, &seen, &ctx);
                if verdict == Verdict::RefreshRetry {
                    refreshed = true;
                    match Tracker::credential_time(
                        self.tracker.as_deref_mut(),
                        self.st.accounts.force_refresh(&id),
                    )
                    .await
                    {
                        Ok(c) => {
                            self.record(&id, "http", |a| {
                                a.status = Some(401);
                                a.action = Next::RefreshRetry.into();
                            });
                            creds = c;
                            continue;
                        }
                        Err(e) => {
                            tracing::warn!(account = %ciallopa_core::a(&id), error = %e, "force refresh failed")
                        }
                    }
                    ctx.refresh_failed = true;
                    verdict = decide(&self.policy, &seen, &ctx);
                }
                let backoff = if verdict
                    == (Verdict::RetrySame {
                        wait: RetryWait::Backoff,
                    }) {
                    let headers = match &dialed {
                        Dialed::Refused { headers, .. } => Some(headers),
                        _ => None,
                    };
                    scale(
                        self.st,
                        ciallopa_upstream::retry::delay_for(
                            u64::from(self.info.retries) + 1,
                            headers,
                        ),
                    )
                } else {
                    Duration::ZERO
                };
                let failed = match dialed {
                    Dialed::Connected { conn, status } => {
                        self.st.egress.ok();
                        let headers = T::headers(&conn);
                        crate::turn_state::learn(headers, &id);
                        self.st.router.report(
                            self.route,
                            &id,
                            &Outcome::Success {
                                quota: ciallopa_routing::parse_quota(headers),
                            },
                        );
                        crate::pool::observe_limit_headers(
                            self.st,
                            &id,
                            headers,
                            self.route.attempt_at,
                        );
                        // A WS upgrade may be the first live quota observation. No turn
                        // has been sent yet, so reselect before accepting this connection.
                        if status == StatusCode::SWITCHING_PROTOCOLS.as_u16()
                            && self.st.router.key_share_exhausted(self.route, &id)
                        {
                            if others_usable(self.st, &accounts, self.route, &id) {
                                self.route.exclude.push(id);
                            }
                            continue 'select;
                        }
                        self.record(&id, "http", |a| {
                            a.status = Some(status);
                            a.action = Next::Ok.into();
                        });
                        return Ok((Accepted::Connected(conn), id));
                    }
                    Dialed::Transport { code, cause } => {
                        tracing::warn!(account = %ciallopa_core::a(&id), error = %cause, code, "upstream transport error");
                        self.st.router.report(self.route, &id, &Outcome::Transport);
                        if self.policy.final_error == FinalError::Ranked {
                            last_net = Some(code);
                        }
                        self.info.transient = Some(errors::network(code));
                        self.record(&id, "transport", |a| {
                            a.code = Some(code.into());
                            a.body = Some(cause.chars().take(300).collect());
                            a.action = verdict.next(&seen).into();
                        });
                        Failed::Network(code, cause)
                    }
                    Dialed::BodyIncomplete {
                        status,
                        headers,
                        failure,
                    } => {
                        self.record(&id, "http", |a| {
                            a.status = Some(status);
                            a.code = Some(failure.code(false).into());
                            a.body = errors::body_snippet(&failure.prefix);
                            a.action = Next::Stop.into();
                        });
                        return Err(failure.response(status, &headers, false));
                    }
                    Dialed::UnsupportedEncoding {
                        status,
                        request_id,
                        message,
                    } => {
                        self.record(&id, "http", |a| {
                            a.status = Some(status);
                            a.code = Some(ErrorCode::UnsupportedResponseEncoding.as_str().into());
                            a.action = Next::Stop.into();
                        });
                        let mut response = errors::local(
                            StatusCode::BAD_GATEWAY,
                            errors::SRC_UPSTREAM,
                            ErrorCode::UnsupportedResponseEncoding.as_str(),
                            None,
                        );
                        if let Some(meta) = response.extensions_mut().get_mut::<errors::ErrMeta>() {
                            meta.upstream_status = Some(status);
                            meta.upstream_request_id = request_id;
                            meta.message = Some(message);
                        }
                        return Err(response);
                    }
                    Dialed::Refused {
                        status,
                        headers,
                        body,
                    } => {
                        let cooled = self.report(&id, status, &headers, &seen, others);
                        self.record(&id, "http", |a| {
                            a.status = Some(status);
                            a.action = Action {
                                cooled,
                                next: verdict.next(&seen),
                            };
                            if !matches!(seen, Seen::Refused(Refusal::Client)) {
                                a.code = Some(match &seen {
                                    Seen::Refused(Refusal::Overloaded { code }) => code.clone(),
                                    Seen::Refused(Refusal::EgressBlocked(block)) => {
                                        block.code.into()
                                    }
                                    _ => errors::upstream_code(status, &headers, &body),
                                });
                                a.body = errors::body_snippet(&body);
                            }
                        });
                        if let Seen::Refused(Refusal::EgressBlocked(block)) = &seen {
                            return Err(crate::egress::response(block, status, &headers));
                        }
                        if verdict == Verdict::Accept {
                            return Ok((
                                Accepted::Passthrough {
                                    status,
                                    headers,
                                    body,
                                },
                                id,
                            ));
                        }
                        let candidate = || {
                            let mut candidate = Candidate::new(status, &headers, body.clone());
                            let extensions = candidate.response.extensions_mut();
                            extensions.insert(errors::Origin(id.clone()));
                            if let Seen::Refused(Refusal::Overloaded { code }) = &seen {
                                candidate.rank = 4;
                                // Some overloads come as a 400.
                                extensions.insert(capacity_recovery(&headers));
                                if let Some(meta) = extensions.get_mut::<errors::ErrMeta>() {
                                    meta.code.clone_from(code);
                                }
                            }
                            candidate
                        };
                        match &seen {
                            Seen::Refused(Refusal::Overloaded { .. } | Refusal::Server { .. }) => {
                                self.info.transient = Some(candidate().response);
                            }
                            Seen::Refused(Refusal::Account(
                                Outcome::RateLimited { .. } | Outcome::ImageRateLimited { .. },
                            )) => {}
                            _ => self.info.unfit.push(id.clone()),
                        }
                        Failed::Response(candidate())
                    }
                };
                match verdict {
                    Verdict::Stop(final_error) => {
                        return Err(failed.respond(final_error, best, self.policy.final_error))
                    }
                    Verdict::Switch { jitter, transient } => {
                        // WS keeps the last account-level refusal; a 408/5xx switch is not one.
                        let server_error =
                            !matches!(seen, Seen::Refused(Refusal::Overloaded { .. }))
                                && matches!(&failed, Failed::Response(c)
                                if matches!(c.response.status().as_u16(), 408 | 500..=599));
                        let confirmed = matches!(
                            seen,
                            Seen::Refused(Refusal::Account(Outcome::ModelUnsupported { .. }))
                        );
                        if !(confirmed
                            || server_error && self.policy.final_error == FinalError::Latest)
                        {
                            failed.remember(&mut best, self.policy.final_error);
                        }
                        if transient {
                            self.info.retries += 1;
                        }
                        if confirmed && self.route.images {
                            self.info.model_unsupported_switches += 1;
                        } else if let Seen::Refused(Refusal::ModelUnsupported { retry_after }) =
                            &seen
                        {
                            self.info.model_unsupported_switches += 1;
                            if !self.route.model.is_empty() {
                                self.info
                                    .deferred_model_unsupported
                                    .push((id.clone(), *retry_after));
                            }
                        }
                        self.route.exclude.push(id.clone());
                        if jitter {
                            Tracker::wait(self.tracker.as_deref_mut(), switch_jitter(self.st))
                                .await;
                        }
                        continue 'select;
                    }
                    Verdict::RetrySame {
                        wait: RetryWait::Backoff,
                    } => {
                        self.info.retries += 1;
                        Tracker::wait(self.tracker.as_deref_mut(), backoff).await;
                        continue 'select;
                    }
                    Verdict::RetrySame {
                        wait: RetryWait::Overload(wait),
                    } => {
                        // WS keeps only responses that switched accounts as its last error.
                        if self.policy.final_error == FinalError::Ranked {
                            failed.remember(&mut best, self.policy.final_error);
                        }
                        self.info.overload_waited = true;
                        Tracker::wait(
                            self.tracker.as_deref_mut(),
                            crate::timing::scale(self.st, wait),
                        )
                        .await;
                    }
                    Verdict::Accept | Verdict::RefreshRetry => {
                        unreachable!("accepted/refreshed above")
                    }
                }
            }
        }
    }

    fn record(
        &mut self,
        id: &AccountId,
        kind: &'static str,
        update: impl FnOnce(&mut errors::Attempt),
    ) {
        if self.policy.record_attempts {
            let mut attempt = errors::attempt(id, kind);
            // HTTP records the response head before decoding either success or error bodies.
            if let Phase::ReadingError { request_id, .. } = &self.info.phase {
                attempt.upstream_request_id.clone_from(request_id);
            }
            update(&mut attempt);
            self.info.attempts.push(attempt);
        }
    }

    fn report(
        &self,
        id: &AccountId,
        status: u16,
        headers: &HeaderMap,
        seen: &Seen,
        others: bool,
    ) -> Option<Cooled> {
        let outcome = match seen {
            Seen::Refused(Refusal::Overloaded { .. }) => {
                overload_outcome(self.st, self.route, id, others, None)
            }
            Seen::Refused(Refusal::Unauthorized) => Outcome::AuthFailed,
            Seen::Refused(Refusal::Account(outcome)) => {
                log_account_error(id, outcome);
                self.st.router.report(self.route, id, outcome);
                return None;
            }
            Seen::Refused(Refusal::ModelUnsupported { .. }) => {
                // Deferred until another account succeeds so an invalid model name never cools accounts.
                return None;
            }
            Seen::Refused(Refusal::EgressBlocked(block)) => {
                self.st
                    .router
                    .report(self.route, id, &Outcome::EgressBlocked);
                self.st.egress.note(block, status, headers, id);
                return None;
            }
            Seen::Refused(Refusal::Server { retry_after }) => {
                let base = self.policy.server_cooldown.unwrap_or_else(|| {
                    Duration::from_secs(self.st.config.load().upstream_opts.transient_cooldown_secs)
                });
                let cooldown = (others && !base.is_zero()).then(|| retry_after.unwrap_or(base));
                Outcome::ServerError { status, cooldown }
            }
            Seen::Refused(Refusal::Client) => Outcome::ClientError { status },
            _ => unreachable!("only refusals are reported here"),
        };
        if !self.policy.record_attempts
            || !matches!(
                seen,
                Seen::Refused(Refusal::Overloaded { .. } | Refusal::Server { .. })
            )
        {
            self.st.router.report(self.route, id, &outcome);
            return None;
        }
        let cooled = report_cooling(self.st, self.route, id, &outcome);
        match seen {
            Seen::Refused(Refusal::Server { .. }) => cooled.map(|_| {
                let secs = self
                    .st
                    .router
                    .model_cooling_until(id, &self.route.model)
                    .and_then(|t| t.duration_since(SystemTime::now()).ok())
                    .map(|d| d.as_secs() + 1)
                    .unwrap_or(0);
                Cooled::Secs(secs)
            }),
            Seen::Refused(Refusal::Overloaded { .. }) => cooled,
            _ => None,
        }
    }
}

struct Candidate {
    rank: u8,
    response: Response,
}

impl Candidate {
    fn new(status: u16, headers: &HeaderMap, body: Bytes) -> Self {
        let rank = match status {
            429 if ciallopa_routing::is_usage_limit(&body) => 6,
            429 => 5,
            408 | 500..=599 => 4,
            401 | 402 => 3,
            403 => 2,
            _ => 1,
        };
        let recovery = match rank {
            // Only the reset in the body reaches every client: `clamp_retry_after` drops a long
            // `Retry-After`, and WS error frames carry no window headers.
            6 => Some(errors::Recovery {
                usage_limit: true,
                after: ciallopa_routing::parse_codex_retry_after(status, &body, SystemTime::now()),
            }),
            4 | 5 => Some(capacity_recovery(headers)),
            _ => None,
        };
        let meta = errors::meta_upstream(status, headers, &body);
        let mut response = buffered(status, headers, body);
        response.extensions_mut().insert(meta);
        if let Some(recovery) = recovery {
            response.extensions_mut().insert(recovery);
        }
        Self { rank, response }
    }
}

/// The wait advertised by an error that is not about quota, in either header clients read.
fn capacity_recovery(headers: &HeaderMap) -> errors::Recovery {
    let millis = || {
        let ms = headers.get("retry-after-ms")?.to_str().ok()?;
        Duration::try_from_secs_f64(ms.trim().parse::<f64>().ok()? / 1000.0).ok()
    };
    errors::Recovery {
        usage_limit: false,
        after: ciallopa_routing::quota::header_retry_after(headers, SystemTime::now())
            .or_else(millis),
    }
}

#[derive(Default)]
struct Best(Option<Candidate>);

impl Best {
    fn on_key_cap(self, last_net: Option<&'static str>) -> Response {
        self.or(|| last_net.map_or_else(errors::key_account_cap, errors::network))
    }

    fn offer(&mut self, candidate: Candidate, preference: FinalError) {
        if preference == FinalError::Latest
            || self.0.as_ref().is_none_or(|old| old.rank <= candidate.rank)
        {
            self.0 = Some(candidate);
        }
    }

    fn finish(self, candidate: Candidate, preference: FinalError) -> Response {
        match self.0 {
            Some(old) if preference == FinalError::Ranked && old.rank > candidate.rank => {
                old.response
            }
            _ => candidate.response,
        }
    }

    fn or(self, fallback: impl FnOnce() -> Response) -> Response {
        self.0.map(|c| c.response).unwrap_or_else(fallback)
    }
}

// Keeps a real final response available: no synthetic "unreachable" 502 fallback.
enum Failed {
    Response(Candidate),
    Network(&'static str, String),
}

impl Failed {
    fn remember(self, best: &mut Best, preference: FinalError) {
        if let Self::Response(candidate) = self {
            best.offer(candidate, preference);
        }
    }

    fn respond(self, final_error: Final, best: Best, preference: FinalError) -> Response {
        match self {
            Self::Response(candidate) if final_error == Final::Best => {
                best.finish(candidate, preference)
            }
            Self::Response(candidate) => candidate.response,
            Self::Network(code, _) if preference == FinalError::Ranked => {
                best.or(|| errors::network(code))
            }
            Self::Network(code, cause) => {
                let mut response = errors::network(code);
                // WS has no attempt chain. Keep the proxy timeout stage internal.
                if code == ErrorCode::ProxyTimeout.as_str() {
                    if let Some(meta) = response.extensions_mut().get_mut::<errors::ErrMeta>() {
                        meta.message = Some(cause);
                    }
                }
                response
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_limit_does_not_publish_even_a_full_codex_window() {
        let mut headers = HeaderMap::new();
        for (key, value) in [
            ("x-codex-active-limit", "image_gen"),
            ("x-codex-primary-used-percent", "100"),
            ("x-codex-primary-window-minutes", "10080"),
            ("x-codex-primary-reset-after-seconds", "3600"),
        ] {
            headers.insert(key, value.parse().expect("header"));
        }
        let dialed = Dialed::<()>::Refused {
            status: 429,
            headers: headers.clone(),
            body: Bytes::from_static(br#"{"error":{"type":"usage_limit_reached"}}"#),
        };
        let opts = Default::default();
        let image = classify(&dialed, &opts, true);
        assert_eq!(
            image,
            Seen::Refused(Refusal::Account(Outcome::ImageRateLimited {
                retry_after: None
            }))
        );
        assert!(refusal_quota(&image, &headers).is_none());
        let text = classify(&dialed, &opts, false);
        assert!(matches!(
            text,
            Seen::Refused(Refusal::Account(Outcome::RateLimited {
                quota: Some(_),
                ..
            }))
        ));
        assert!(refusal_quota(&text, &headers).is_none());
        assert!(refusal_quota(&Seen::Refused(Refusal::Unauthorized), &headers).is_some());
    }

    fn candidate(status: u16, code: &str) -> Candidate {
        Candidate::new(
            status,
            &HeaderMap::new(),
            Bytes::from(format!(r#"{{"error":{{"type":"{code}"}}}}"#)),
        )
    }

    #[test]
    fn key_cap_is_local_and_never_replaces_a_real_attempt_error() {
        let local = Best::default().on_key_cap(None);
        assert_eq!(local.status(), 429);
        let meta = local
            .extensions()
            .get::<errors::ErrMeta>()
            .expect("local error metadata");
        assert_eq!(meta.source, "local");
        assert_eq!(meta.code, "key_account_cap");
        assert_eq!(
            Best::default().on_key_cap(Some("header_timeout")).status(),
            504
        );
        for status in [404, 503] {
            let best = Best(Some(candidate(status, "upstream")));
            assert_eq!(best.on_key_cap(Some("header_timeout")).status(), status);
        }
    }

    #[test]
    fn final_error_preference_ranks_http_but_keeps_latest_ws_response() {
        for (first, first_code, second, expected_ranked) in [
            (429, "usage_limit_reached", 429, "usage_limit_reached"),
            (429, "rate_limit_exceeded", 503, "rate_limit_exceeded"),
            (503, "server_error", 401, "server_error"),
            (401, "unauthorized", 403, "unauthorized"),
            (402, "payment", 403, "payment"),
            (403, "forbidden", 404, "forbidden"),
            (401, "unauthorized", 402, "later"),
            (404, "not_found", 503, "later"),
            (408, "timeout", 503, "later"),
        ] {
            for preference in [FinalError::Ranked, FinalError::Latest] {
                let mut best = Best::default();
                best.offer(candidate(first, first_code), preference);
                let response = best.finish(candidate(second, "later"), preference);
                let meta = response
                    .extensions()
                    .get::<errors::ErrMeta>()
                    .expect("provenance");
                assert_eq!(
                    meta.code,
                    if preference == FinalError::Ranked {
                        expected_ranked
                    } else {
                        "later"
                    }
                );
            }
        }
        for preference in [FinalError::Ranked, FinalError::Latest] {
            let mut best = Best::default();
            best.offer(candidate(429, "usage_limit_reached"), preference);
            let response = Failed::Network("transport", String::new()).respond(
                Final::Network("transport"),
                best,
                preference,
            );
            assert_eq!(
                response.status(),
                if preference == FinalError::Ranked {
                    StatusCode::TOO_MANY_REQUESTS
                } else {
                    StatusCode::BAD_GATEWAY
                }
            );
        }
    }

    #[test]
    fn timeout_phase_preserves_only_observed_headers() {
        for (phase, account, status, request_id) in [
            (Phase::Selecting, None, None, None),
            (Phase::Holding, None, None, None),
            (
                Phase::Credentials {
                    account: "a".into(),
                },
                Some("a"),
                None,
                None,
            ),
            (
                Phase::Dialing {
                    account: "b".into(),
                },
                Some("b"),
                None,
                None,
            ),
            (
                Phase::ReadingError {
                    account: "c".into(),
                    status: 503,
                    request_id: Some("req-1".into()),
                },
                Some("c"),
                Some(503),
                Some("req-1"),
            ),
        ] {
            let mut attempts = errors::Attempts::default();
            let mut response = errors::local(
                StatusCode::GATEWAY_TIMEOUT,
                errors::SRC_NETWORK,
                "preparation_timeout",
                None,
            );
            phase.timeout(&mut attempts, &mut response);
            assert_eq!(attempts.list.last().map(|a| a.account.as_str()), account);
            if let Some(attempt) = attempts.list.last() {
                assert_eq!(attempt.status, status);
                assert_eq!(attempt.code.as_deref(), Some("preparation_timeout"));
                assert_eq!(attempt.action, Next::Stop.into());
            }
            let meta = response
                .extensions()
                .get::<errors::ErrMeta>()
                .expect("provenance");
            assert_eq!(meta.upstream_status, status);
            assert_eq!(meta.upstream_request_id.as_deref(), request_id);
        }
    }
}
