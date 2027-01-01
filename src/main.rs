mod bazel_remote;
/// Pure rendering of a failed build's stderr into a diagnosable error. Split
/// out of `build_monitor` so the Linux-only merge gate can test it.
mod build_diagnostics;
mod build_monitor;
mod build_profile;
mod build_sizing;
mod build_submissions;
mod cache_key;
mod cache_telemetry;
// Phase 3b (self-hosted CI runners): probes WSL-based GitHub Actions
// runner services via `wsl -e systemctl ...` every 30s. Stores status
// on SupervisorState for fleet heartbeat consumption and auto-restarts
// crashed services (rate-limited to 3/hour).
mod ci_runner_lifecycle;
mod ci_runner_probe;
mod config;
mod coord_client;
mod dev_action;
mod diagnostics;
mod error;
mod evaluation;
mod expo;
mod external_volume;
mod footprint;
// Row 2 Phase 1 (fleet topology): detects CPU/RAM/disk and POSTs
// `max_concurrent_builds` to coord on startup. See
// `plans/2026-05-14-fleet-topology-and-build-pool-design.md` §3.2.
mod fleet;
mod fs_atomic;
mod git_provenance;
mod health_cache;
mod log_capture;
mod loopback;
mod origin_guard;
mod otel;
mod pii_scrub;
mod process;
/// Pure build-provenance classification, `include!`d by `build.rs` so the
/// stamping rules and the reading rules are one source.
mod provenance_stamp;
mod reapi;
// §A2 of plan `2026-08-02-fleet-resource-telemetry-and-ci-allocation`:
// publishes the footprint snapshot's memory/commit/swap/disk/build-pool fields
// to coord as a `lane='host'` resource sample, on the footprint timer.
mod resource_sample;
mod restart_readiness;
mod routes;
/// S3-backend degrade guard for the supervisor's own in-process cargo spawns
/// (`plans/2026-08-04-landed-infra-fixes-not-in-effect-on-this-machine.md`
/// Phase 1.3).
mod sccache_guard;
mod sdk_features;
/// The supervisor's own build commit, stamped by `build.rs` and surfaced on
/// `/health` (same plan, Phase 2.3).
mod self_provenance;
mod server;
mod settings;
/// Test-only: classifies a source file the codemod extracted as test code for
/// the source-scanning guards (plan 2026-10-01-oversized-source-files-owe-a-decomposition).
#[cfg(test)]
mod source_scan;
mod spawn_worktree;
mod state;
#[cfg(test)]
mod test_clock;
#[cfg(test)]
mod test_env;
#[cfg(test)]
mod test_ports;
mod trace_propagation;
mod velocity;
mod velocity_improvement;
mod velocity_layer;
mod velocity_tests;
#[cfg(windows)]
mod webview;
mod wsl_util;

use clap::Parser;
use std::sync::Arc;
use tracing::{error, info, warn};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

