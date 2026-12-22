use crate::classify::WindowKind;
use crate::filter::LabelNames;
use crate::{UsageError, SEQ_BITS};
use rusqlite::Connection;
use serde::Serialize;

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Estimate {
    /// `ok`, `insufficient_data` (Δ% below threshold), `window_reset` (reset time passed),
    /// `no_window`.
    pub status: &'static str,
    pub delta_pct: Option<f64>,
    pub sample_from_ms: Option<i64>,
    pub sample_to_ms: Option<i64>,
    pub requests: Option<i64>,
    /// Δ%-weighted Theil–Sen capacity in included-usage credits. None = show nothing.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub capacity_credits: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remaining_credits: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub credits_used: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub external_credits: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_credits: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub capacity_lo: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub capacity_hi: Option<f64>,
    /// Capacity (or, in `capacity_api_lo`, only its lower bound) at this cycle's average $/credit.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub capacity_api_usd: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub capacity_api_lo: Option<f64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub coverage_gap: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub confidence: Option<&'static str>,
    /// API list price of the included (额度) requests only; 点数-funded ones are in over_api_usd.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_cost_usd: Option<f64>,
    /// Purchased credits (点数) spent in this window after it was full.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub over_credits: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub over_api_usd: Option<f64>,
}

