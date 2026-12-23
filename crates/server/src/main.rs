// jemalloc instead of the system allocator (musl in release builds): about half the CPU
// per request. One arena keeps peak and retained RSS close to musl's after large bodies;
// a background purge thread raised the peak in measurements, so pages decay on activity.
#[cfg(not(target_env = "msvc"))]
#[global_allocator]
static GLOBAL: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;
#[cfg(not(target_env = "msvc"))]
#[allow(non_upper_case_globals)]
#[unsafe(export_name = "_rjem_malloc_conf")]
pub static malloc_conf: &[u8] = b"narenas:1\0";
use ciallopa_core::{logging, Config};
use ciallopa_forward::AppState;
use clap::{Parser, Subcommand};
use std::path::PathBuf;
use std::sync::Arc;

mod systemd;

#[derive(Parser)]
#[command(
    name = "ciallopa",
    version,
    about = "Minimal Codex multi-account proxy"
)]
struct Cli {
    /// Config file (env `CIALLOPA_CONFIG`, legacy `CPA_LITE_CONFIG`; default `config.toml`).
    #[arg(short, long)]
    config: Option<PathBuf>,
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run the proxy (default).
    Serve,
    /// Write a new config file (the -c / CIALLOPA_CONFIG path, default ./config.toml) from the
    /// bundled example with a random API key, and print how to use it. Never overwrites.
    Init,
    /// Create the root management user (if unclaimed) or reset root's password, printing the new
    /// generated password once to stdout. Invalidates all existing root browser sessions.
    RootPassword {
        /// Username when creating root for the first time (must match root if it exists;
        /// default "root").
        #[arg(long)]
        username: Option<String>,
    },
    /// Add an account: device code (default), paste callback URL, PKCE on 127.0.0.1:1455, or import.
    Login {
        #[arg(long, value_parser = ["device", "paste", "pkce", "import"], default_value = "device")]
        method: String,
        /// For `--method import`: Codex CLI auth.json path.
        #[arg(long, default_value = "~/.codex/auth.json")]
        from: PathBuf,
    },
    /// Exit 0 when the local server answers GET /healthz with 200 (container health probes).
    Healthcheck,
    /// Read-only self-check: config, storage, egress/upstream and account tokens. Never writes,
    /// refreshes a token or calls a model. Exit 0 = no failure, 1 = a failure, 2 = a check
    /// could not run.
    Doctor {
        /// Machine-readable report (`schema_version` 1).
        #[arg(long)]
        json: bool,
        /// Show the evidence behind every check.
        #[arg(short, long)]
        verbose: bool,
        /// Also run `PRAGMA quick_check` on the usage database (reads the whole file).
        #[arg(long)]
        full: bool,
    },
}

/// `ciallopa root-password`: exit status.
async fn root_password(cfg: &Config, username: Option<&str>) -> i32 {
    let path = &cfg.ui.users_path;
    if ciallopa::host::euid() == Some(0) && ciallopa::host::service_user().is_some() {
        // A database created as root is unreadable for the service user.
        eprintln!(
            "error: running root-password as OS root would create or modify {} owned by root, where the {u} service cannot access it. Run it as the service user:\n  sudo -u {u} HOME=/var/lib/{u} ciallopa -c {} root-password",
            path.display(),
            ciallopa::host::DEB_CONFIG,
            u = ciallopa::host::SERVICE_USER,
        );
        return 1;
    }
    let store = match ciallopa::users::UserStore::open(path) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };
    let password = ciallopa::users::generate_password();
    let hash = ciallopa::users::hash_password(password.clone()).await;
    match store.root_password(username, &hash) {
        Ok(name) => {
            println!("Root user: {name}\nPassword:  {password}");
            eprintln!(
                "Existing root sessions are signed out. If the server is rate-limiting sign-ins for this user, that cooldown ends within 5 minutes or on a service restart."
            );
            0
        }
        Err(e) => {
            eprintln!("error: {e}");
            1
        }
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    ciallopa::host::restrict_umask();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let result = runtime.block_on(run());
    // A timed-out spawn_blocking flush is not cancelled. Do not wait forever for it
    // when dropping the runtime (the default runtime destructor would do so).
    runtime.shutdown_timeout(std::time::Duration::from_secs(2));
    result
}