use config::{CliArgs, SupervisorConfig};
use log_capture::{LogLevel, LogSource};
use state::SupervisorState;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // Parse args early so we can resolve dev_logs path for velocity layer
    let args = CliArgs::parse();

    // Resolve dev_logs directory (sibling to project dir's grandparent)
    let dev_logs_dir = args
        .project_dir
        .parent()
        .and_then(|p| p.parent())
        .unwrap_or(&args.project_dir)
        .join(".dev-logs");
    let _ = std::fs::create_dir_all(&dev_logs_dir);

    // Clear previous velocity JSONL on startup
    velocity_layer::clear_velocity_jsonl(&dev_logs_dir);

    // Initialize tracing with velocity layer for HTTP span capture +
    // Row 9 Phase 5 OpenTelemetry export. The OTel guard must outlive
    // the subscriber so the batched span exporter flushes on shutdown;
    // we capture it into a let-binding below `init` and drop it at
    // program exit.
    let env_filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| "qontinui_supervisor=info,tower_http=info".into());
    let fmt_layer = tracing_subscriber::fmt::layer();
    let velocity = velocity_layer::VelocityLayer::new(dev_logs_dir);
    let (_otel_guard, otel_tracer) = otel::init_otel("qontinui-supervisor");
    let otel_layer = otel_tracer.map(|t| tracing_opentelemetry::layer().with_tracer(t));

    tracing_subscriber::registry()
        .with(env_filter)
        .with(otel_layer)
        .with(fmt_layer)
        .with(velocity)
        .init();

    // Route EVERY panic through tracing (in addition to the default stderr
    // hook), so a panic in a detached `tokio::spawn` build task — whose
    // `JoinError` nobody observes — is never silent in supervisor.log. The
    // build-pipeline silent-wedge regression (a panic in the Windows spawn
    // path unwinding the inline/detached build task, leaving the slot idle
    // with no log and no timeout) is invisible without this. Chains the
    // previous hook so the standard panic message + backtrace still print.
    {
        let default_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let location = info
                .location()
                .map(|l| format!("{}:{}", l.file(), l.line()))
                .unwrap_or_else(|| "<unknown>".to_string());
            let payload = info
                .payload()
                .downcast_ref::<&str>()
                .map(|s| s.to_string())
                .or_else(|| info.payload().downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "<non-string panic payload>".to_string());
            error!(
                target: "qontinui_supervisor::panic",
                "PANIC at {location}: {payload}"
            );
            default_hook(info);
        }));
    }

    // The commit is the only part of this line that distinguishes two builds:
    // the crate version is hardcoded and has never changed. Same value as
    // `/health` `supervisor.built_from_sha`, except that the log form glues on
    // the `-dirty` marker for human reading.
    info!(
        "Starting qontinui-supervisor v{} (built from {})",
        env!("CARGO_PKG_VERSION"),
        self_provenance::describe()
    );
    info!("Project dir: {:?}", args.project_dir);
    info!("Watchdog: {}", args.watchdog);
    info!("Auto-start: {}", args.auto_start || args.watchdog);
    info!("Auto-debug: {}", args.auto_debug);
    if let Some(ref expo_dir) = args.expo_dir {
        info!("Expo dir: {:?}", expo_dir);
    }

    // Validate project dir
    if !args.project_dir.exists() {
        error!("Project directory does not exist: {:?}", args.project_dir);
        std::process::exit(1);
    }

    let mut config = SupervisorConfig::from_args(args);

    // The one announcement of the primary's build profile (plan
    // 2026-10-19-primary-runner-is-a-debug-build-and-nothing-shows-it):
    // `release-checked (default)` or `dev (opt-in via <source>)`. A debug
    // opt-in also WARNs its cost, and an ignored env value WARNs too.
    info!("{}", config.primary_build_profile.announce_line());
    if let Some(warning) = config.primary_build_profile.opt_in_warning() {
        warn!("{}", warning);
    }
    if let Some(raw) = &config.primary_build_profile.ignored_env_value {
        warn!(
            "{}={:?} is not a build profile (accepted: dev, release-checked) and was IGNORED; \
             the primary uses the release-checked default",
            build_profile::PRIMARY_BUILD_PROFILE_ENV,
            raw
        );
    }

    // Build pool sizing (plan 2026-10-02-cargo-jobs-…): say what was derived,
    // and name slot dirs a smaller pool no longer walks — they still hold disk.
    {
        let pool = &config.build_pool;
        info!(
            "Build pool: {} slot(s) (source {:?}), CARGO_BUILD_JOBS per slot {} ({:?})",
            pool.pool_size, pool.source, pool.jobs.per_slot, pool.jobs.source
        );
        let beyond = build_sizing::slot_dirs_beyond_pool(
            &config.runner_npm_dir().join("target-pool"),
            pool.pool_size,
        );
        if !beyond.is_empty() {
            warn!(
                "Build pool is {} slot(s) but {} slot target dir(s) beyond it remain on disk \
                 and are no longer walked by the footprint or reclaimed by slot cleanup: {:?}. \
                 Delete them to reclaim the space, or raise QONTINUI_SUPERVISOR_BUILD_POOL_SIZE \
                 to use them.",
                pool.pool_size,
                beyond.len(),
                beyond
            );
        }
    }

    // Load persistent settings to check for saved runner configs
    {
        // Per-instance settings path (namespaced under
        // dev_logs_dir/instances/<instance-key>/) — NOT the flat path. This is
        // what isolates each supervisor instance's runner registry; see
        // `settings::settings_path`. Also performs the one-shot legacy
        // migration for the default instance.
        let settings_path = settings::settings_path(&config);
        let saved = settings::load_settings(&settings_path);
        if !saved.runners.is_empty() {
            info!(
                "Loaded {} runner configs from settings",
                saved.runners.len()
            );
            config.runners = saved.runners;
            // Ensure there's always a primary
            if !config.runners.iter().any(|r| r.kind().is_primary()) {
                warn!("No primary runner in saved settings, adding default");
                config
                    .runners
                    .insert(0, crate::config::RunnerConfig::default_primary());
            }
        }
    }

    let port = config.port;
    // `--auto-start` (which `--watchdog` implies) requests that the supervisor
    // boot-start the PRIMARY runner once. Consumed below, after the orphan scan
    // has had a chance to adopt a surviving primary. Lost in c415c5f (an
    // `let _auto_start = ...` underscore-silenced the field); restored here.
    let auto_start = config.auto_start;

    let supervisor_state = SupervisorState::new(config);

    // Attach persistent log file writer for supervisor-wide logs (if configured).
    // Done before Arc-wrapping so any startup emits are captured. Per-runner
    // log files are attached inside SupervisorState::new / ManagedRunner::new.
    if let Some(ref path) = supervisor_state.config.log_file {
        if let Some(writer) = log_capture::open_append_log(path) {
            supervisor_state.logs.set_file_writer(Some(writer));
            info!("Supervisor log file: {}", path.display());
        } else {
            warn!(
                "Supervisor log file could not be opened at {} — continuing without persistent logging",
                path.display()
            );
        }
    }

    let state = Arc::new(supervisor_state);

    // Drain any messages captured during synchronous SupervisorState::new
    // construction (e.g. JobObject creation success/failure) into the
    // dashboard log stream. Done after Arc-wrapping so the messages flow
    // through the same persistent file writer attached above.
    state.flush_pending_startup_logs().await;

    // Where the temp-runner ledger lives. Said at startup because it decides
    // what the reconcile sweep may kill: a supervisor resolving the SAME ledger
    // as another one would treat that one's temp runners as its own. (The
    // hermetic SIGTERM boot test reads this line to prove its ledger is under
    // its tempdir.)
    match process::temp_runner_ledger::ledger_path(&state.config.ambient_user_dirs) {
        Some(path) => info!("Temp-runner ledger: {}", path.display()),
        None => warn!(
            "Temp-runner ledger: UNRESOLVED (no per-user data dir) — the reconcile sweep will \
             kill nothing"
        ),
    }

    // Linux spawn isolation preflight, once at startup, so `/health`
    // `runner_isolation` answers before the first user-owned spawn (each such
    // spawn re-probes and refreshes it). Off Linux it records "not Linux"
    // without running anything.
    {
        let state_for_probe = state.clone();
        tokio::spawn(async move {
            let probe = process::systemd_scope::probe_systemd().await;
            let msg = match &probe {
                // Off Linux there is no cgroup to share; say what does hold
                // instead (the same wording `/health` serves).
                _ if !cfg!(target_os = "linux") => format!(
                    "Runner isolation: {}",
                    process::systemd_scope::summarize_isolation(false, Some(&probe), &[]).reason
                ),
                process::systemd_scope::SystemdProbe::Available { systemd_run } => format!(
                    "Runner isolation: user-owned runners will be spawned into their own \
                     transient systemd scope (via {})",
                    systemd_run.display()
                ),
                process::systemd_scope::SystemdProbe::Unavailable(why) => format!(
                    "Runner isolation: none — {why}. User-owned runners this supervisor spawns \
                     share its cgroup"
                ),
            };
            info!("{}", msg);
            state_for_probe
                .logs
                .emit(LogSource::Supervisor, LogLevel::Info, msg)
                .await;
            // A user-owned spawn re-probes and records its own result. If one
            // already has, that answer is newer than this startup probe, so
            // it is kept rather than overwritten by an older reading.
            process::systemd_scope::record_startup_probe(
                &mut *state_for_probe.runner_isolation_probe.write().await,
                probe,
            );
        });
    }

    // Visibility for the debug-endpoints gate. When enabled, log loudly so
    // an operator tailing the supervisor log can see that
    // `/control/dev/*` are accepting requests; when disabled (the default),
    // no log line is emitted to keep startup quiet for normal users.
    if state.debug_endpoints_enabled {
        let msg = format!(
            "Debug endpoints ENABLED ({}=1) — POST /control/dev/* are admitted on this supervisor. \
             This must NEVER be set in shared / multi-tenant deployments.",
            state::DEBUG_ENDPOINTS_ENV
        );
        warn!("{}", msg);
        state
            .logs
            .emit(LogSource::Supervisor, LogLevel::Warn, msg)
            .await;
    }

    // Load persistent settings and apply to state
    {
        let path = settings::settings_path(&state.config);
        let saved = settings::load_settings(&path);
        let mut ai = state.ai.write().await;
        if let Some(provider) = saved.ai_provider {
            ai.provider = provider;
        }
        if let Some(model) = saved.ai_model {
            ai.model = model;
        }
        if let Some(auto_debug) = saved.auto_debug_enabled {
            ai.auto_debug_enabled = auto_debug;
        }
        info!(
            "Loaded settings: provider={}, model={}, auto_debug={}",
            ai.provider, ai.model, ai.auto_debug_enabled
        );
    }

    // Log startup
    state
        .logs
        .emit(
            LogSource::Supervisor,
            LogLevel::Info,
            format!("Supervisor starting on port {}", port),
        )
        .await;

    // Report an inherited Claude Code child-session marker. The supervisor is
    // where the marker enters the fleet, so surfacing it here names the origin;
    // `process::claude_env` strips it from every process the supervisor spawns.
    if process::claude_env::warn_if_child_session_marker_inherited() {
        state
            .logs
            .emit(
                LogSource::Supervisor,
                LogLevel::Warn,
                format!(
                    "Supervisor inherited {} from its launching session — it is stripped from \
                     every process the supervisor spawns, but this process is mislabelled as a \
                     nested session.",
                    process::claude_env::CLAUDE_CHILD_SESSION_ENV
                ),
            )
            .await;
    }

    // Spawn health cache refresher (caches expensive port checks every 2s)
    let _health_cache_handle = health_cache::spawn_health_cache_refresher(state.clone());

    // Row 2 Phase 1: publish this supervisor's MachineBudget (role=build,
    // max_concurrent_builds derived from CPU + RAM per §3.2) to coord on
    // startup. Fire-and-forget — supervisor never blocks on coord
    // availability. See `fleet.rs::publish_on_startup`.
    let coord_access = state.config.ambient_coord.clone();
    tokio::spawn(async move {
        fleet::publish_on_startup(&coord_access).await;
    });

    // Phase 3b: CI runner health probe loop. Probes WSL-based GitHub
    // Actions runner services every 30s. Stores aggregate status on
    // SupervisorState for fleet heartbeat consumption. Auto-restarts
    // crashed services (rate-limited to 3/hour). Fire-and-forget —
    // probe failures are swallowed; the loop never panics.
    {
        let state_clone = state.clone();
        tokio::spawn(async move {
            ci_runner_probe::ci_runner_probe_loop(state_clone).await;
        });
    }

    // Layer 3 of the orphan-runner safety net: scan for `qontinui-runner.exe`
    // processes left over from a prior supervisor instance and either adopt
    // them back into the registry (if a registered runner config claims their
    // port) or kill them so the next build can replace the slot binary.
    //
    // Awaited (not spawned) so it serializes with the rest of startup — no
    // prewarm or build can begin while orphans still hold slot binaries.
    process::orphan_scan::scan_orphans_at_startup(&state).await;

    // Clean up any orphaned temp runner processes from previous sessions
    // and detect already-running user runners for health tracking.
    //
    // The supervisor does NOT auto-start any runners UNLESS `--auto-start`
    // (or `--watchdog`, which implies it) was passed — an explicit operator
    // request. When that flag is set, the boot-start task spawned below starts
    // the PRIMARY once (and only the primary); named/temp/external runners stay
    // user-managed in every case.
    {
        let state_clone = state.clone();
        tokio::spawn(async move {
            process::manager::cleanup_orphaned_runners(&state_clone).await;
        });
    }

    // `--auto-start` / `--watchdog`: boot-start the PRIMARY runner once.
    //
    // The orphan scan above (awaited) may have already adopted a surviving
    // primary back into the registry with `running = true`; in that case the
    // decision function returns None and we leave it alone. We give the HTTP
    // server + state a few seconds to settle first, mirroring the historical
    // behavior where the boot start showed up ~4s after "Supervisor starting".
    //
    // Auto-start funnels through `start_managed_runner` exactly like an operator
    // `POST /runners/primary/start`, so the #65 provenance start gate applies:
    // if it refuses (e.g. a foreign slot binary), the error is logged as a
    // WARN and boot continues — it never crashes startup. Like that door it is a
    // `spawn` dev-action trial, requested by `boot_start`. This is one-shot: only
    // the crash watchdog, under `--watchdog`, restarts a primary that crashes later.
    if auto_start {
        let state_for_autostart = state.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(3)).await;
            let decision = {
                let runners = state_for_autostart.runners.read().await;
                let primary = runners.values().find(|r| r.config.kind().is_primary());
                match primary {
                    Some(p) => {
                        let running = p.runner.read().await.running;
                        primary_to_boot_start(true, Some((p.config.id.as_str(), running)))
                    }
                    None => primary_to_boot_start(true, None),
                }
            };
            match decision {
                None => {
                    info!(
                        "auto-start: primary already running (or no primary registered) — nothing to boot-start"
                    );
                }
                Some(primary_id) => {
                    info!("auto-start: boot-starting primary runner '{}'", primary_id);
                    match process::manager::boot_start_runner(&state_for_autostart, &primary_id)
                        .await
                    {
                        Ok(()) => {
                            info!("auto-start: primary runner '{}' started", primary_id);
                            state_for_autostart
                                .logs
                                .emit(
                                    LogSource::Supervisor,
                                    LogLevel::Info,
                                    format!("Auto-started primary runner '{}' at boot", primary_id),
                                )
                                .await;
                        }
                        Err(e) => {
                            warn!(
                                "auto-start: failed to boot-start primary runner '{}': {} \
                                 (supervisor stays healthy; start the primary manually via \
                                 POST /runners/{}/start)",
                                primary_id, e, primary_id
                            );
                            state_for_autostart
                                .logs
                                .emit(
                                    LogSource::Supervisor,
                                    LogLevel::Warn,
                                    format!(
                                        "Auto-start of primary runner '{}' failed: {}",
                                        primary_id, e
                                    ),
                                )
                                .await;
                        }
                    }
                }
            }
        });
    }

    // Observability: if a primary is registered/managed but crash-restart is
    // NOT globally armed (supervisor launched without `--watchdog`, or the
    // `QONTINUI_SUPERVISOR_NO_CRASH_RESTART=1` kill-switch is set), the primary
    // will NOT be auto-restarted on a crash. Observe-only supervision is a
    // legitimate mode, so we neither auto-arm nor refuse to boot — we just make
    // the posture LOUD instead of silent. Root cause of the 2026-07-20
    // incident: a crashed primary sat dead ~7 min while `/health` reported
    // `watchdog.enabled: true` and the global arm was off, with nothing
    // persisted. This fires regardless of how the supervisor was launched so
    // the `restart-supervisor.ps1` `-Watchdog` default can't be the only guard.
    if !process::manager::crash_restart_globally_armed(&state.config) {
        let has_primary = {
            let runners = state.runners.read().await;
            runners.values().any(|r| r.config.kind().is_primary())
        };
        if has_primary {
            let msg = "crash-restart DISARMED (started without --watchdog): a primary is \
                       managed but will NOT auto-restart on crash — relaunch with --watchdog \
                       to arm."
                .to_string();
            warn!("{}", msg);
            state
                .logs
                .emit(LogSource::Supervisor, LogLevel::Warn, msg)
                .await;
        }
    }

    // Twin of the crash-arm posture warning above, for the SERVING arm. A
    // wedged primary that will not be auto-restarted is the exact condition
    // this fleet spent 12 hours to 5 days in, three times, with nothing said —
    // so the disarmed posture is loud at boot rather than discoverable only by
    // a session that happens to probe :9875.
    if !process::manager::serving_restart_globally_armed(&state.config) {
        let has_primary = {
            let runners = state.runners.read().await;
            runners.values().any(|r| r.config.kind().is_primary())
        };
        if has_primary {
            let msg = "serving-restart DISARMED: a primary is managed but a WEDGED runner                        (port held, HTTP API silent) will NOT be auto-restarted — relaunch with                        --watchdog, and unset QONTINUI_SUPERVISOR_NO_SERVING_RESTART, to arm."
                .to_string();
            warn!("{}", msg);
            state
                .logs
                .emit(LogSource::Supervisor, LogLevel::Warn, msg)
                .await;
        }
    }

    // Background reaper: periodically purge stale/crashed test runners so they
    // don't exhaust the port range (9877-9899). Runs every 5 minutes.
    {
        let state_clone = state.clone();
        tokio::spawn(async move {
            process::manager::reap_stale_test_runners(state_clone).await;
        });
    }

    // Background reaper: periodically clear build slots that have been "busy"
    // for longer than max_build_age_secs (default 15 minutes). This catches
    // slots leaked by crashed cargo builds or supervisor panics where the
    // SlotGuard RAII type didn't run its Drop. Without this, the pool fills
    // with phantom "building" entries that block spawn-test indefinitely.
    {
        let state_clone = state.clone();
        tokio::spawn(async move {
            reap_stuck_build_slots(state_clone).await;
        });
    }

    // Also periodically sweep stale test-runner placeholders. `spawn-test`
    // reserves a placeholder before the build finishes; when the build fails
    // or the user aborts the supervisor mid-spawn, the placeholder never
    // reaches `running = true` and lingers in the registry, consuming a port
    // slot. The same `purge_stale_test_runners_core` helper that backs
    // `POST /runners/purge-stale` is called here on a 5-minute cadence so the
    // registry drains without operator intervention.
    {
        let state_clone = state.clone();
        tokio::spawn(async move {
            reap_stale_test_runners(state_clone).await;
        });
    }

    // Build and start HTTP server (with SO_REUSEADDR to handle lingering sockets)
    let router = server::build_router(state.clone());
    // The same constant every URL the supervisor builds for itself or a runner
    // names (`loopback::loopback_base`), so the address a client dials is the
    // one this listener binds.
    let bind_addr = std::net::SocketAddr::from((loopback::LOOPBACK_IP, port));
    let listener = {
        let mut attempts = 0;
        loop {
            let socket = socket2::Socket::new(
                socket2::Domain::IPV4,
                socket2::Type::STREAM,
                Some(socket2::Protocol::TCP),
            )?;
            socket.set_reuse_address(true)?;
            socket.set_nonblocking(true)?;
            match socket.bind(&bind_addr.into()) {
                Ok(()) => {
                    socket.listen(1024)?;
                    let std_listener: std::net::TcpListener = socket.into();
                    break tokio::net::TcpListener::from_std(std_listener)?;
                }
                Err(e) if attempts < 30 => {
                    drop(socket);
                    attempts += 1;
                    if attempts == 1 || attempts % 5 == 0 {
                        warn!(
                            "Port {} busy ({}), retrying in 2s ({}/30)...",
                            port, e, attempts
                        );
                    }
                    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                }
                Err(e) => return Err(e.into()),
            }
        }
    };
    info!("Supervisor listening on {}", loopback::loopback_base(port));

    // Spawn the ambient dashboard WebView2 window (item B of the post-3J UI
    // Bridge improvements plan). Runs on its own dedicated OS thread so it
    // can own the Win32 message pump without fighting the tokio runtime.
    // The webview loads the supervisor's own React SPA, which then
    // auto-registers with supervisor-bridge/* via CommandRelayListener —
    // making `supervisor-bridge/health` report `responsive: true` without
    // requiring a human-opened browser tab.
    //
    // Deliberately spawned AFTER the listener bind above so the initial page
    // load hits a live HTTP server instead of a connection-refused error
    // that some WebView2 versions latch onto permanently.
    #[cfg(windows)]
    {
        if state.config.no_webview {
            info!("Ambient dashboard webview disabled (--no-webview / QONTINUI_SUPERVISOR_NO_WEBVIEW)");
        } else {
            webview::spawn_webview_thread(format!("{}/", loopback::loopback_base(port)));
        }
    }

    // Pre-warm build slots in the background so the first real build per slot
    // benefits from warm incremental artifacts. Best-effort and time-boxed.
    {
        let state_for_prewarm = state.clone();
        tokio::spawn(async move {
            build_monitor::prewarm_build_slots(state_for_prewarm).await;
        });
    }

    // One-shot startup sweep of stale `.spawn-*` scratch worktree containers
    // (deferred #64 Phase 4). Non-blocking — spawned as its own task so a slow
    // `git worktree remove` of a GB-scale checkout never delays serving. It
    // runs concurrently with whatever the supervisor does next, so it is handed
    // the container locks: a spawn-test or primary rebuild that has already
    // taken its container's lock keeps that container, and one that arrives
    // while the sweep removes it waits for the removal and then materializes
    // a fresh one. Best-effort: the pruner logs + swallows every failure
    // internally.
    {
        let state_for_prune = state.clone();
        tokio::spawn(async move {
            let report = state_for_prune.sweep_spawn_worktrees(None).await;
            if !report.removed.is_empty() || !report.failed.is_empty() {
                state_for_prune
                    .logs
                    .emit(
                        LogSource::Supervisor,
                        LogLevel::Info,
                        format!(
                            "startup spawn-worktree prune: removed {} stale scratch worktree(s), kept {}, {} failed",
                            report.removed.len(),
                            report.kept.len(),
                            report.failed.len()
                        ),
                    )
                    .await;
            }
        });
    }

    // Background footprint refresh (plan
    // 2026-06-05-supervisor-build-artifact-footprint, Phase 1). Walks the
    // GB-scale `target-pool/slot-*` + `.spawn-*` trees off the hot path and
    // publishes a cached snapshot on `state.footprint`, consumed by
    // `GET /builds` and the pre-permit disk guard. An immediate first refresh
    // populates the cache at boot; thereafter on a timer (default 15 min,
    // override `QONTINUI_SUPERVISOR_FOOTPRINT_REFRESH_SECS`).
    //
    // The same tick publishes the snapshot to coord as a `lane='host'`,
    // `source='supervisor'` resource sample (plan
    // `2026-08-02-fleet-resource-telemetry-and-ci-allocation` §A2). Deliberately
    // NOT a second timer: the sample is a projection of this snapshot, so a
    // separate cadence could only publish numbers that disagree with
    // `GET /builds`. The publish is best-effort and awaited inside the same
    // task — it cannot fail the refresh, and a coord outage never reaches the
    // build lane.
    {
        let state_for_footprint = state.clone();
        tokio::spawn(async move {
            let interval_secs = std::env::var("QONTINUI_SUPERVISOR_FOOTPRINT_REFRESH_SECS")
                .ok()
                .and_then(|s| s.trim().parse::<u64>().ok())
                .filter(|n| *n >= 1)
                .unwrap_or(900);
            let mut ticker = tokio::time::interval(std::time::Duration::from_secs(interval_secs));
            loop {
                ticker.tick().await;
                let snapshot = state_for_footprint.refresh_footprint().await;
                resource_sample::publish(&state_for_footprint.config.ambient_coord, &snapshot)
                    .await;
            }
        });
    }

    // origin/main drift for the LKG sha, on its own timer.
    //
    // This USED to be computed inline by `GET /builds`, and computing it runs
    // `git fetch origin` — a network call. Measured 2026-08-10: `/builds` took
    // 4.07s–27.12s across 12 samples while `/health` answered in 0.0–0.1s and
    // the disk queue sat at 0, so the cost was the per-request fetch, not disk
    // or memory. A read endpoint must not do network I/O.
    //
    // Deliberately a SEPARATE ticker from the footprint refresh above, at a
    // much shorter interval: drift is cheap (one fetch + three local probes)
    // and wants to be current, while the footprint walk is GB-scale and wants
    // to be rare. Sharing one ticker would force the wrong cadence on one of
    // them. Override with QONTINUI_SUPERVISOR_ORIGIN_DRIFT_REFRESH_SECS.
    {
        let state_for_drift = state.clone();
        tokio::spawn(async move {
            let interval_secs = std::env::var("QONTINUI_SUPERVISOR_ORIGIN_DRIFT_REFRESH_SECS")
                .ok()
                .and_then(|s| s.trim().parse::<u64>().ok())
                .filter(|n| *n >= 1)
                .unwrap_or(120);
            let mut ticker = tokio::time::interval(std::time::Duration::from_secs(interval_secs));
            loop {
                ticker.tick().await;
                let _ = state_for_drift.refresh_origin_drift().await;
            }
        });
    }

    // Serve with graceful shutdown (no global timeout — eval benchmarks can run for hours)
    let serve_future =
        axum::serve(listener, router).with_graceful_shutdown(shutdown_signal(state.clone()));

    serve_future.await?;

    info!("Supervisor shutting down");

    // Hard-exit safety net: arm a watchdog that force-exits the process if
    // post-shutdown cleanup hangs for more than `HARD_EXIT_DEADLINE_SECS`
    // seconds. We *should* exit cleanly via the natural return from `main`,
    // but if some background task (a stuck `child.wait()`, an OS-level
    // blocking IO inside spawn_blocking, etc.) keeps the runtime alive past
    // its useful lifetime, this guarantees the process actually goes away.
    //
    // ON WINDOWS the supervisor's ephemeral children are covered by the
    // kill-on-job-close JobObject (`state.ephemeral_job`); temp runners die
    // when *this* process dies, regardless of whether we stopped them
    // gracefully first, so a hard exit here cannot leak them. User-owned
    // runners (primary, named, external) are deliberately NOT in the job and
    // keep running across this exit; the next supervisor's orphan scan adopts
    // them back.
    //
    // OFF WINDOWS that job is a no-op stub and the kernel reaps nothing. The
    // temp runners were already stopped at SIGNAL time, by
    // `process::shutdown_sweep::sweep_temp_runners_at_shutdown` inside
    // `shutdown_signal` — there, not here, because an in-flight long-poll can
    // hold the serve future open past the drain deadline, so this code may
    // never run. A temp runner that sweep's bound cut off is reaped by the
    // supervisor's systemd unit (when `supervisor-verbs.sh` launched it in one)
    // or by the next supervisor's ledger-gated reconcile sweep. User-owned
    // runners on Linux survive by leaving the supervisor's cgroup at spawn
    // (`process::systemd_scope`); there is no orphan scan off Windows.
    const HARD_EXIT_DEADLINE_SECS: u64 = 3;
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_secs(HARD_EXIT_DEADLINE_SECS)).await;
        eprintln!(
            "qontinui-supervisor: post-shutdown cleanup exceeded {HARD_EXIT_DEADLINE_SECS}s, \
             forcing exit"
        );
        std::process::exit(0);
    });

    // Stop Expo on shutdown. Bounded internally to a 5s timeout, but we
    // also wrap it in our own 2s ceiling to keep the total post-shutdown
    // window inside the hard-exit deadline above. Expo is *not* covered by
    // the runner JobObject (it's a Node process spawned outside the job),
    // so we still try to stop it politely — but if it doesn't react in
    // time, the hard-exit watchdog will reap it via process death.
    let expo_running = state.expo.read().await.running;
    if expo_running {
        info!("Stopping Expo before exit...");
        let _ =
            tokio::time::timeout(std::time::Duration::from_secs(2), expo::stop_expo(&state)).await;
    }

    // NOTE: We deliberately do NOT sweep temp runners here, on either
    // platform.
    //
    // - Windows: the Win32 `RunnerJob` (held in `state.ephemeral_job`) has
    //   `KILL_ON_JOB_CLOSE` set, so every supervisor-spawned *temp* runner is
    //   terminated by the kernel the instant the last handle to the Job closes
    //   — which happens when `state` drops at the end of `main`. (Temps are the
    //   only runners assigned to the job; see
    //   `process::job::should_assign_to_ephemeral_job`.) The previous
    //   temp-runner stop sweep here (the since-deleted `stop_all_temp_runners`)
    //   was the dominant source of `POST /supervisor/shutdown` latency: it
    //   iterated every temp runner with a 5s graceful-stop poll plus a 5s
    //   port-free wait, easily 30+ seconds wall-clock with several runners
    //   attached. The JobObject makes it redundant.
    // - Off Windows: there is no such job, so `shutdown_signal` already ran a
    //   bounded (~2.5 s: ≤500 ms read, then 2 s kill) concurrent sweep at
    //   SIGNAL time — before this point is reached, and even when it never is.

    Ok(())
}