/// Purchased credits (点数) as last reported upstream (like Codex `/status` "Credits").
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct CreditState {
    pub has_credits: bool,
    pub unlimited: bool,
    pub balance: Option<f64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub overage_limit_reached: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub spend_control_reached: bool,
}
impl CreditState {
    fn from_row(flags: Option<i64>, balance: Option<f64>) -> Option<Self> {
        let f = flags?;
        Some(Self {
            has_credits: f & crate::CR_HAS != 0,
            unlimited: f & crate::CR_UNLIMITED != 0,
            balance,
            overage_limit_reached: f & crate::CR_OVERAGE_REACHED != 0,
            spend_control_reached: f & crate::CR_SPEND_CONTROL != 0,
        })
    }
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct WindowQuota {
    pub used_pct: Option<f64>,
    pub resets_at: Option<i64>,
    pub window_minutes: Option<i64>,
    pub estimate: Estimate,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct AccountQuota {
    pub account: String,
    pub plan: Option<String>,
    pub observed_at_ms: i64,
    /// Instance that made the latest observation.
    pub observed_by: Option<String>,
    pub primary: WindowQuota,
    pub secondary: WindowQuota,
    /// None when the upstream never reported purchased credits for this account.
    pub credits: Option<CreditState>,
}

pub(crate) fn empty_estimate(status: &'static str) -> Estimate {
    Estimate {
        status,
        delta_pct: None,
        sample_from_ms: None,
        sample_to_ms: None,
        requests: None,
        capacity_credits: None,
        remaining_credits: None,
        credits_used: None,
        external_credits: None,
        total_credits: None,
        capacity_lo: None,
        capacity_hi: None,
        capacity_api_usd: None,
        capacity_api_lo: None,
        coverage_gap: false,
        confidence: None,
        api_cost_usd: None,
        over_credits: None,
        over_api_usd: None,
    }
}

/// Latest snapshot + capacity estimate per account (see docs/USAGE.md "Quota").
pub(crate) fn quota(
    c: &Connection,
    cache: &mut crate::cycles::Read,
    now_ms: i64,
) -> Result<Vec<AccountQuota>, UsageError> {
    let mut names = LabelNames::new(c);
    let mut st = c.prepare(
        "SELECT q.id,q.account,q.instance,q.plan,q.p_pct,q.p_reset,q.p_win,q.s_pct,q.s_reset,q.s_win,\
         q.cr_flags,q.cr_balance \
         FROM quota_obs q WHERE q.id IN (SELECT (SELECT max(id) FROM quota_obs WHERE account = t.account) FROM (SELECT DISTINCT account FROM quota_obs) t)",
    )?;
    type Latest = (
        i64,
        i64,
        Option<i64>,
        Option<i64>,
        [Option<f64>; 2],
        [Option<i64>; 2],
        [Option<i64>; 2],
        Option<CreditState>,
    );
    let latest: Vec<Latest> = st
        .query_map([], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                [r.get(4)?, r.get(7)?],
                [r.get(5)?, r.get(8)?],
                [r.get(6)?, r.get(9)?],
                CreditState::from_row(r.get(10)?, r.get(11)?),
            ))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let mut out = vec![];
    for (id, account, inst, plan, pcts, resets, wins, credits) in latest {
        names.load([Some(account), inst, plan])?;
        let data = cache.load(
            c,
            account,
            std::array::from_fn(|i| pcts[i].map(|_| resets[i])),
        )?;
        let win = |which: WindowKind| {
            let i = which.index();
            let (used, reset, minutes) = (pcts[i], resets[i], wins[i]);
            let estimate = match (used, reset) {
                (None, _) => empty_estimate("no_window"),
                (Some(_), Some(r)) if r * 1000 <= now_ms => empty_estimate("window_reset"),
                (Some(_), _) => {
                    let external = cache.external(names.get(&account), minutes, reset);
                    estimate(&data[i], external.as_ref())
                }
            };
            WindowQuota {
                used_pct: used,
                resets_at: reset,
                window_minutes: minutes,
                estimate,
            }
        };
        out.push(AccountQuota {
            account: names.get(&account).cloned().unwrap_or_default(),
            plan: plan.and_then(|p| names.get(&p).cloned()),
            observed_at_ms: id >> SEQ_BITS,
            observed_by: inst.and_then(|p| names.get(&p).cloned()),
            primary: win(WindowKind::Primary),
            secondary: win(WindowKind::Secondary),
            credits,
        });
    }
    out.sort_by(|a, b| a.account.cmp(&b.account));
    Ok(out)
}

/// Converts the credit capacity, or its lower bound when that is all there is, to API list price.
pub(crate) fn price_capacity(e: &mut Estimate, usd_per_credit: f64) {
    match (e.capacity_credits, e.capacity_lo) {
        (Some(cap), _) => e.capacity_api_usd = Some(cap * usd_per_credit),
        (None, Some(lo)) => e.capacity_api_lo = Some(lo * usd_per_credit),
        (None, None) => {}
    }
}

pub(crate) fn estimate(
    data: &crate::cycles::CycleData,
    external: Option<&ciallopa_core::ExternalCredits>,
) -> Estimate {
    let mut e = empty_estimate("insufficient_data");
    let (Some(&(first, first_pct)), Some(&(last, used))) = (data.obs.first(), data.obs.last())
    else {
        return e;
    };
    let delta = used - first_pct;
    e.delta_pct = Some(delta);
    e.sample_from_ms = Some(first >> SEQ_BITS);
    e.sample_to_ms = Some(last >> SEQ_BITS);
    e.requests = Some(data.sampled());
    let cap = data.open_capacity(external);
    e.capacity_credits = cap.capacity;
    e.credits_used = Some(cap.credits_used);
    e.external_credits = external.map(ciallopa_core::ExternalCredits::total);
    e.total_credits = e.external_credits.map(|extra| cap.credits_used + extra);
    e.capacity_lo = cap.lo;
    e.capacity_hi = cap.hi;
    if let Some(rate) = data.usd_per_credit() {
        price_capacity(&mut e, rate);
    }
    e.coverage_gap = cap.coverage_gap;
    e.confidence = Some(cap.confidence.as_str());
    e.api_cost_usd = data.api_cost();
    e.over_credits = data.over_credits();
    e.over_api_usd = data.over_api_cost();
    e.remaining_credits = cap.remaining;
    if cap.capacity.is_some() {
        e.status = "ok"
    }
    e
}
