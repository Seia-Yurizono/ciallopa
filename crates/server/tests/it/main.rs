//! All server integration tests in one binary (one link step instead of one per file).
#![allow(clippy::unwrap_used)]
mod accounts_api;
mod affinity_restart;
mod auto_reset;
mod codex_protocol_updates;
mod compaction_concurrency;
mod cooling;
mod doctor;
mod fingerprint;
mod forward;
mod forward_policy;
mod http;
mod model_unsupported_failover;
mod models_catalog;
mod reset_credits;
mod runtime_api;
mod settings;
mod shutdown;
mod support;
mod systemd;
mod usage_api;
mod user_auth_allowlist;
mod ws_model_cooldown;
mod ws_quota_full;
mod ws_turn_switch;