/// Margin added to the configured build backstop when the reaper decides a
/// slot is stuck. The reaper is a backstop for LEAKED slots (a slot marked
/// busy with no build behind it); cargo's own watchdogs should always fire
/// first on a real long-running build. The margin gives cargo room to finish
/// even if it's slightly over its own budget (e.g. a slow link step).
const REAPER_MARGIN_SECS: i64 = 600;

/// Compute the threshold at which the reaper considers a slot stuck.
///
/// Anchored to `build_absolute_timeout_secs()` — the LAST budget a cargo build
/// can hit — so the reaper can never clear a slot out from under a build that
/// is still progressing. Anchoring it to the no-progress budget instead would
/// reintroduce exactly the wall-clock kill that budget exists to remove.
fn max_build_age_secs() -> i64 {
    config::build_absolute_timeout_secs() as i64 + REAPER_MARGIN_SECS
}

/// Decide which runner id (if any) the boot-start path should start.
///
/// Pure so the boot wiring in `main` (which is otherwise hard to unit-test)
/// has a testable seam. The caller passes the resolved primary as
/// `Some((id, running))` or `None` when no primary is registered.
///
/// Returns `Some(id)` only when auto-start was requested AND a primary exists
/// AND it is not already running (the orphan scan may have adopted it back).
fn primary_to_boot_start(auto_start: bool, primary: Option<(&str, bool)>) -> Option<String> {
    if !auto_start {
        return None;
    }
    match primary {
        Some((id, running)) if !running => Some(id.to_string()),
        _ => None,
    }
}