async fn run() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();
    let env_cfg = ciallopa_core::config::env_var("CONFIG");
    let config_path = cli
        .config
        .clone()
        .or_else(|| env_cfg.as_ref().map(|(v, _)| PathBuf::from(v)))
        .unwrap_or_else(|| PathBuf::from("config.toml"));
    if matches!(cli.cmd, Some(Cmd::Init)) {
        match ciallopa::init::run(&config_path) {
            Ok(text) => {
                print!("{text}");
                return Ok(());
            }
            Err(e) => {
                eprintln!("error: {e}");
                std::process::exit(1);
            }
        }
    }
    // Runs before the config is loaded: a broken config is one of its findings.
    if let Some(Cmd::Doctor {
        json,
        verbose,
        full,
    }) = &cli.cmd
    {
        std::process::exit(ciallopa::doctor::run(&config_path, *json, *verbose, *full).await);
    }
    // Built-in defaults have no API key: running on them would answer 401 to everything, so a
    // config that cannot be opened is an error.
    let raw_config = match std::fs::read_to_string(&config_path) {
        Ok(raw) => raw,
        Err(e) => {
            eprintln!("error: cannot read {}: {e}", config_path.display());
            if e.kind() == std::io::ErrorKind::NotFound {
                eprintln!(
                    "Create a config with ciallopa -c {} init",
                    config_path.display()
                );
            }
            std::process::exit(1);
        }
    };
    let boot_config_hash = ciallopa::settings::text_hash(&raw_config);
    let cfg = match Config::parse(&raw_config) {
        Ok(c) => c,
        Err(e) => {
            eprintln!(
                "error: {}: {e}",
                ciallopa::host::shown(&absolute(&config_path))
            );
            std::process::exit(1);
        }
    };
    if let Some(Cmd::RootPassword { username }) = &cli.cmd {
        // Logging is not set up for this command: legacy settings are reported on stderr.
        for a in cfg.advisories() {
            eprintln!("warning: {a}");
        }
        std::process::exit(root_password(&cfg, username.as_deref()).await);
    }
    if matches!(cli.cmd, Some(Cmd::Healthcheck)) {
        let ok = ciallopa::healthcheck(cfg.listen, HEALTHCHECK_TIMEOUT).await;
        std::process::exit(if ok { 0 } else { 1 });
    }
    logging::init(&cfg.log.level);
    logging::set_redact_emails(cfg.log.redact_emails);
    if cli.config.is_none() && matches!(env_cfg, Some((_, true))) {
        tracing::warn!("CPA_LITE_CONFIG is deprecated; rename it to CIALLOPA_CONFIG");
    }
    if let Some(old) = ciallopa_core::config::legacy_dir_in_use() {
        tracing::warn!(dir = %old.display(), "~/.ciallopa not found; using legacy ~/.cpa-lite (move it to ~/.ciallopa)");
    }
    let serving = matches!(cli.cmd, None | Some(Cmd::Serve));
    if !serving {
        ciallopa::client_fp::restore_only(&cfg);
    }
    match cli.cmd.unwrap_or(Cmd::Serve) {
        Cmd::Login { method, from } => {
            use ciallopa_auth::login;
            let dir = cfg.auth_dir.clone();
            if ciallopa::host::euid() == Some(0) && ciallopa::host::service_user().is_some() {
                // Files written as root are unreadable for the service user: the account would
                // be saved where the service never sees it.
                eprintln!(
                    "error: login as root would save the account in {} owned by root, where the {} service cannot read it. Run it as the service user:\n  sudo -u {u} HOME=/var/lib/{u} ciallopa -c {} login",
                    dir.display(),
                    ciallopa::host::SERVICE_USER,
                    ciallopa::host::DEB_CONFIG,
                    u = ciallopa::host::SERVICE_USER,
                );
                std::process::exit(1);
            }
            println!("Accounts are saved to {}", ciallopa::host::shown(&dir));
            let oauth = ciallopa::oauth_client(&cfg)?;
            let id = match method.as_str() {
                "paste" => login::paste_callback(&oauth, &dir).await,
                "pkce" => login::pkce_localhost(&oauth, &dir).await,
                "import" => {
                    let from = match from.strip_prefix("~") {
                        Ok(rest) => std::env::var_os("HOME")
                            .map(PathBuf::from)
                            .unwrap_or_default()
                            .join(rest),
                        Err(_) => from,
                    };
                    login::import_codex_auth_json(&from, &dir).await
                }
                _ => login::device_code(&oauth, &dir).await,
            }?;
            println!("saved account {id} in {}", ciallopa::host::shown(&dir));
            return Ok(());
        }
        Cmd::Serve
        | Cmd::Healthcheck
        | Cmd::Init
        | Cmd::RootPassword { .. }
        | Cmd::Doctor { .. } => {}
    }
    if cfg.api_keys.is_empty() {
        tracing::warn!("api_keys is empty: every proxied request will get 401");
    }
    for a in cfg.advisories() {
        tracing::warn!("{a}");
    }
    // Exists from startup so the watcher picks up accounts added later (`ciallopa login`).
    if let Err(e) = ciallopa_auth::file::ensure_auth_dir(&cfg.auth_dir) {
        tracing::warn!(dir = %cfg.auth_dir.display(), error = %e, "cannot create auth_dir");
    }
    let credits_path = ciallopa_usage::credits::override_path(&cfg.usage.prices);
    match ciallopa_usage::credits::CreditTable::load(&credits_path) {
        Ok(c) if !c.is_empty() => {
            tracing::info!(
                path = %credits_path.display(),
                models = c.model_count(),
                aliases = c.alias_count(),
                "credit rate overrides loaded"
            );
            ciallopa_usage::credits::set_override(c);
        }
        Ok(_) => {}
        Err(e) => {
            tracing::warn!(path = %credits_path.display(), error = %e, "credit rate overrides ignored")
        }
    }
    let usage = if cfg.usage.enabled {
        match ciallopa_usage::Recorder::open_as(&cfg.usage, &cfg.instance_id) {
            Ok(r) => {
                tracing::info!(path = %cfg.usage.path.display(), instance = %cfg.instance_id, "usage log enabled");
                match ciallopa_usage::PriceTable::load(&cfg.usage.prices) {
                    Ok(p) if p.is_empty() => {
                        tracing::info!(path = %cfg.usage.prices.display(), "no price table yet; configure a local prices.toml")
                    }
                    Ok(p) => {
                        tracing::info!(path = %cfg.usage.prices.display(), models = p.models.len(), "price table loaded (notional cost)");
                        r.set_prices(p);
                    }
                    Err(e) => tracing::warn!(error = %e, "price table ignored"),
                }
                Some(r)
            }
            Err(e) => {
                // Never let the usage log stop the proxy.
                tracing::warn!(error = %e, "usage log disabled: open failed");
                None
            }
        }
    } else {
        None
    };
    let fingerprint = ciallopa::client_fp::install(&cfg, usage.clone());
    let oauth = ciallopa::oauth_client(&cfg)?;
    let oauth_pools = oauth.pools.clone();
    let router = Arc::new(ciallopa_routing::CpaRouter::new(cfg.routing.clone()));
    let affinity =
        ciallopa::affinity_store::Store::new(router.clone(), ciallopa::affinity_store::path(&cfg));
    let state = AppState {
        usage: usage.clone(),
        accounts: Arc::new(
            ciallopa_auth::FileAccountStore::open_with(cfg.auth_dir.clone(), oauth).await?,
        ),
        router: router.clone(),
        upstream: Arc::new(ciallopa_upstream::UpstreamClient::new(&cfg)?),
        config: Arc::new(cfg.into()),
        egress: Default::default(),
    };
    if let Some(rec) = &usage {
        let accounts = state.accounts.accounts();
        ciallopa::usage_api::migrate_legacy_accounts(rec, accounts.iter().map(|a| a.id.as_str()))?;
    }
    ciallopa::hydrate_cycle_shares(&state).await;
    let known: std::collections::HashSet<String> = state
        .accounts
        .list()
        .await
        .into_iter()
        .map(|a| a.id)
        .collect();
    if known.is_empty() {
        tracing::warn!(auth_dir = %state.config.load().auth_dir.display(), "no accounts yet: proxied requests fail until one is added with `ciallopa login` or on /ui/accounts");
    }
    let configured_listen = state.config.load().listen;
    let drain = state.upstream.drain.clone();
    let live_config = state.config.clone();
    // Live settings: file watch (debounced) + SIGHUP + admin API share one apply pipeline.
    let settings = ciallopa::settings::Settings::new_with_config_hash(
        state,
        Some(config_path),
        Some(boot_config_hash),
        oauth_pools,
    );
    if settings.running().ui.enabled {
        let users = settings.users.clone();
        let path = users.path().to_path_buf();
        let claimed = tokio::task::spawn_blocking(move || {
            ciallopa::users::warm_up();
            users.get().and_then(|u| u.has_root())
        })
        .await?;
        match claimed {
            Ok(true) => {}
            Ok(false) => {
                tracing::warn!(path = %path.display(), "management UI has no root user yet (users: unclaimed); open /ui or run `ciallopa root-password`")
            }
            Err(e) => {
                tracing::error!(path = %path.display(), error = %e, "users database unavailable: nobody can sign in to the management UI")
            }
        }
    }
    let background = ciallopa::spawn_background(settings.clone()).await;
    affinity.load(&|id| known.contains(id));
    let _affinity_writer = affinity.spawn();
    let _watcher = ciallopa::settings::spawn_watcher(settings.clone());
    ciallopa::settings::spawn_sighup(settings.clone());
    let app = ciallopa::build_router(settings);
    let (ln, activated) = match systemd::take_tcp_listener()? {
        Some(listener) => (listener, true),
        None => (
            tokio::net::TcpListener::bind(configured_listen).await?,
            false,
        ),
    };
    let listen = ln.local_addr()?;
    if activated {
        tracing::info!(fd = 3, %listen, "adopted systemd socket activation listener");
        if listen != configured_listen {
            tracing::warn!(%listen, %configured_listen, "systemd socket address differs from configured listen address");
        }
    }
    let warning_listen = if activated { listen } else { configured_listen };
    let container = ciallopa::host::in_container();
    if container && warning_listen.ip().is_loopback() {
        tracing::warn!(listen = %warning_listen, "listening on loopback inside a container: unreachable through published ports; set listen = \"0.0.0.0:8317\"");
    } else if !container && !warning_listen.ip().is_loopback() {
        tracing::warn!(listen = %warning_listen, "binding non-loopback; expected to sit behind Caddy");
    }
    // Streamed responses are many small writes; Nagle would hold each behind the
    // client's delayed ACK (about 40 ms per chunk on a kept-alive connection).
    use axum::serve::ListenerExt;
    let ln = ln.tap_io(|tcp| {
        if let Err(err) = tcp.set_nodelay(true) {
            tracing::debug!(%err, "TCP_NODELAY not set");
        }
    });
    tracing::info!(%listen, "ciallopa listening");
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    // Forwarded bodies and upgraded WS sessions share a drain. The HTTP server alone
    // cannot wait for detached upgrades, nor bound a client that stops reading.
    let mut shutdown = {
        let drain = drain.clone();
        use tokio::signal::unix::{signal, SignalKind};
        let mut term = signal(SignalKind::terminate())?;
        let mut interrupt = signal(SignalKind::interrupt())?;
        tokio::spawn(async move {
            tokio::select! {
                _ = term.recv() => {}
                _ = interrupt.recv() => {}
            }
            drain.start();
            let bound = std::time::Duration::from_secs(
                live_config
                    .load()
                    .shutdown_drain_secs
                    .min(DRAIN_MAX.as_secs()),
            );
            let close_deadline = tokio::time::Instant::now() + bound + CLOSE_GRACE;
            tracing::info!(
                inflight = drain.inflight(),
                ws_connections = drain.active(),
                drain_secs = bound.as_secs(),
                "shutting down; draining forwarded requests"
            );
            // Say what a long stop is waiting for (the listener is already closed).
            let progress = {
                let drain = drain.clone();
                tokio::spawn(async move {
                    let started = tokio::time::Instant::now();
                    let mut tick =
                        tokio::time::interval_at(started + DRAIN_PROGRESS, DRAIN_PROGRESS);
                    loop {
                        tick.tick().await;
                        tracing::info!(
                            elapsed_secs = started.elapsed().as_secs(),
                            inflight = drain.inflight(),
                            ws_connections = drain.active(),
                            "still draining"
                        );
                    }
                })
            };
            let _ = stop_tx.send(());
            let second_signal = async {
                tokio::select! {
                    _ = term.recv() => {}
                    _ = interrupt.recv() => {}
                }
            };
            tokio::select! {
                _ = second_signal => {
                    tracing::warn!("second shutdown signal; cancelling remaining requests");
                    drain.force();
                    // A second signal during forced close must not restart its grace.
                    let left = close_deadline.saturating_duration_since(tokio::time::Instant::now());
                    drain.wait_idle(CLOSE_GRACE.min(left)).await;
                }
                cut = drain.shutdown(bound, CLOSE_GRACE) => {
                    if cut > 0 {
                        tracing::warn!(inflight = drain.inflight(), ws_connections = drain.active(), "drain bound reached; remaining requests cancelled");
                    }
                }
            }
            progress.abort();
        })
    };
    use std::future::IntoFuture;
    let server = axum::serve(ln, app)
        .with_graceful_shutdown(async {
            let _ = stop_rx.await;
        })
        .into_future();
    tokio::pin!(server);
    let result = tokio::select! {
        result = &mut server => {
            if drain.phase() == ciallopa_upstream::drain::Phase::Running {
                // Listener failure: no signal task will arrive to finish detached work.
                drain.force();
                shutdown.abort();
                drain.wait_idle(CLOSE_GRACE).await;
            } else {
                let _ = shutdown.await;
            }
            result
        }
        _ = &mut shutdown => Ok(()),
    };
    background.stop();
    let flush = tokio::task::spawn_blocking(move || {
        affinity.flush();
        fingerprint.flush();
        background.flush();
        if let Some(u) = usage {
            u.shutdown();
        }
    });
    match tokio::time::timeout(FLUSH_BOUND, flush).await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => {
            tracing::warn!(error = %e, "shutdown flush failed; recent records may be missing")
        }
        Err(_) => tracing::warn!("shutdown flush timed out; recent records may be missing"),
    }
    result?;
    Ok(())
}

/// Upper bound of `shutdown_drain_secs`. The default 5 + 3 (close) + 5 (flush) + 2 (runtime)
/// stays below the packaged 20 s stop grace; a longer drain needs a longer external timeout.
const DRAIN_MAX: std::time::Duration = std::time::Duration::from_secs(60);
/// Interval of the "still draining" log while a stop waits for running responses.
const DRAIN_PROGRESS: std::time::Duration = std::time::Duration::from_secs(10);
const FLUSH_BOUND: std::time::Duration = std::time::Duration::from_secs(5);
fn absolute(p: &std::path::Path) -> PathBuf {
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|d| d.join(p))
            .unwrap_or_else(|_| p.to_path_buf())
    }
}

/// Whole-probe bound for `ciallopa healthcheck` (connect + request + status line).
const HEALTHCHECK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);
/// Time for the forced 1001 closes to be written.
const CLOSE_GRACE: std::time::Duration = std::time::Duration::from_secs(3);