/// Periodically scan build slots and clear any that have been "busy" for
/// longer than [`max_build_age_secs`]. Runs every 2 minutes. This catches
/// leaked slots from crashed cargo builds or supervisor panics where the
/// `SlotGuard` RAII type didn't execute its `Drop`.
///
/// Pre-2026-05-01 the threshold was a hard-coded 15 minutes, which was
/// shorter than the configured cargo build timeout (30 min default). On a
/// cold-cache Tauri build the reaper would kill cargo before cargo's own
/// timeout fired, leaving the slot's history without a record. The reaper
/// is now strictly above `build_absolute_timeout_secs()` — the last budget a
/// cargo build can hit — so cargo always gets to finish (or fail) on its own
/// first, and a build that is still making progress is never reaped.
async fn reap_stuck_build_slots(state: state::SharedState) {
    let mut interval = tokio::time::interval(std::time::Duration::from_secs(120));
    interval.tick().await; // skip the immediate first tick

    loop {
        interval.tick().await;
        let now = chrono::Utc::now();
        let max_age = max_build_age_secs();

        // The primary's build dir too: a stuck primary build holds a pool
        // permit just like a stuck slot build.
        for slot in state
            .build_pool
            .slots
            .iter()
            .chain(std::iter::once(&state.build_pool.primary_slot))
        {
            if let Ok(mut busy) = slot.busy.try_write() {
                if let Some(ref info) = *busy {
                    let elapsed = (now - info.started_at).num_seconds().max(0);
                    if elapsed > max_age {
                        warn!(
                            "Build slot {} stuck for {}s (max {}s) — auto-clearing. \
                             requester_id={:?}, rebuild_kind={}",
                            slot.id, elapsed, max_age, info.requester_id, info.rebuild_kind
                        );
                        state
                            .logs
                            .emit(
                                log_capture::LogSource::Supervisor,
                                log_capture::LogLevel::Warn,
                                format!(
                                    "Auto-cleared stuck build slot {} after {}s (limit {}s)",
                                    slot.id, elapsed, max_age
                                ),
                            )
                            .await;
                        *busy = None;
                    }
                }
            }
        }
    }
}

/// Interval at which the stale-test-runner sweeper runs. 5 minutes is a
/// balance between responsiveness (port slots aren't tied up long) and cost
/// (the sweep walks the registry + probes ports).
const STALE_TEST_RUNNER_SWEEP_SECS: u64 = 5 * 60;

/// Periodically run `purge_stale_test_runners_core` to drain placeholders
/// left behind by failed or interrupted `spawn-test` calls. Best-effort —
/// errors are swallowed; the next tick retries.
///
/// **Liveness only — do NOT add a max-age bound here.** This is one of two
/// stale-temp sweeps; the other is `process::manager::reap_stale_test_runners`,
/// and that one owns the temp-runner max-age bound
/// (`config::temp_runner_max_age`). Two reasons the split is deliberate: the
/// core has no `created_at` input and no kill ladder for a *live* process, and
/// it also backs the operator-facing `POST /runners/purge-stale`, whose
/// contract is "remove runners whose processes are no longer alive". A second
/// age rule here would let the two loops disagree about when a healthy runner
/// dies. See the doc comment on `manager::reap_stale_test_runners`.
async fn reap_stale_test_runners(state: state::SharedState) {
    let mut interval =
        tokio::time::interval(std::time::Duration::from_secs(STALE_TEST_RUNNER_SWEEP_SECS));
    interval.tick().await; // skip immediate first tick

    loop {
        interval.tick().await;
        // `respect_active_builds=true`: cold cargo builds can run longer than
        // this 5-minute sweep cadence; if a build is in flight, leave its
        // placeholder alone so the spawn-test handler can promote it.
        let purged =
            crate::routes::runners::purge_stale_test_runners_core(&state, true, None).await;
        if !purged.is_empty() {
            info!(
                "reap_stale_test_runners: swept {} stale placeholder(s): {:?}",
                purged.len(),
                purged
                    .iter()
                    .map(|(id, _, port)| format!("{} ({})", id, port))
                    .collect::<Vec<_>>()
            );
            state
                .logs
                .emit(
                    log_capture::LogSource::Supervisor,
                    log_capture::LogLevel::Info,
                    format!(
                        "Periodic sweep purged {} stale test-runner placeholder(s)",
                        purged.len()
                    ),
                )
                .await;
        }
    }
}

async fn shutdown_signal(state: Arc<SupervisorState>) {
    let ctrl_c = async {
        tokio::signal::ctrl_c()
            .await
            .expect("Failed to install Ctrl+C handler");
    };
    // Allow an HTTP-initiated shutdown by racing the ctrl_c future against a
    // broadcast receiver on `shutdown_tx`. `POST /supervisor/shutdown` sends to
    // this channel so scripted callers can trigger a graceful drain instead of
    // resorting to `Stop-Process -Force` (which kills mid-request and leaves
    // in-flight `spawn-test` callers with an empty response body).
    let mut shutdown_rx = state.shutdown_tx.subscribe();
    let http_trigger = async {
        let _ = shutdown_rx.recv().await;
    };

    // SIGTERM — what `kill <pid>` and `systemctl stop` send. Without this arm
    // the supervisor died on the default disposition: no `Received shutdown
    // signal` line, no bounded drain, no temp-runner sweep. A handler that
    // cannot be installed leaves the arm pending (and says so) rather than
    // firing a shutdown.
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut sigterm) => {
                sigterm.recv().await;
            }
            Err(e) => {
                warn!("Failed to install the SIGTERM handler ({e}); SIGTERM will not drain");
                std::future::pending::<()>().await;
            }
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    let reason = tokio::select! {
        _ = ctrl_c => "ctrl_c",
        _ = terminate => "sigterm",
        _ = http_trigger => "http_endpoint",
    };
    info!("Received shutdown signal ({})", reason);
    state
        .logs
        .emit(
            LogSource::Supervisor,
            LogLevel::Info,
            format!("Shutdown signal received ({})", reason),
        )
        .await;

    // Notify all WS/SSE clients to close cleanly (prevents zombie sockets).
    // `signal_shutdown` flips the latched bool *and* broadcasts: handlers
    // that subscribe after this point still observe shutdown (broadcast
    // does not replay), and existing subscribers get the wake-up event.
    // Idempotent — safe even when the HTTP endpoint already called this
    // (the latched bool is monotonic and the broadcast is best-effort).
    state.signal_shutdown();

    // Off Windows nothing in the OS reaps temp runners when this process
    // exits (the runner job is a no-op stub), so stop them NOW, at signal
    // time: the drain deadline armed below force-exits in 10 s, and an
    // in-flight long-poll keeps the serve future — and so every post-serve
    // step — from ever running. Bounded (~2.5 s: ≤500 ms read, then 2 s kill)
    // and concurrent; temp runners only (`should_assign_to_ephemeral_job`),
    // never a user-owned runner.
    #[cfg(not(windows))]
    process::shutdown_sweep::sweep_temp_runners_at_shutdown(
        &state,
        process::shutdown_sweep::SHUTDOWN_SWEEP_BOUND,
    )
    .await;

    // Bounded drain. THIS is armed at signal time, not after the serve future
    // resolves — the watchdog further down in `main` is armed only once
    // `serve_future.await` has already returned, which is useless against the
    // failure it looks like it covers: axum's graceful shutdown waits for
    // in-flight CONNECTIONS, and the synchronous `POST /runners/spawn-test`
    // holds one open for the entire cargo build (20-50 minutes on a cold
    // `rebuild: true`).
    //
    // Unbounded, that produced the observed split brain: the listener socket is
    // dropped the instant this signal fires, so the REPLACEMENT supervisor
    // binds 9875 and starts answering with an empty registry ("Runner not
    // found") while the OLD process stays alive for the rest of the build —
    // still compiling, still holding the caller's connection, addressable by
    // nobody. The caller's `curl` then reported `HTTP=000` when that zombie was
    // finally force-killed.
    //
    // Bounding it converts that into a clean handoff: in-flight long-polls get
    // a real answer (see `routes::runners::spawn_test`'s shutdown arm), and
    // whatever has not drained inside the deadline dies with the process.
    //
    // What that exit does to an in-flight cargo build is PLATFORM-SPECIFIC:
    // - Windows: `GuardedCommand` wraps every build tree in a
    //   `KILL_ON_JOB_CLOSE` job, so process exit is precisely the thing that
    //   terminates it. Staying alive is what orphaned the build; exiting is
    //   what cleans it up.
    // - Unix: `GuardedCommand` uses `ProcessGroup::leader().wrap(KillOnDrop)`,
    //   and `std::process::exit` runs no destructors, so `KillOnDrop` does NOT
    //   fire and the build's process group OUTLIVES the supervisor. It is
    //   reaped only by the supervisor's systemd unit (`KillMode=mixed`) when
    //   `supervisor-verbs.sh` launched it in one; a fallback launch with no
    //   systemd unit leaks it.
    const SHUTDOWN_DRAIN_DEADLINE_SECS: u64 = 10;
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_secs(SHUTDOWN_DRAIN_DEADLINE_SECS)).await;
        eprintln!(
            "qontinui-supervisor: connection drain exceeded {SHUTDOWN_DRAIN_DEADLINE_SECS}s after \
             the shutdown signal, forcing exit (on Windows in-flight builds are reaped with the \
             process; on Unix only the supervisor's systemd unit reaps them)"
        );
        std::process::exit(0);
    });

    // Give clients a moment to receive the shutdown message and close
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
}

#[cfg(test)]
mod tests {
    use super::primary_to_boot_start;

    #[test]
    fn no_auto_start_never_boot_starts() {
        // Even with a stopped primary, auto_start=false => None.
        assert_eq!(primary_to_boot_start(false, Some(("primary", false))), None);
        assert_eq!(primary_to_boot_start(false, None), None);
    }

    /// Post-2026-07-28 steady state: the primary is NOT in the kill-on-exit
    /// JobObject, so it survives supervisor exit and the startup orphan scan
    /// adopts it back as `running`. Boot-start must be a no-op for it — a
    /// second start would fight the live process for port 9876. The decision
    /// keys off `running`, never off the id, which is why an
    /// arbitrarily-named primary behaves identically.
    #[test]
    fn auto_start_with_running_primary_is_noop() {
        // Orphan adoption already brought it back => leave it alone.
        assert_eq!(primary_to_boot_start(true, Some(("primary", true))), None);
        assert_eq!(
            primary_to_boot_start(true, Some(("some-other-primary-id", true))),
            None
        );
    }

    #[test]
    fn auto_start_with_stopped_primary_returns_id() {
        assert_eq!(
            primary_to_boot_start(true, Some(("primary", false))),
            Some("primary".to_string())
        );
    }

    #[test]
    fn auto_start_with_no_primary_is_noop() {
        assert_eq!(primary_to_boot_start(true, None), None);
    }

    /// Source guard: the connection-drain deadline must be armed inside
    /// `shutdown_signal`, i.e. when the shutdown is SIGNALLED — not after
    /// `serve_future.await` has already returned.
    ///
    /// The post-serve `HARD_EXIT_DEADLINE_SECS` watchdog further down reads like
    /// it covers a hung shutdown, but it is armed only once the serve future
    /// resolves, and the serve future is precisely what hangs: axum's graceful
    /// shutdown waits for in-flight CONNECTIONS, and the synchronous
    /// `POST /runners/spawn-test` holds one open for an entire cargo build
    /// (20-50 minutes cold). Unbounded, that produced the reported split brain —
    /// the listener socket is released the instant the signal fires, so a
    /// replacement supervisor binds the port and answers from an empty registry
    /// ("Runner not found") while the OLD process stays alive for the rest of
    /// the build, still compiling, addressable by nobody. On Windows exiting is
    /// also what REAPS that build: `GuardedCommand` wraps every build tree in a
    /// `KILL_ON_JOB_CLOSE` job, so staying alive is what orphaned it. On Unix
    /// it is not — `std::process::exit` runs no destructors, so the build's
    /// `KillOnDrop` process group outlives the supervisor, and only the
    /// supervisor's systemd unit reaps it.
    ///
    /// It also pins plan `2026-11-04-linux-dev-supervisor-…` Phase 1: the
    /// signal set includes SIGTERM (`SignalKind::terminate`), and the
    /// off-Windows temp-runner sweep runs inside this function, after the
    /// shutdown is latched and BEFORE the drain deadline is armed — the
    /// post-serve path it would otherwise live in is skipped whenever a
    /// long-poll holds the serve future open.
    ///
    /// A source assertion because the alternative is a test that waits out a
    /// real deadline and calls `std::process::exit` in the test harness.
    #[test]
    fn drain_deadline_is_armed_when_the_shutdown_is_signalled() {
        let this_file = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("src")
                .join("main.rs"),
        )
        .expect("this source file must be readable")
        .replace("\r\n", "\n");

        // Bounded to shutdown_signal's own body (brace matching), so neither
        // the needles nor their order can be satisfied by a later function.
        let body = crate::source_scan::fn_body(&this_file, "async fn shutdown_signal(")
            .expect("shutdown_signal must exist — did it get renamed?");

        assert!(
            body.contains("SHUTDOWN_DRAIN_DEADLINE_SECS"),
            "shutdown_signal no longer arms a bounded connection drain. Without it, a shutdown \
             during an in-flight synchronous spawn-test leaves a zombie supervisor compiling for \
             up to 50 minutes AFTER its replacement has taken over the port — the caller gets \
             HTTP=000 and the build is orphaned. Body scanned:\n{body}"
        );
        assert!(
            body.contains("std::process::exit(0)"),
            "the drain deadline in shutdown_signal must actually force the process to exit — an \
             unenforced deadline is the same unbounded wait with a comment attached."
        );

        // Ordering: the deadline must be armed AFTER the shutdown is latched
        // (so it only ever runs on a real shutdown) and inside this function
        // (so it starts at signal time, not at serve-future resolution).
        let latch = body
            .find("state.signal_shutdown()")
            .expect("shutdown_signal must latch the shutdown");
        let deadline = body
            .find("SHUTDOWN_DRAIN_DEADLINE_SECS")
            .expect("checked above");
        assert!(
            latch < deadline,
            "the drain deadline must be armed after `signal_shutdown()`, not before it"
        );

        assert!(
            body.contains("SignalKind::terminate()"),
            "shutdown_signal no longer selects on SIGTERM. `kill <pid>` and `systemctl stop` then \
             kill the supervisor on the default disposition — no drain, no sweep, no log line."
        );
        assert!(
            body.contains("_ = terminate => \"sigterm\""),
            "the SIGTERM arm must be in the select and name its reason `sigterm`, so the \
             `Received shutdown signal (sigterm)` line says what stopped the supervisor"
        );
        let sweep = body
            .find("sweep_temp_runners_at_shutdown(")
            .expect("shutdown_signal must run the off-Windows temp-runner sweep at signal time");
        assert!(
            latch < sweep && sweep < deadline,
            "the temp-runner sweep must run after `signal_shutdown()` and before the drain \
             deadline is armed (latch {latch}, sweep {sweep}, deadline {deadline})"
        );
        assert!(
            body.contains(
                "sweep_temp_runners_at_shutdown(\n        &state,\n        \
                 process::shutdown_sweep::SHUTDOWN_SWEEP_BOUND,"
            ),
            "the sweep runs with its named kill bound, not an ad-hoc one"
        );
    }
}
