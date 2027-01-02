# Qontinui Supervisor

Rust-based build server and fleet dashboard for qontinui-runner. Provides parallel cargo builds, temp/named runner spawning, runner lifecycle management, and a React SPA dashboard.

## CRITICAL: Runner Lifecycle Scope

The supervisor manages lifecycle for **temp runners** (`test-*`) and **named runners** (`named-*`). The primary runner and any user-started runners are **user-managed** — the supervisor tracks their health and **never restarts a user-managed runner that is serving**. The one exception, added 2026-09-03: a runner whose HTTP API has been silent for the serving threshold **while its process holds the port** is restarted only when the supervisor's own process-subtree census finds zero live `claude` sessions under it, and every such decision — restart, refusal, or disarm — is alerted to coord. See "Serving watchdog" below.

With `--auto-start` / `--watchdog` the supervisor starts the **primary** once at boot (through the same `start_managed_runner` funnel an operator `POST /runners/primary/start` uses, so the provenance start gate applies, and as a `spawn` dev-action trial requested by `boot_start`: `manager::boot_start_runner`); it never auto-starts named/temp/external runners. If the startup orphan scan already adopted a surviving primary, boot-start is a no-op (`main::primary_to_boot_start`).

**Supervisor *exit* used to be the one path that took every runner with it — it explicitly no longer does.** Every spawned runner was assigned to a single Win32 JobObject carrying `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`, so when the supervisor process ended for any reason (graceful `/supervisor/shutdown`, `POST /supervisor/restart`, `Stop-Process`, panic, BSOD) the kernel silently terminated every assigned process. On 2026-07-27 a routine `restart-supervisor.ps1 -Build` therefore destroyed the operator's primary runner, ~80 `claude.exe` processes and 287 PTYs — with **no log line**, because nothing "stopped" it. Since 2026-07-28 the job holds **temp runners only** (`process::job::should_assign_to_ephemeral_job`, an `is_temp()` allowlist applied at the single assignment site in `start_managed_runner`):

- **Temp runners** are supervisor-owned and still die with the supervisor — deliberately, since orphaned temps hold open slot binaries and break subsequent cargo builds.
- **Primary, named, and external runners** are user-owned, are assigned to no job at all, and survive every supervisor exit path. A non-assignment is logged (`Runner 'Primary' (PID N) NOT assigned to the kill-on-exit JobObject`) so the next incident has forensics.
- The **startup orphan scan** (`process::orphan_scan`) then adopts the survivor back into the registry. It no longer kills an adoptable orphan for having a stale binary — staleness is reported as a `Warn` naming the gap and the remedy (`POST /runner/restart {"rebuild": true}`), and the operator decides.
- **Known gap:** an adopted runner has no `tokio::process::Child` handle (we did not spawn it), so the crash-only watchdog's **exit observation** does not cover an inherited primary until this supervisor starts it itself. HTTP health polling is unaffected. A `Child` is deliberately not synthesized. **The serving watchdog DOES cover an adopted primary**: its census walks the OS process table from the runner's PID (or, when the registry has none, from the port's listener), so it needs no `Child` handle — which matters because the adopted primary is the case in all three recorded wedge occurrences.
- **Stopping an adopted runner does NOT depend on that handle, and no longer depends on the registry PID either** (fixed 2026-07-31). `stop_runner_by_id` resolves its target up front through `process::stop_ledger::resolve_stop_target`, in order: the registry PID → the newest spawn's ring entry, while that spawn is current and alive → the netstat listener probe on the runner's port → **image-path identity** (sysinfo: which live process is running this runner's deterministic `runner_exe_copy_path`). The third source needs no subprocess, no listening socket and no locale, so a stop still has a target when the first two are blind — which is exactly how `POST /runners/primary/stop` came to return 500 while PID 8872 sat alive on port 9876. An **ambiguous** exe match (two processes on the same image) is reported as unresolved rather than guessed at. Resolution is identification-only: the recovered PID goes through the normal `request_drain` → close-request → kill ladder instead of being hard-killed on the spot, so an adopted primary still gets its drain.

**Off Windows (plan `2026-11-04-linux-dev-supervisor-dies-with-its-launcher-and-orphans-its-temp-runners`)** the JobObject above does not exist — `RunnerJob` is a no-op stub (`RunnerJob::REAPS_ON_SUPERVISOR_EXIT` is `false`) and the logs say so. Instead:
- **SIGTERM is a graceful shutdown** (`Received shutdown signal (sigterm)`), like Ctrl+C and `POST /supervisor/shutdown`, so `kill <pid>` and `systemctl stop` drain.
- **A signal-time sweep stops every temp runner** (`process::shutdown_sweep`, temp only via `should_assign_to_ephemeral_job`), once per process, before the drain deadline or the self-restart exit is armed. Once the shutdown has latched, a TEMP start is refused (`ShuttingDown`, 503), and so is a crash-watchdog restart of any kind — read on entry to `start_managed_runner` and again just before the spawn; an operator's start of a user-owned runner is not.
- **Each runner leads its own process group** (`unix_kill::lead_own_process_group`, stdin null), so `kill_by_pid_tree` reaches its tree. Known limit: a terminal hang-up (SIGHUP) of a hand-run foreground supervisor kills it without the sweep, and no longer reaches its runners, so its temp runners wait for the next supervisor's reconcile; `supervisor-verbs.sh start` has no controlling terminal.
- **On Linux a user-owned runner is spawned into its own transient scope** (`systemd-run --user --scope … --unit qontinui-runner-<id>-<ts>`), confirmed by a 20 s landing check (`QONTINUI_SUPERVISOR_SCOPE_LANDING_TIMEOUT_SECS`); a start that does not land is FAILED and never retried unscoped. This is the Linux counterpart of "never assigned to the job": once that plan's Phase 2 (qontinui-claude-config) lands, `supervisor-verbs.sh start` runs the supervisor itself as a `KillMode=mixed` user service, and only a scoped-out runner survives that unit stopping. For the same reason a user-owned runner that could NOT be scoped out is refused, not spawned unscoped, while this supervisor is the main process of its own service (or that cannot be read).
- **One ledger-gated reconcile pass runs ~30 s after startup**, freeing temp runners a crashed predecessor left behind.

**A failed stop reports what it ACTUALLY did.** The old message asserted a fixed "after PID kill, tree-kill, kill-by-port" regardless of whether any of those ran. The ladder now records each rung (`process::stop_ledger::StopLedger`) and derives the message from that record, with two distinct arms: a kill **ran and was refused** (a genuinely stubborn process) versus **no kill ever ran** ("the supervisor could not identify what to kill … NOT a process that resisted being killed"). The second arm names each rung's gap. Treat that wording as load-bearing — it is the difference between hunting an unkillable process and looking at the supervisor.

**Crash-only ambient watchdog** (plan `2026-07-03-primary-runner-crash-resilience`, Phase 1). Under `--watchdog`, a supervisor-spawned runner whose process **crashes** (exits non-zero / dies unexpectedly) is auto-restarted through `start_managed_runner`, the funnel every start passes through (provenance start gate applies). It acts only on an exit the exit monitor observed through the spawn's `Child` handle, so an adopted runner (above) is not covered. The exit monitor owns that handle by value, so no reset on the registry can drop it. A start that holds the lifecycle lock runs on its own task (`run_detached`), so a caller that goes away (an HTTP client hanging up) cannot end it between its spawn and spawning the monitor; spawn-named detaches everything after its placeholder insert (the dev-action mint, build, start, settings row, health wait, `DistMissing` teardown and recorded verdict: `spawn_named_after_reservation`), so a hang-up does not stop it (the queued build still runs and the runner still starts and is persisted; unlike spawn-test it has no in-flight listing or `queue_timeout_secs`); a restart of a `test-*` runner reaps the instance state its stop kept even when cancelled between its stop and its start. A restart itself stays cancellable, so one whose client went away cannot overlap a retry or undo a later stop; `CleanupIfDropped` takes its `restart_requested` latch off on every exit, and the primary restart route's LKG `source_exe_override` comes off through a guard armed the moment it is set: at once on the normal path, where the restart has returned, and on a hang-up only once the primary's lifecycle lock is free, so a start already under way launches the LKG exe it was routed to (`CleanupIfDropped::if_dropped_run`). Hard rules:

- **Never restarts a *running* runner** — this is exit-observation only, not health-based resurrection. `running` alone cannot say so: for the primary, the health cache sets the flag from each `/health` probe (see "Liveness"), so it reads false while the primary boots or is wedged, with no stop involved. So the backoff task also compares identity (`crash_restart_backoff_skips`), and skips when `started_at` is no longer the exited spawn's, which means someone started the runner, or a stop reset it, during the backoff. It decides again once it holds the lifecycle lock (`StartAs::AfterCrash`), since a stop or a start can land while it waits there. And every start refuses `RunnerAlreadyRunning` when the newest spawn is current, has no exit stamped and its pid is alive, whatever `running` reads (`newest_spawn_is_up`). A restart reads that same signal as evidence of life, so it stops a primary booting or wedged before it binds and then starts another, and the stop finds its target in the spawn's ring entry when the health cache has cleared `pid`, held to the same pre-kill image check as a probe's candidate, so a reused pid is not killed.
- **Never restarts on operator stop.** Every operator-facing stop path latches `stop_requested` before the kill; the exit monitor reads it when the exit is observed. The flag is cleared on the next *start* (not at stop completion), so a failed stop (`StillHeld`) whose process dies later still counts as operator-intended. **One runner's starts, stops and removals are ordered by a per-runner lifecycle lock** (`ManagedRunner::lifecycle`). `start_managed_runner` holds it through recording the spawn and spawning its exit monitor. `stop_runner_by_id` holds it from its latch through its reset and a `test-*` teardown, so a start can wait behind a stop: about 62 s for a kill stop and about 90 s for a handoff stop, plus unbounded directory removal in a `test-*` teardown. `reap_stale_test_runners`, the purge-stale sweep and `DELETE /runners/{id}` `try_lock` it and re-check the registry; the sweeps skip the runner and `DELETE` answers 409 `RunnerLifecycleBusy`. A stop that arrives mid-start latches after the spawn is recorded and targets it. What a start still requires once it holds the lock is its caller's to say (`StartAs`): a crash restart requires the entry still registered, the exited spawn and no latched stop, a restart re-inserts the entry only when its own stop removed it (`StartAs::Restart { removed_by_its_stop }`, the stop's own report, `StopOutcome::removed_entry`, decided under its lifecycle lock; never a registry read after it, where a `DELETE` in the gap would be counted as the stop's) and otherwise requires it still registered, so a `DELETE` during a rebuild stays deleted, and every other start, the spawn routes included, requires the entry still registered, so a start queued behind a `test-*` teardown fails `RunnerNotFound` rather than spawn into the root it reaped. The lock is not reentrant, so `restart_after_gate` holds it around neither its stop nor its start, and a start that slips in between makes the restart fail `RunnerAlreadyRunning`. The exit monitor never takes it, because a stop's graceful wait is waiting for the monitor to clear `running`. Instead the monitor resets `running` and `pid` (and a primary's legacy state) only while `started_at` is still its own spawn's, so a late exit cannot reset a newer spawn, and it stamps the exit on that spawn's ring entry by `spawned_at`, not by pid. Only the current spawn's exit reaches the crash watchdog, so a replaced spawn's exit neither warns "crashed" nor takes a slot of the crash-loop budget, whose exhaustion would disarm the arm (see "Crash-loop guard"). **What this does not order:** the monitor waits outside the lock, so a stop latched between the real exit and the monitor's wake-up reads as that exit's request. A monitor that wakes after a later start recorded its spawn reads that start's cleared flag, but finds the request that start carried onto its ring entry (`SpawnRing::carry_stop_request`, under the runner lock and the ring lock together), so the requested exit still reads as requested. See the residual of `is_startup_panic_of` in `src/dev_action/attribution.rs`. Interleavings were staged in tests, on a stub exe where a real start is needed; none was reproduced on a running supervisor.
- **Never restarts a clean exit** (code 0 — window close, internal shutdown).
- **Every crash restart is a `spawn` dev-action trial** requested by `crash_watchdog` (`manager::crash_watchdog_start`, `CRASH_WATCHDOG_INITIATOR`): minted after the backoff's own skip check, its action id threaded into the start, and its result recorded — the start's error, `Refused` for a `StartSuperseded` start (nothing ran), or the detached health wait's verdict. `spawn` rather than `restart` because nothing is stopped: the runner is already down.

**Serving watchdog** (plan `2026-09-03-runner-zombie-serving-watchdog`). Liveness is **per-route serving**, not process-exists. The crash arm above is armed on process **exit**; three times in nine days the primary's `:9876` stopped answering while the process stayed alive and kept its outbound work going, for 12 hours to 5 days, with `crash_restart_armed: true, restart_attempts: 0` throughout. An armed watchdog is not a recovery path for a process that never crashes. Under `--watchdog`, a runner classified `RunnerLiveness::UnresponsiveSince` (port held, API silent, previously seen responding) for longer than the serving threshold, measured from the later of its last answer and this spawn's start (`manager::serving_silence_secs`), is restarted through `restart_runner_by_id` with the internal-only `RestartSource::ServingWatchdog`. Hard rules:

- **Never once the shutdown has latched** (plan `2026-11-04-linux-dev-supervisor-dies-with-its-launcher-and-orphans-its-temp-runners`), on every platform: `maybe_serving_restart` makes no decision, and `serving_watchdog_restart` re-reads the latch before and after admission (its readiness probe can take 15 s). A refusal there is logged as a skip and refunded, and nothing is reported to coord. A stop that was already running when the latch landed cannot be recalled; that residual is a known limit.
- **Only on a zero census.** `process::subtree_census` walks the OS process table from the runner's PID and counts every `claude` image in its inclusive subtree — both session planes, since AI and terminal sessions both materialise as a `claude` child. A non-zero count REFUSES and alerts; so does a census that cannot be taken. The census over-approximates by design (a lingering shim counts), so its failure mode is refusing, never restarting over live work.
- **The readiness gate has two sources now.** `restart_readiness::probe_with_census_fallback` asks the runner first and falls back to the census **only** when the door is wedged (probe `Unreachable` AND liveness `UnresponsiveSince`). A runner that ANSWERED — 404, non-2xx, or garbage — is never second-guessed. `RunnerLiveness::Unknown` never reaches the census: a runner that has never answered is **alerted, not restarted**.
- **Never on a temp runner** (the max-age reaper owns those) and never against operator intent (`stop_requested` / `restart_requested`).
- **Bounded**: 3 serving restarts per rolling 24 h, then the arm self-disarms with `serving restart loop — operator required` (`POST /runners/{id}/watchdog {"reset_attempts": true}` clears both arms). A refusal does not consume the budget.
- **The `RUNNER WEDGED` log line says what this arm decided on that tick** (`manager::serving_decision_clause` over the decision `maybe_serving_restart` returns): restart, below threshold, not armed, disarmed, and so on, or that no decision was evaluated. It no longer says `Not restarting` on the tick that restarts.
- **A never-answered notice carries a true silence.** `silent_for_secs` on the diagnostics event and the coord notice is a number or `null`: for a wedge, `serving_silence_secs`; for a never-answered runner (`Unknown`), the seconds since its boot's `started_at` (`manager::never_answered_silence_secs`), and `null` (the artifact line says `silence not measured`) where no start is recorded, never a made-up 0.
- **Alerted independently of any session** — `fleet::notify_serving_watchdog` posts to coord's `/coord/agent-notifications` with the device JWT, falling back to a `status` finding on 401/403. A coord failure never delays or blocks a restart.
- **An admitted serving restart is a `restart` dev-action trial** requested by `watchdog` (`manager::serving_watchdog_restart`), stored AFTER the readiness gate (`manager::admit_restart`) so a refusal, which the arm retries every escalating tick, leaves no ledger row. Its slow half (state evaluation and coord's expectations, `dev_action::prepare_action`) runs BEFORE the gate, so the census-to-kill window is wider than it was without a trial only by an in-memory insert (`dev_action::commit_action`, which also dates the trial at the commit).
- `serving_restart_armed` is surfaced in `/health`, `/runners` and SSE beside `crash_restart_armed`, with a boot WARN when a primary is managed and the arm is off.
- **Never restarts external/user-started runners** — only an exit monitor reaches this code, and only `start_managed_runner` spawns one, with the `Child` it spawned.
- **Scope: primary only by default.** Under `--watchdog` the primary's per-runner `WatchdogState.enabled` defaults true; named/temp/external default false. Arm any runner explicitly via `POST /runners/{id}/watchdog {"enabled": true}`.
- **Crash-loop guard:** exponential backoff 5s → 30s → 120s between attempts; max 3 auto-restarts per rolling 30 minutes, then the watchdog disarms itself (`disabled_reason: "crash loop — operator required"`, `enabled` left true so intent stays visible) with an ERROR log + diagnostics event. Reset via `POST /runners/{id}/watchdog {"enabled": true, "reset_attempts": true}`.
- **Kill-switch:** env `QONTINUI_SUPERVISOR_NO_CRASH_RESTART=1` disables all crash auto-restarts without a rebuild.
- **Observability:** live counters (`enabled`, `restart_attempts`, `last_restart_at`, `crash_count`, `disabled_reason`) on `GET /runners` (per runner), `GET /health` (top-level = primary's; per-runner in `runners[]`), and the SSE health stream. A runner that is alive but not answering is reported as `liveness.state: "wedged"` rather than as healthy, on all three — see "Liveness".

- **Temp runners** (`test-*`): Spawned via `POST /runners/spawn-test`, auto-cleaned on stop. Run with a visible Tauri window and an isolated WebView2 profile. The UI Bridge is fully functional on temp runners. They are also the **only** kind subject to a max-age bound — see "Temp runner isolation and max age" below.
- **Named runners** (`named-*`): Spawned via `POST /runners/spawn-named`, persistent across supervisor restarts. Saved to settings. Not auto-cleaned. Support start/stop/restart/protect.
- **User runners** (everything else): Started by the user with visible Tauri windows. The supervisor observes health only.

**First-healthy watchdog.** Every runner the supervisor spawns (via any of the `start_managed_runner` callers above) gets a per-spawn watchdog that polls its HTTP `/health`. If the process stays alive but never binds the API within the budget (default 90s), the supervisor kills the PID so a wedged start doesn't linger as a zombie on the port. Scope is strictly per-spawn — does not touch runners that were already up when the supervisor started. Budget override: env `QONTINUI_SUPERVISOR_FIRST_HEALTHY_TIMEOUT_SECS` (seconds, must be > 0). The kill posts its own serving-watchdog event, `first_healthy_kill` (irreversible, so the coord alert carries `reversible: "no"`), since the port closing can leave the escalation loop no tick to report the runner; not for a runner a stop has latched on. Note: on a crash-watchdog-armed runner, the first-healthy kill reads as a crash (non-zero exit, no stop intent) — the crash-only watchdog will retry the start up to its loop-guard budget, then disarm.

**A primary gets almost none of this.** The watchdog stands down once `running` goes false, and the health cache sets `running` from each `/health` probe (every 2 s) for any runner that is not `test-*` or `named-*`, so its first tick on a boot that has not answered yet ends the watchdog, at DEBUG. Only a temp or named runner, whose `running` is latched at spawn, gets the kill, and so only an explicitly armed one reaches the Note above. A primary that has not answered is not killed here, and what follows depends on its port:

- **Port not held:** no watchdog restarts or kills it. While its newest spawn is alive (`manager::newest_spawn_is_up`, read by the health tick only when the API is silent and the port free, and cached as `CachedPortHealth::spawn_up`), `liveness` reads `unknown`, never `stopped`, `pid` is kept, `derived_status` reads `starting`, `PRIMARY_DOWN` is `Unknown`, and `spawn_up: true` is published beside `port_open` (the dashboard then offers no Start, which `start_managed_runner` would refuse). Once that spawn is gone it reads `stopped` if it has answered before. A hang before the listener binds looks like this. That start's own wait records it once, when the wait ends (the trial's verdict, a held-open door's 503). Past the first-healthy budget, while its newest spawn is alive and has not answered, `manager::maybe_alert_prebind_hang` also alerts it as `never_bound_since_spawn` (an ERROR log line, a diagnostics event and a coord alert), then every 5 min (`PREBIND_REALERT_SECS`), with or without `--watchdog`. The last alert and the `started_at` of the spawn it named are served as `watchdog.last_prebind_alert_at` / `last_prebind_alert_spawn_started_at` on `GET /health` and `GET /runners` (`null` when none was sent; compare the spawn with the runner's current `started_at` before reading it as current). The dashboard's fleet table renders it as an amber `never bound` badge (`PrebindHangBadge`) only while it names the current spawn and the runner has not answered since that spawn started. It reads the spawn ring, not `running`. A slow cold boot looks the same, which is why this only alerts.
- **Port held, never seen answering under this supervisor:** the `has NEVER answered` WARN and the serving watchdog's never-answered alert report it, with or without `--watchdog`, and nothing restarts it. The alert skips a spawn still inside the first-healthy budget (`manager::never_answered_alert_is_due`), so a cold boot holding its port through a PG bootstrap posts none at the loop's first escalation, about 30 s in; a spawn no first-healthy watchdog tracks alerts once on the tick it passes the budget, then on the loop's cadence. An adopted runner has no budget.
- **Port held, seen answering earlier:** `last_seen_responding_at` is never cleared, so `liveness` reads `wedged` on a previous boot's answer, and `answered_this_boot: false` beside it says so. When that answer predates this spawn (`manager::answered_during_spawn`, the same comparison as `RunnerState::answered_this_boot`), the log line says it has NEVER answered during this spawn rather than `RUNNER WEDGED`, and the serving watchdog sends the `never_answered_since_spawn` alert, gated like the never-answered alert above: none inside the first-healthy budget, so a restart's cold boot posts none about 30 s in, and once on passing the budget for a spawn no first-healthy watchdog tracks (`manager::never_answered_alert_goes_out`). Either way, under `--watchdog` the serving watchdog restarts it on a zero census, past the threshold measured from the later of that answer and this spawn's start, and not while the spawn is still inside the first-healthy budget or a first-healthy watchdog still tracks it (`ServingRestartDecision::SkipInsideFirstHealthyBudget`; the tracking marker is `WatchdogState::first_healthy_tracked_spawn`, held by `manager::FirstHealthyTracking`, so "tracks" means the watchdog is still running, not that `running && pid` reads true; served live as `watchdog.first_healthy_tracked_spawn_started_at` on `GET /health` and `GET /runners`, `null` when none is tracked). With the defaults (budget 90s, threshold 300s) the budget half changes nothing; it matters once the budget is raised above the threshold.

## Instance root (every temp and named runner is a subject)

Every non-primary spawn carries `QONTINUI_INSTANCE_ROOT=<config_dir>/com.qontinui.runner/instances/<id>`
— the same `process::instance_config_dir` the reaper already removes — set by
`manager::apply_non_primary_instance_env` (plan
`2026-10-04-a-subject-runner-must-be-fully-isolated-from-the-harness-runner`,
Phase 4; the runner-side contract is qontinui-runner `src-tauri/src/instance_env.rs`).
`<config_dir>`, and every other per-user location a runner's start and teardown use
(the app-data trees it reaps, the harness `~/.qontinui` it provisions from, the
temp-runner ledger) and the boot id, resolve through `config::AmbientUserDirs`: the
platform's in production, none in a unit-test build, and a tempdir's under
`config::config_over_an_empty_runner_tree`, so a test's spawn writes and reads nothing
of the operator's.
`process::instance_root::InstanceRoot` is the one layout:

| Var | Value |
|---|---|
| `QONTINUI_CONFIG_DIR`, `QONTINUI_SECURE_STORAGE_DIR` | the root itself |
| `QONTINUI_HOME` | `<root>/home` |
| `QONTINUI_RUNNER_LOG_DIR`, `QONTINUI_PANIC_LOG_DIR` | `<root>/logs` |
| `QONTINUI_EMBEDDED_PG_DIR` | `<root>/embedded-pg` (a private cluster per runner) |
| `WEBVIEW2_USER_DATA_FOLDER` | `<root>/webview`, exported on every OS but read only by the Windows runner — on Linux, WebKitGTK data is NOT isolated by it |
| `QONTINUI_DISABLE_KEYCHAIN` | `1` |
| every other root-confined key (`QONTINUI_PROMPTS_DIR`, `QONTINUI_SESSION_NAMES_DIR`, `QONTINUI_CAPABILITY_STATE_DIR`, `QONTINUI_TOUCH_LEDGER_DIR`) | **removed**, so the supervisor's own value is never inherited. The list is `process::instance_root::ROOT_CONFINED_ENV_KEYS`, a copy of the runner's that `tests/root_confined_env_keys.rs` holds to the runner's default branch |
| the harness-store keys (`process::instance_root::HARNESS_STORE_ENV_KEYS`: `RUNNER_DATABASE_URL`, `DATABASE_URL`, `REDIS_URL`, `COORD_DEVICE_JWT`, …) | **removed**, so a subject cannot reach the harness's database, cache or credentials through inherited env (`extra_env` can put one back) |

- **A runner under a root refuses to start (exit 78, `<root>/startup-refusal.log`)
  when a root-confined variable points outside the root, or when its port is
  unset, `0` or `9876`.** The env block refuses a non-primary config on `0`,
  `9876` or the registered primary's port before spawning, and `extra_env`
  overrides that would trip the refusal are warned about by name.
- **Every location is exported explicitly, and secure storage and config ARE the
  root** (not the runner's own `<root>/secure` / `<root>/config` defaults). An
  LKG or older binary that ignores the root still reads its pairing where the
  writers put it, and a persistent named runner keeps its existing
  `settings.json` / `paired_user.json` without a migration. Every pairing writer
  (the spawn-test and spawn-named paired-state copy, `POST /runners/pair-with-token`) resolves
  its destination through `instance_root::instance_secure_storage_dir`, and the
  pair CLI child gets the same env block AND the same provisioned home as the
  runner (`InstanceRoot::apply_env`) — so pairing in place uses the target's
  device identity, writes the target's tier, and keeps its tokens out of the
  shared OS keychain.
- **Reserved ports are refused at registration** (`POST /runners`,
  `spawn-named` with an explicit port): `0` and `9876` never reach a persisted
  non-primary config. A supervisor started inside a subject's session inherits
  that subject's root and locations; its primary spawn drops the root,
  `QONTINUI_DISABLE_KEYCHAIN` and every confined location lying inside that
  root, so the primary runs on its own stores (locations outside it are the
  operator's configuration and are kept).
- **`<root>/home` is provisioned, not inherited.** `machine.json` (the box's
  device identity) is copied in from the harness's `~/.qontinui` when absent,
  and `profiles.json` is PROJECTED down to `active` plus each profile's
  `coord_url` / `api_url` — its secrets and its `database_url` / `redis_url` /
  `blob` (the harness's stores) never reach a subject. No credential the
  subject can mint for itself (device JWT, agent JWTs, loopback keys) and no
  ledger is copied. Both are skip-if-present, so a named runner keeps the copy
  it was first given and a re-enrolment of the box does not reach it. A
  subject's loopback key, port breadcrumb and session names therefore live under
  `<root>/home` — the spawn-test and spawn-named responses name it as
  `instance_root.home`.
- **`fresh_device_identity: true` makes the subject its own device** (plan
  `2026-10-17-runner-credential-for-every-account-tenant` Phase 8b; both
  `spawn-test` and `spawn-named`, default `false`, which changes nothing). The
  spawn projects NO `machine.json` (only the projected `profiles.json`) and NO
  paired state — neither the primary's `paired_user.json` / `auth_tokens.enc`
  snapshot nor a `paired_profile_id` one — and REMOVES `QONTINUI_MACHINE_ID`
  from the child env (the runner's refresher prefers it over `machine.json`).
  The runner mints its own `device_id` into `<root>/home/machine.json` at first
  start (`pair::ensure_device_initialized`). **Where to read the id:** the
  spawn response's `device_identity` block, and — because the runner may not
  have minted it yet when the response is sent — the same block on that
  runner's `GET /runners` entry, which re-reads `<root>/home/machine.json`
  lazily on every call: `{fresh: true, status: "minted"|"pending"|"unreadable",
  device_id, differs_from_harness, machine_json}`. `pending` means no file yet
  (re-read later); `differs_from_harness` is `null` whenever either id is
  unknown, never a default `true`. The block appears ONLY on flagged runners.
  The flag is persisted with a named runner's config, so a restart never
  re-projects the harness's identity; `POST /runners/pair-with-token` honours it
  for its target too. Refused with `400 {error: "fresh_device_identity_conflict",
  conflicts_with: [...]}` together with `paired_profile_id` or an `extra_env`
  `QONTINUI_MACHINE_ID` — each would hand the subject another device's identity.
- **Panic logs are read from `<root>/logs`** whatever `--log-dir` says (so
  `<log-dir>/runner-<id>/runner-panic.log` no longer outlives a temp runner), and
  `runner-last-panic.txt` is captured into the stopped-runner snapshot before
  teardown removes the root, so `GET /runners/{id}/crash-summary` still has it.
  So is `<root>/startup-refusal.log` (cleared before every launch, since the
  runner only appends to it), surfaced there as `startup_refusal` when the exit
  code was 78.
- **`profiles.json` projection drops everything but the coord/API URLs**, a
  profile's proxy settings included: on a box whose proxy is configured only in
  `profiles.json`, subjects have no proxy.
- **Cost:** a private embedded-PG cluster means each fresh temp runner pays an
  initdb and a copy of the bundled PostgreSQL install inside its root; both go
  with the root at teardown. Teardown first stops a postmaster a killed runner
  left running in its root (`manager::stop_orphaned_embedded_pg`, which kills
  only a PID whose executable lies inside that root). A named runner that was
  killed and then only STOPPED (not deleted) keeps its postmaster running until
  its next start re-attaches to it, or until `DELETE` reaps the root.
- **On Windows the root is in the ROAMING profile** (`%APPDATA%`, which is
  `dirs::config_dir()`), so the cluster and WebView2 caches now live there
  rather than under `%LOCALAPPDATA%`.
- **A persistent NAMED runner changes on its first start under this build:**
  its embedded PG becomes a fresh private cluster (the machine-shared cluster's
  history is no longer visible to it), its `~/.qontinui` becomes `<root>/home`,
  and on Windows its WebView2 profile moves into the root (the old
  `%LOCALAPPDATA%\com.qontinui.runner\EBWebView-<id>` is reaped only at
  `DELETE`). Its `settings.json` and pairing stay where they were — the root IS
  its old config/secure dir.

## Temp runner isolation and max age

**`QONTINUI_INSTANCE_NAME` is the runner's unique id, never its port.** The
runner roots its entire `instance-<sanitized_name>` app-data tree on that string
(`qontinui-runner` `src-tauri/src/instance.rs:scope_path`) — dev logs, macros,
prompts, contexts, the Restate journal, **and `terminal-sessions.json`**. It used
to be `format!("test-{port}")`, and temp ports are recycled inside a 23-slot
range, so two sequential temps resolved to the same instance dir and the second
booted on the first's live terminal-session registry (283 inherited PTYs observed
2026-08-08; plan `2026-08-10-temp-runner-session-restore-isolation`). Plan
`2026-07-20-runner-port-keyed-state-inheritance` had moved that store off a
`-<port>` *filename* onto an instance key that was itself port-derived — the
inheritance was renamed, not removed.

`process::temp_runner_instance_name` now mints it from the
already-unique per-spawn runner id (`test-<hex-millis>-<hex-seq>`), which also
keys `instance_config_dir`, the WebView2 profile and `QONTINUI_RUNNER_ID`, so
name and id cannot drift apart again. **No second uuid is minted.** Teardown
follows automatically: all **five** removal sites (`remove_runner`,
`purge_stale_test_runners_core`, `manager::stop_runner_by_id`, the
failed-restart arm of `manager::restart_runner_by_id`, and
`manager::reap_stale_test_runners` — the sweep, which can now kill a *live*
runner for age) go through ONE helper, `manager::reap_runner_instance_state`
(WebView2 profile, app-data trees, instance config dir), which hands
`managed.config.name` to `process::remove_runner_app_data_dirs`, whose sanitizer
(`process::sanitize_instance_name`) mirrors the runner's and maps the id to
itself. **Cross-platform** — it used to be `windows::remove_runner_app_data_dirs`,
gated `#[cfg(target_os = "windows")]` at every call site, so on Linux, where
temp runners could not even survive to populate these trees before this same
plan's S-1..S-3, nothing had ever reaped them. `process::app_data_dir_candidates`
resolves every base (`dirs::data_local_dir()`/`data_dir()`/`config_dir()`)
the same way the runner's own `paths.rs`/`prompts.rs`/`restate/config.rs`
resolve them, rather than reading `LOCALAPPDATA`/`APPDATA` directly, so the
same candidate list is correct on every platform. `config::runner_exe_copy_path`
stays **deliberately port-keyed** — a per-spawn exe path re-triggers a Windows
Firewall prompt on every cold spawn. Each temp/named copy lives in its **own
directory**, `target/debug/runners/<pool-name>/qontinui-runner[.exe]`
(`<pool-name>` = `qontinui-runner-test-<port>` / `qontinui-runner-named-<port>`),
so the sidecars deployed beside it never land in the live tree's shared
`target/debug/`, and a stop, purge, or DELETE removes the whole directory
(`manager::remove_runner_exe_copy`). **The periodic max-age sweep
(`reap_stale_test_runners`) now removes it too** — the other three removal
sites already did, but the sweep did not, so a temp runner reaped for age
rather than stopped or purged leaked its whole per-runner directory (runner
exe + shim + git-credential helper) forever. The primary keeps a flat
`target/<profile-dir>/qontinui-runner-primary[.exe]` — `target/release-checked/`
by default, `target/debug/` for a `dev` primary (see "Primary build profile").

**A temp runner's RESTART keeps all of that per-instance state** — pairing
copy, config, dev logs, Restate journal, macros/prompts, WebView2 profile.
`stop_runner_by_id` gates the helper on the `restart_requested` latch
(`manager::reap_instance_state_on_stop`), because the same id comes straight
back under the same `QONTINUI_INSTANCE_NAME`. Only the exe-copy directory is
removed, and the start redeploys it. A restart that fails before the start
re-registers the id reaps the whole set instead (`orphaned_by_failed_restart`),
since no other path would ever visit that id again. Both restart doors latch
it: `POST /runners/{id}/restart` (`run_admitted_restart`) and
`POST /runners/{id}/rebuild-and-restart` (`rebuild_and_restart_by_id`), which
latched nothing until the #304 follow-up, so its stop wiped a temp runner's
pairing copy before the start brought the id back. The app-data reap briefly
escaped this gate after #198 made it cross-platform, so every Linux temp
restart wiped the logs of the run being restarted. The test
`temp_restart_keeps_the_instance_state` now fails on any teardown site that
calls a removal directly instead of through the helper.

**Linux temp AND named runners need a display.** `DisplayEnv` forwards
`DISPLAY` / `WAYLAND_DISPLAY` / `GDK_BACKEND` / `BROADWAY_DISPLAY` from the
supervisor's env, and supplies `DISPLAY` from `--temp-runner-display` /
`QONTINUI_SUPERVISOR_TEMP_DISPLAY` when the supervisor has none. When neither
`DISPLAY` nor `WAYLAND_DISPLAY` resolves after every forwarder (`extra_env`
included), the spawn is refused `409 {"error": "no_display"}` instead of dying
in GTK init — both `spawn-test` and `spawn-named` refuse up front, before a
`rebuild: true` build, in addition to the post-forwarder check that is the
final authority for every spawn path. `Primary` and `External` are never
gated: an external runner is never spawned by the supervisor, and a
supervisor-started primary boots the way it always did. Every temp spawn also
gets `QONTINUI_SETUP_WIZARD_BYPASS=1` (`SetupWizardBypassEnv`, temp-only —
unlike the display forwarder, a named runner is a persistent, production-like
instance that should see the real first-run wizard) so the first-run wizard
does not cover the UI — which takes effect only once the runner's
`check_setup_completed` honors the variable (the runner half of plan
`2026-09-23-conductor-e2e-phase1-defects` UI-5).

**Legacy `instance-test-<port>` trees are now permanently orphaned.** Up to 23
of them (one per port slot, with their stale `terminal-sessions.json`) exist on
machines that ran the old scheme. Nothing keys onto those names again, so
nothing reuses them — the point of the fix — and nothing removes them either.
Bounded and harmless, but it makes permanent the orphaned-file janitor that
`2026-07-20-runner-port-keyed-state-inheritance` §7 deferred.

**The reconcile sweep kills only runners the supervisor SPAWNED.**
`manager::reconcile_orphaned_temp_runners` is the safety net for the D7 orphan
leak — it frees a temp port whose registry record was dropped without a kill.
Its ownership test used to be *"listening on 9877-9899, **not in my registry**,
and a `qontinui-runner` image"*, three conditions a **hand-launched** runner
satisfies by construction, so it reaped runners it had never owned, on a
five-minute timer, logging only a count. A durable ledger
(`process::temp_runner_ledger`, `%LOCALAPPDATA%/com.qontinui.supervisor/spawned-temp-runners.json`)
now records every temp runner this supervisor lineage spawned — pid, port and
the OS process start time, so a recycled pid cannot be mistaken for the
original — and the sweep kills only a ledger-matched process. Because the
ledger is on disk it survives the supervisor restart the registry does not, so
the D7 case still works; what stops working is reaping strangers. Every
uncertainty (absent ledger, missing row, pid mismatch, proven pid reuse, a
start time missing on either side, unreadable file) resolves to **leave it alone and say why**.

**Both outcomes reach the operator-visible log, with the victim named.** The
sweep used to emit `"killed 1 orphaned temp-runner process(es)"` — the count
and nothing else — while the pid and port went only to `tracing::warn!`. An
operator watching a runner vanish had no way to learn whether it was theirs;
that cost a day of misdiagnosis on 2026-08-19 (plan
`2026-08-19-session-info-dropdown-mount-gaps-remediation`, D3). The kill line
now names every victim as `pid <n> on port <p>`, and a **second** line reports
the listeners the sweep deliberately spared and why — silence there would
recreate the same defect in mirror image.

**A temp runner inside its startup window is skipped by both stale-runner sweeps.**
A Tauri runner started ~1 s before a sweep has not bound its port yet, and
"state says running, port free" used to read as a crash: the sweep deleted the
record and instance dirs under the starting process. `manager::skip_for_startup_window`
(shared by `manager::reap_stale_test_runners` and
`routes::runners::purge_stale_test_runners_core`, operator `POST /runners/purge-stale`
included) skips a runner that is in its window AND (not started yet OR port not
listening). Two inputs: the `ManagedRunner::spawn_in_flight` marker (armed by
`SpawnInFlightGuard` at the placeholder insert in `execute_spawn_build`, cleared on
`Drop` on every exit incl. cancellation; budget = probe wait + margin, saturating),
and a generic `STARTUP_GRACE_FLOOR` (60 s from `started_at`) that covers the restart
route, the watchdog and every other start path with no marker. The marker is bounded
(`max(budget, floor)` from `started_at`) so a hung handler cannot protect a started
runner forever. A **listening** runner is never skipped — it proceeds to the sweep's
ordinary logic, max-age included. `reconcile_orphaned_temp_runners` additionally
re-checks the registry for the port immediately before each kill.

**Temp runners have a max age; nothing else does.** Before this, a *healthy*
temp runner had no terminator at all short of supervisor exit — an unowned
(`requester_id: None`) temp was found alive with 31 live PTYs two days after it
was spawned. `process::manager::reap_stale_test_runners` now also reaps a
`RunnerKind::Temp` past `config::temp_runner_max_age()` (default **24h**,
`QONTINUI_SUPERVISOR_TEMP_RUNNER_MAX_AGE_SECS`, `0` disables), logging the
runner's identity, its measured age, the bound and the knob at WARN **before**
killing.

- The predicate `manager::exceeds_temp_runner_max_age` is an explicit
  `kind.is_temp()` **allowlist**, exactly like
  `process::job::should_assign_to_ephemeral_job` — never `!is_primary()`.
  `RunnerKind` is `#[non_exhaustive]`; a variant added later must default to
  *not reaped*. Getting that inverted was the 2026-07-27 incident.
- **The bound lives in `manager::reap_stale_test_runners` only.** The other
  sweeper (`main::reap_stale_test_runners` →
  `routes::runners::purge_stale_test_runners_core`) stays strictly
  liveness-based (`port_alive => continue`): it has no `created_at` input, no
  kill ladder for a live process, and it also backs the operator-facing
  `POST /runners/purge-stale`, whose contract is "remove runners whose processes
  are no longer alive".
- **Age is measured from `RunnerState::started_at`, not from the spawn
  request.** `ManagedRunner::created_at` starts when `spawn_test` reserves the
  placeholder, which on a cold `spawn-test {rebuild:true}` is 40-50 min before
  the child ever runs. `manager::resolve_temp_runner_age` prefers `started_at`,
  falls back to time-since-first-seen when it is absent or in the future (clock
  skew), and the kill log names which clock it used. The configurable floor
  (3600s) sits above the measured cold-build ceiling as a second, independent
  guard against the same mistake.
- **`protected: true` does NOT exempt a temp runner from the age bound.** Every
  temp runner is created `protected: true` (it is not an operator opt-in), so
  honouring the flag here would make the bound inert for 100% of its intended
  targets — a veto keyed on a value nothing ever varies. The flag continues to
  mean what it always meant (no stop/restart by smart rebuild, watchdog, AI
  session, or loop). If a per-runner age exemption is ever wanted, it needs its
  own opt-in field, not this one. The kill log states this inline so an operator
  who clicked "protect" is not left guessing.

## Per-instance settings (runner registry isolation)

The runner registry + AI config persist to a **per-supervisor-instance** path, NOT a flat file. `settings::settings_path` returns:

```
<dev_logs_dir>/instances/<instance-key>/supervisor-settings.json
```

where `<instance-key>` = `<project-dir-basename>-<8-hex>`, the 8-hex being a stable SHA-256 of the **canonicalized absolute `project_dir`** (best-effort canonicalize; never panics). The basename is human-readable, the hash is collision-proofing for two same-named project dirs under different parents. Examples: the live instance → `qontinui-runner-<hash>`; an isolated E2E worktree → `qontinui-runner-wt-e2e-<hash>`. **Logs stay shared** in `.dev-logs/` (intentional, operator-friendly); only mutable STATE is namespaced.

**Why:** `dev_logs_dir` is `project_dir.parent().parent()/.dev-logs`, so a test supervisor under `D:\qontinui-root\qontinui-runner-wt-e2e\src-tauri` computed the same grandparent `.dev-logs` as the live instance and its runner registrations bled into (and persisted in) the live `:9875` registry (observed 2026-06-05).

**Legacy migration (one-shot, best-effort):** on first `settings_path` call, if no per-instance file exists but the legacy flat `<dev_logs_dir>/supervisor-settings.json` does, it is **copied** into the per-instance path — but ONLY when this instance's basename is the historical default `qontinui-runner` (the legacy file's contents belong to the live instance). Every other instance starts with a **fresh empty registry** rather than inheriting the live one's runners (inheriting is exactly the bug). The legacy file is left in place (older binaries keep reading it) with a `supervisor-settings.json.migrated-to-<key>` breadcrumb marker next to it. So on first post-deploy boot the live instance KEEPS all its runners via this migration.

## Architecture

Standalone Axum HTTP server:
- **Parallel build pool** (machine-derived slot count, capped at 3, each with isolated `CARGO_TARGET_DIR` and a per-slot `CARGO_BUILD_JOBS`)
- **Temp runner spawning** for testing code changes
- **Named runner spawning** for persistent runners from the latest build
- **Runner lifecycle** start/stop/restart/protect for temp and named runners
- **Health cache** observes service port availability for the dashboard
- **Log capture** with SSE streaming and circular buffer
- **Expo process management** start/stop/monitor Expo/React Native dev server
- **Velocity system** HTTP span tracing, P50/P95/P99 latency, endpoint analysis
- **Evaluation system** test prompts with 6-dimension scoring and ground-truth comparison
- **React dashboard** SPA web UI at `GET /` for visual monitoring and control
- **Proxies** GraphQL, UI Bridge, and runner-api forwarded to port 9876
- **Diagnostics** build/restart event tracking
- **Supervisor bridge** UI Bridge relay for the dashboard's own webview
- **AI provider/model config** for evaluation and velocity (not for debug sessions)

## Building & Running

```bash
cargo build                    # Build debug binary
cargo check                    # Type-check only
cargo fmt                      # Format code
cargo clippy -- -D warnings    # Lint

# Basic start
./target/debug/qontinui-supervisor -p ../qontinui-runner/src-tauri

# Start with Expo dev server management
./target/debug/qontinui-supervisor -p ../qontinui-runner/src-tauri --expo-dir ../qontinui-mobile
```

## CLI Flags

| Flag | Description |
|------|-------------|
| `-p, --project-dir` | Path to `qontinui-runner/src-tauri` (required) |
| `-w, --watchdog` | Enable health monitoring + **both** auto-restart arms for the primary: crash-only (see "Crash-only ambient watchdog") and serving (see "Serving watchdog"). Implies `--auto-start`. One flag, one operator intent ("supervise the primary"); the two arms have **separate** kill-switches: `QONTINUI_SUPERVISOR_NO_CRASH_RESTART=1` and `QONTINUI_SUPERVISOR_NO_SERVING_RESTART=1`. |
| `-a, --auto-start` | Start runner on supervisor launch |
| `--expo-dir` | Path to Expo/React Native project directory |
| `-l, --log-file` | Append the in-memory log buffer to this file (persistent supervisor log; size+age rotated, see "Persistent Logs"). Overrides `<log-dir>/supervisor.log`. |
| `--log-dir` | Directory for persistent log files. Writes `<log-dir>/supervisor.log` plus one `<log-dir>/<runner-id>.log` per managed runner (tees runner stdout/stderr). Directory is created on startup. Every file is size+age rotated with a retained-segment cap. |
| `--port` | Supervisor HTTP port (default: 9875) |
| `--no-prewarm` | Disable post-startup `cargo check` slot pre-warming (also `QONTINUI_SUPERVISOR_NO_PREWARM=1`) |
| `--temp-runner-display` | Linux: `DISPLAY` handed to temp AND named runners when the supervisor's env has none (also `QONTINUI_SUPERVISOR_TEMP_DISPLAY`; the flag wins). Without a display, a temp or named spawn is refused with `no_display`. |
| `--primary-build-profile` | `release-checked` (default) or `dev`: the cargo profile the PRIMARY is built and resolved in (also `QONTINUI_SUPERVISOR_PRIMARY_BUILD_PROFILE`; the flag wins; an unrecognised env value is ignored with a WARN). Temp and named runners are always `dev`. See "Primary build profile". |

## Primary build profile

Plan `2026-10-19-primary-runner-is-a-debug-build-and-nothing-shows-it`, Phase 5;
code in `src/build_profile.rs` and `src/process/primary_start.rs`. The primary
is built and resolved in the `release-checked` profile (release optimization,
debug assertions and overflow checks ON — the plan's Phase 3 specification for
the runner workspace) unless `dev` is opted into. Temp, named and slot builds
stay on `dev`, unchanged.

- **The runner tree must declare the profile.** Only on the path that is about
  to build, and before any worktree prep or frontend build, `primary_build`
  checks the EXACT tree it will compile: for origin/main a `git fetch` with a
  deadline (`QONTINUI_SUPERVISOR_GIT_FETCH_TIMEOUT_SECS`; one that does not
  complete is named in the cause, since the check then read a possibly stale
  local `origin/main`), `origin/main` resolved ONCE to a sha,
  `git show <sha>:Cargo.toml`, and the worktree prepared at that same sha with
  no further fetch of the runner repo (this build's schemas fetches carry the
  same deadline; a spawn-test waits its fetches out; the live tree's `Cargo.toml` otherwise). A tree with no
  `[profile.release-checked]` makes the optimized build unavailable with that
  cause named — never a cargo error mid-build.
  Lock order, the same for every caller: `origin/main` spawn container →
  primary build lock → pool permit. The container comes first because a
  primary rebuild takes it before its stop (see "Primary rebuild builds
  origin/main by default"); holding it keeps every pruner sweep off the tree.

- **Its own target dir, never a slot.** Primary builds (a primary
  `restart {rebuild:true}`, or a primary start with nothing startable) run
  `cargo build … --profile release-checked` with
  `CARGO_TARGET_DIR=target-pool/primary/` under the pool's permit semaphore,
  serialized by their own lock, and never move `last_successful_slot`. The
  sidecar roster is built in the same profile, into
  `target-pool/primary/release-checked/`. The no-progress watchdog probes that
  dir, not `debug/`.
- **Per-profile LKGs:** `target-pool/lkg/<profile-dir>/` with `profile` in
  `lkg.json`. A legacy flat `target-pool/lkg/lkg.json` (no `profile`) reads as a
  `dev` LKG and is never re-labelled; temp runners' `use_lkg` reads the dev LKG,
  the primary's `use_lkg` bias reads its own profile's.
- **Resolution** (`manager::resolve_source_exe_detailed(state, profile)`): `dev`
  resolves the pool exactly as before; `release-checked` resolves
  `target-pool/primary/release-checked/` (origin `primary_build_dir:release-checked`),
  adopting a newer vouched `target/release-checked/` local build, and NEVER a
  `debug/` artifact.
- **With nothing startable** (`primary_start::prepare_optimized_primary`):
  - an **unattended** start (`--auto-start` boot, crash or serving watchdog)
    starts the `release-checked` LKG if there is one, else the newest DEV
    artifact (the dev LKG, else a dev slot exe whose provenance is not
    `override`), announced at ERROR (`DEBUG PRIMARY FALLBACK: …`, origin
    `lkg_fallback:dev` or `slot-N`, `/health` resolved `dev` ≠ configured), and
    kicks ONE background `release-checked` build so the next start finds one.
    On a COLD box with nothing at all to start it builds in the foreground,
    since nothing else could be started (a serving-watchdog restart still has
    its wedged primary up; it is stopped only after the build);
  - an **operator** start builds from `origin/main` in the foreground; if that
    fails it takes the `release-checked` LKG, else refuses and names why. It
    never falls back to `debug/`.
  - Every such build runs in its own task (`primary_build_detached`), so a
    synchronous door (`POST /runner/restart` without rebuild,
    `POST /runners/{id}/restart`, `POST /runners/{id}/start`) whose client
    disconnects does not cancel it. The dropped restart itself ends there:
    nothing was stopped, and its `restart_requested` latch comes off
    (`CleanupIfDropped`). It runs BEFORE the start takes the runner's lifecycle
    lock, so a stop is never held up by a build, and a stop asked during the
    build wins (the start is superseded, the restart abandoned).
  - Both restart doors file a no-rebuild restart that will build as a
    `build`-kind dev action (`cold_build=true`), decided after an explicit
    `use_lkg: true` pin, which builds nothing.
- **A restart prepares before it stops** (`manager::restart_after_gate`): for an
  optimized primary the rebuild (if asked) and the start decision above run
  FIRST, the readiness gate is asked again when either built, and the decision
  is handed to the start as a value (`StartExe`). The old process is stopped
  only once something startable exists, so a failed build or a refusal leaves
  the running primary untouched. An exe that has gone missing, or a local build
  the identity gate refuses, is found before the stop too.
- **An LKG pin is a value too.** `POST /runner/restart` `use_lkg` (and the risk
  bias) passes `exe_pin` to `manager::restart_runner`; it never writes the
  runner's shared `source_exe_override`, so it cannot outlive its restart or
  disturb an overlapping one. It skips the preparation: the pin decides the
  artifact, and a missing pin fails the start.
- **Prewarm** warms `target-pool/primary/` FIRST (`cargo check --profile
  release-checked`) when the live tree declares the profile, holding the
  primary build lock (try, never wait) for that one prewarm only. The
  primary's sidecar build also carries `qontinui-git-credential` (checked
  after the build like the roster); the helper otherwise falls back to the dev
  `target/debug/` one. `reap_stuck_build_slots` visits the primary dir too.
- **Visible while building:** a primary build holds one pool permit, so
  `GET /builds` lists it as `primary_build_dir` (`label: "primary"`, id 255,
  counted in `active_builds`), the resource sample counts it busy, and its log
  is at `/builds/255/log[/stream]`. `GET /health` `build.lkg_release_checked`
  and `GET /builds` `lkg_release_checked` serve the release-checked LKG.
- **Identity:** the primary's orphan-scan and stop identity covers its copy in
  every profile dir, so a primary started from `target/debug/` before the
  switch is still the operator's.
- **Announced:** one INFO line at start (`primary build profile: release-checked
  (default)` | `dev (opt-in via <source>)`, plus a WARN for a dev opt-in);
  `/health` `primary_build_profile` `{configured, configured_dir, source,
  resolved, resolved_fallback, observed, matches_configured}`; and every
  `runners[]` row's `build_profile`, read from the runner's own `/health`
  `buildProfile`. `null` is UNKNOWN (a runner predating the field), never
  `debug`.
- **Staleness and the dashboard follow the primary's profile.** `/builds`
  `origin_main_drift` (and its probe) is computed for the LKG of the
  CONFIGURED primary profile (`BuildPool::primary_lkg_sha`), not the dev LKG
  temp-runner builds advance; with no such LKG sha recorded the probe reads
  `pending`, or `superseded_lkg_moved` when an earlier reading is cached. On the primary row the dashboard badges an observed profile that
  differs from `/builds` `primary_build_dir.profile`, and for a
  `release-checked` primary it ignores `pool_behind_local_build` (the primary
  runs no slot) and shows `lkg_release_checked`.

## Serving-watchdog environment

| Variable | Default | Description |
|----------|---------|-------------|
| `QONTINUI_SUPERVISOR_NO_SERVING_RESTART` | unset | `1` disables serving restarts entirely, leaving the crash arm alone. This is the off-switch — the threshold below is **not**. |
| `QONTINUI_SUPERVISOR_SERVING_RESTART_AFTER_SECS` | `300` | How long a runner holding its port must have been silent, since its last answer or this spawn's start, whichever is later, before a serving restart is considered. Clamped to `[60, 86400]`; `0` clamps **up** to 60, it does not disable. The 60 s floor is the wedge escalation (30 s) plus one full readiness probe (`READINESS_TIMEOUT` 15 s) — below it the arm could fire before the wedge was ever escalated. |

## Restarting the supervisor

THE restart path is the checked-in `scripts/restart-supervisor.ps1` — use it
instead of ad-hoc per-session PowerShell. It stops the running instance
(graceful `POST /supervisor/shutdown`, falling back to `Stop-Process`), waits
for the port to free, copies `target\debug\qontinui-supervisor.exe` to
`target\debug\copies\`, relaunches it, and polls `/health`.

```powershell
# from the repo root
.\scripts\restart-supervisor.ps1 -Build   # -Build runs cargo build first
```

It launches the copy in a **visible** window on purpose: Windows Defender's
`PowhidSubExec.B` heuristic kills hidden (`-WindowStyle Hidden` +
`-ExecutionPolicy Bypass`) launches of the unsigned exe (2026-06-05 incident).
Params: `-Build`, `-Port` (9875), `-ProjectDir`, `-LogFile`, `-Watchdog`,
`-ForceKillRunners`.

**Runner lifetime across a supervisor restart.** The primary, named, and
external runners **keep running** — they are user-owned and are never assigned
to the kill-on-exit JobObject (see "CRITICAL: Runner Lifecycle Scope"). **Temp
runners (`test-*`) are reaped**, deliberately: they are supervisor-owned and
would otherwise linger holding slot binaries. On Windows the new supervisor's
startup orphan scan adopts the survivors back into its registry, so `GET
/runners` shows correct `pid` / `running` within a few seconds of the restart.
There is no orphan scan off Windows: on Linux a surviving named runner keeps
running in its own `qontinui-runner-*.scope`, unmanaged by the next supervisor
(stop it with `systemctl --user stop <unit>`).

The script additionally refuses to proceed with **exit 4** when a non-temp
runner is running, unless `-ForceKillRunners` is passed. Keep
`-ForceKillRunners` out of any documented "normal" invocation.

**Why that guard still matters after the code fix:** a job assignment is made
by the supervisor that *spawned* the runner, and a process cannot be removed
from a Windows job afterwards. `restart-supervisor.ps1` stops the **currently
running** supervisor — so if that instance is a binary built before
2026-07-28, its job still holds the primary and stopping it still reaps.
The code fix takes effect only for runners spawned by a supervisor that
carries it; the guard covers the deploy window (and any peer running a stale
supervisor exe).

## Verifying scoped slot cleanup

`scripts/verify-scoped-cleanup.ps1` is the end-to-end proof that the build
pool's slot cleanup is territory-scoped. It plants a long-lived `cargo check`
probe in the foreign target dir and one in **every** pool slot, submits a real
`POST /runners/spawn-test {rebuild:true, async:true}`, then **polls**
`GET /build/{id}/status` and `GET /diagnostics?filter=build_kill` every 10s,
accumulating events into a run-local de-duplicated set, and asserts: the foreign
build survives and is recorded as `spared`; the probe in the slot the build
claimed is reaped with `matched_by: "env"`; the probes in the **other** slots are
untouched.

The `build_kill` filter category carries five event kinds:
`build_process_killed` and `build_kill_failed` (per-process, from the slot
sweep), `build_cleanup_summary` (one per consequential pass), and
`exe_lock_holder_killed` / `exe_lock_kill_failed` (from `free_slot_exe`'s
exe-lock path). The two `*_failed` kinds are the ones worth alerting on: a kill
that was *refused* (taskkill ran and the process survived) used to leave only a
`debug!` line, so a build would fail on a locked artifact with no queryable
trace — the exact blind spot this surface exists to remove. The harness ignores
kinds it does not assert on, so the set is additive.

The `spared` assertion compares **counts** against the number of probes planted
out of territory, and uses `build_cleanup_summary.spared_pids` only to
*strengthen* the evidence when it happens to name the foreign probe's pid.
Asserting containment would flake: `spared_pids` is a sample capped at
`PID_LIST_CAP = 5`, so on a box with ~9 concurrent sessions our probe can
legitimately fall outside it while being perfectly spared. The gap is
deliberate — see `Get-SparedPidAttribution`.

It polls rather than issuing one blocking call because
`DIAGNOSTICS_BUFFER_SIZE` (500) is shared across **all** event kinds and
filtering happens at read time: the cleanup pass emits at the *start* of a build
that then runs for 10–30 minutes, so a single read at the end can find its
events already evicted by unrelated `BuildStarted`/`Restart*` traffic — and the
eviction is invisible, because the route computes `total` after filter+limit, so
a filtered read just returns a small array. An absence-check would then report
PASS from an empty ring.

**Attribution gates every PASS, not just the FAILs.** A `build_cleanup_summary`
naming one of our slot territories is *not* evidence that **our** build ran a
pass — on this box a peer's `spawn-test` emits one routinely. So the four rows
whose evidence is an **absence** (V1-1 our probe is still alive, V1-2 no kill
event names it, V2-3 the siblings are still alive, V2-4 nobody was killed
cross-slot) gate their PASS arm on `Test-AttributableCleanupPass`: `build_slot_id`
came back **and** a summary for that claimed slot is in the bag. Missing either →
INCONCLUSIVE, with the detail naming *which* ("no pass ran at all" vs "a pass ran
but it was a peer's"). Otherwise a pass that never examined our probes would
report PASS — the same vacuity `sawAnyCleanupPass` was introduced to fix. **FAIL
arms are deliberately not gated:** a wrongful kill is a defect whoever's pass
emitted it, and V2-4 must still catch a machine-wide kill when the claimed slot
is unidentifiable. V1-3 is the one ungated row on purpose — its evidence is a
*positive* event from the code under test (a pass reporting it spared N
out-of-territory processes), so a peer's pass is still real evidence; its detail
names whose pass accounted for it.

It plants one probe per slot because slot selection is dynamic. The
**authoritative** claimed slot is the spawn-test response's `build_slot_id`
(from `BuildAttempt.slot_id`); the adjacent `build_result.slot_id` is *not* a
substitute — it is `last_successful_slot` read after the build and can name a
slot a peer finished into. When `build_slot_id` is absent the harness falls back
to inferring from the `build_cleanup_summary` events, and only from one that
actually killed something: a lone `killed: 0` summary is a peer's pass, not
ours. A claim it cannot attribute to its own build is reported INCONCLUSIVE,
never FAIL.

```powershell
# from the repo root
.\scripts\verify-scoped-cleanup.ps1 -DryRun   # connectivity + slot discovery only
.\scripts\verify-scoped-cleanup.ps1           # the real run
.\scripts\verify-scoped-cleanup.ps1 -Cleanup  # sweep leftovers after a hard kill
```

**A failed submission does not hold the pool for 40 minutes.** If the
`POST /runners/spawn-test` never yields a submission id (503 `build_pool_full`,
a 400, a supervisor restart mid-call, or a 2xx carrying neither `submission_id`
nor `build_id`) there is nothing to poll to a terminal state — `build_state`
stays `unsubmitted` and the terminal-state `break` is unreachable — so the loop
would otherwise run out the whole `-BuildTimeoutSec` while its probes hold the
cargo build lock on every pool slot **and** `-ForeignTargetDir`, stalling every
peer's `spawn-test`. `Get-PollDeadline` bounds that case to two poll intervals:
the harness names the submission failure, records a `SUBMIT` INCONCLUSIVE
assertion, tears down, and exits 3. The submitted case is unchanged.

**Runtime 10–30 minutes** — that is the compile itself; every HTTP call is now
short. `-BuildTimeoutSec` (default 2400) bounds the poll loop, and
`-ProbeLifetimeSecs` auto-derives to `-BuildTimeoutSec + 600` so a probe can
never expire before the telemetry is read. `-SkipV1` (foreign-survives half) and
`-SkipV2` (reap + sibling-isolation half) re-run one half alone after a failure.
Exit 0 = all assertions passed, 2 = a real scoping defect, 3 = inconclusive (no
cleanup pass ran, a pass ran but was a peer's and so is not attributable to our
build, the spawn-test submission failed, or a probe exited early — re-run),
1 = the run could not be performed.

**A leaked temp runner also exits 3, and says so.** Teardown runs in `finally`,
i.e. after the assertion table is printed and after the exit code is decided, so
a teardown failure used to be structurally invisible: on 2026-08-09 the harness
left a temp runner running and still printed "all assertions PASSED" and exited
0 (the cause was a 415 on the stop call, fixed client-side in #138 and
server-side in `OptionalJson` — see "Optional request bodies"). Teardown now
**proves the stop by re-reading `GET /runners`** rather than trusting the 200,
records each survivor on a ledger, prints a `TEARDOWN LEAKED` block naming the
exact stop command per runner, and escalates 0 → 3. Escalation only: a FAILED
assertion (2) or an aborted run (1) outranks a leak and is never demoted. Three
leak classes are distinguished — still listed after the stop; the confirming read
failed so the outcome is **UNKNOWN**; or the runner never appeared while the
build never reached a terminal state, so the supervisor may still spawn it after
the script exits.

Teardown also stops **the runner id the spawn response named** (`id` on the
async 202, assigned at port reservation before the build), not just the
snapshot diff. A failed pre-spawn baseline `GET /runners` therefore no longer
disables runner teardown entirely — it only disables the diff, which stays
unsafe without a baseline because every peer's runner would look new.

Probes are launched as the **real toolchain `cargo.exe`** resolved via `rustup
which cargo`, never `~\.cargo\bin\cargo.exe` — that is a 0-byte symlink to
`rustup.exe`, and the proxy does not `exec`, so launching it yields a process
named `rustup.exe` that neither the harness's liveness check nor the reaper
(which enumerates only `cargo.exe`/`rustc.exe`) will ever name. The script
asserts the spawned process image is `cargo.exe` and aborts loudly if not.

**Blast radius.** While it runs, every pool slot **and** `-ForeignTargetDir`
(default: the supervisor's own shared `target\`) is lock-held by a probe, so a
peer's `spawn-test` or `cargo build` blocks behind it; `POST /diagnostics/clear`
is global state. Ctrl-C is far safer than it was — the longest uninterruptible
window is now one 10s poll sleep rather than a 40-minute blocking call, so
`finally` runs and teardown happens. Every plant is still recorded in
`%TEMP%\qontinui-verify-scoped-cleanup\last-run.json` as it happens; run
`-Cleanup` to sweep a leak after a hard kill (probes also self-expire after
`-ProbeLifetimeSecs`). `-Cleanup` will **not** kill a recorded pid whose
`StartTimeIso` is missing — an unverifiable identity could be a peer's build
that inherited the pid. That posture applies to **in-session teardown** too, so
a probe whose `Process.StartTime` was unreadable at plant time is left running
until it self-expires; teardown now reports how many pids it had to leave
behind (and what is running on them) instead of leaking them silently.

**Preflight discovery has no defaults.** The runner repo comes from `GET
/health` → `supervisor.project_dir` and the pool size from `GET /builds` →
`pool_size` (retried, because that route flakes); if neither answers, the run
**aborts** rather than assuming one, and every run prints the provenance of both
(`source: ...`). A guessed pool size that is too low silently narrows V2-3 to
fewer slots than the pool really has, so the run reports PASS having never
looked at the slot where a cross-slot kill would show. Declare them with
`-RunnerRepo` / `-PoolSize` (or `QONTINUI_SUPERVISOR_BUILD_POOL_SIZE`) when the
supervisor cannot.

That route flakes because it *used* to run `git fetch` inline — see
"`/builds` must not run git" below, which removes the cause the retry works
around.

Pure decision helpers, and teardown's build-script sweep against mocked
processes, are unit-tested in
`scripts/verify-scoped-cleanup.Tests.ps1` (`Invoke-Pester`). The harness is
Windows-only and can never run on the `ubuntu-latest` gate, so everything it
string-matches is pinned by CI-enforced Rust tests: `"env"` / `"sysinfo"` and
the `KilledProcess` fields in `src/process/slot_territory.rs`; the
`{timestamp, kind, data}` envelope plus `slot_id` / `territory` / the
`build_kill` filter category in `src/diagnostics.rs`; and `pool_size` on the
`GET /builds` body in `src/routes/runners.rs`
(`list_builds_emits_the_pool_size_the_harness_refuses_to_run_without`) — that
one became a **hard** dependency when the fallback was deleted, since a rename
now aborts every run at preflight while the Rust suite stays green.

## Persistent Logs

The supervisor keeps only the last 500 log entries (configurable via `QONTINUI_SUPERVISOR_LOG_BUFFER_SIZE`, ~30 min of activity at default) in its in-memory circular buffer, which is not enough to diagnose a crash-loop after the fact. Pass `--log-dir` (or `--log-file`) to tee every entry into an append-only file on disk.

**Recommended defaults:**

- Windows: `%LOCALAPPDATA%\qontinui-supervisor\logs\` (e.g. `C:\Users\<you>\AppData\Local\qontinui-supervisor\logs`)
- Linux: `~/.local/state/qontinui-supervisor/logs/`
- macOS: `~/Library/Logs/qontinui-supervisor/`

**Usage:**

```bash
# Windows (PowerShell)
./target/debug/qontinui-supervisor -p ../qontinui-runner/src-tauri --log-dir $env:LOCALAPPDATA\qontinui-supervisor\logs

# Linux/macOS
./target/debug/qontinui-supervisor -p ../qontinui-runner/src-tauri --log-dir ~/.local/state/qontinui-supervisor/logs
```

**Files written:**

- `<log-dir>/supervisor.log` — every entry that also goes through the in-memory buffer (supervisor events, build output, expo, runner log lines routed through `state.logs.emit`).
- `<log-dir>/<runner-id>.log` — one file per managed runner, capturing that runner's stdout+stderr tee'd from `spawn_stdout_reader`/`spawn_stderr_reader`. Per-runner files are opened on `ManagedRunner::new_with_log_dir` (at startup, on `POST /runners`, or when a `test-*`/`named-*` runner is spawned).

**Format:** `<rfc3339-millis> [source] [LEVEL] <message>` — one line per entry, same content as the in-memory SSE stream.

**Precedence:** `--log-file <PATH>` overrides the default `<log-dir>/supervisor.log` location but does NOT affect per-runner files; for per-runner files you must set `--log-dir`.

**Rotation is built in** (`log_capture::RotatingLogFile`). Every capture file
— `supervisor.log` and each per-runner `<runner-id>.log` — rolls over to
`<stem>.<YYYYMMDDTHHMMSSmmmZ>-<nnn>.<ext>` before it would exceed **64 MiB**, or
once the live segment has been open **24h**, whichever comes first; the **5**
newest rolled-over segments are retained and older ones are deleted. That is a
~384 MiB ceiling per log. Both parts of the rotated name are fixed-width so a
lexicographic sort is a chronological sort — which is what makes pruning delete
the OLDEST segment rather than an arbitrary one.

**Why it is in-process and not left to logrotate.** It wasn't bounded at all,
and `.dev-logs/primary.log` was measured at **1.85 GB** on 2026-08-30 after a
wedged runner spent ~14h flooding it. "Rotate externally" is advice nothing on
this fleet was following, on a box where every build slot shares the disk.

| Knob | Default | Clamp |
|---|---|---|
| `QONTINUI_SUPERVISOR_LOG_MAX_BYTES` | 67108864 (64 MiB) | [1 MiB, 8 GiB] |
| `QONTINUI_SUPERVISOR_LOG_MAX_AGE_SECS` | 86400 (24h) | [60, 2592000] |
| `QONTINUI_SUPERVISOR_LOG_MAX_RETAINED` | 5 | [1, 100] |

There is deliberately **no** value that disables rotation — unbounded growth is
the defect, not a supported configuration.

Details that are load-bearing rather than incidental:

- **An already-oversized file rolls on the first line written.** `written` is
  seeded from the file's length at open, so a restart onto a 1.85 GB file does
  not append to it for another day.
- **Rotation renames, never truncates**, and the age clock is a monotonic
  `Instant` taken when THIS process opened the file — so a wall-clock
  correction cannot make a segment immortal or roll every line. A supervisor
  restart starts a fresh age window; the size bound is what caps disk.
- **An empty segment never rolls**, or an expired-but-idle log would mint one
  empty file per line and evict the real history through the retained cap.
- **A line longer than `max_bytes` is written whole.** Truncating a log line
  corrupts the record to honour a bound whose purpose is disk, not tidiness.
- **Pruning only ever touches this log's own segments** (same directory, same
  `<stem>.` prefix, same `.<ext>` suffix, never the live file), so one runner's
  rotation cannot delete another's log.
- **Every failure is best-effort and reported once per segment**, on stderr —
  a `tracing::warn!` here can be captured back into the supervisor's own log
  buffer and recurse into this very writer.

Out-of-process `copytruncate`-style rotation still works alongside it (files are
opened `O_APPEND`); rename+signal style rotation does not, and is now
unnecessary.

**Best-effort:** a missing/unwritable log path logs a warning once and continues — persistent logging never blocks supervisor startup.

## API Endpoints

### Health & Dashboard

| Method | Path | Description |
|--------|------|-------------|
| GET | `/` | React SPA dashboard |
| GET | `/health` | Comprehensive status (runners, build, expo). The top-level `runner` block and every `runners[]` row carry `liveness` / `last_seen_responding_at` / `port_open` — **read `liveness`, not `running`**, see "Liveness". `supervisor.built_from_sha` is **the commit THIS supervisor binary was compiled from** — a bare lowercase-hex git sha (the full 40 characters for any build that read it from git; a 7-40 char unambiguous prefix is accepted only from a build-env override), or `null` when the build could not establish one (`null` = UNKNOWN, never "clean"). Stamped by `build.rs` at compile time, so it describes the running binary and not whatever the checkout says now. Feed it straight to `git merge-base --is-ancestor <fix-sha> <built_from_sha>` to answer "is the running supervisor newer than fix X?". `supervisor.built_from_dirty` (`true`/`false`/`null`) is a **separate** field so the sha never needs de-suffixing; `true` makes the sha a lower bound, and `null` means the dirtiness could not be measured at all — never "clean". Do NOT confuse it with the adjacent `buildId`, which is the **runner's** and is an ISO timestamp — and note the runner's own `/health` spells that same name as `<sha>-<epoch-ms>`. `supervisor.attribution_epoch` is the epoch this binary stamps on every dev-action snapshot, and `supervisor.dev_action_ingest` counts this process's snapshot deliveries (both: see "Dev-action trials"). `runner_isolation` is `{mechanism: "systemd-scope"|"unknown"|"none", reason}` — on Linux, whether user-owned runners this supervisor spawns leave its cgroup into their own transient `qontinui-runner-<id>-<ts>.scope` (`process::systemd_scope`); `unknown` until the systemd preflight has answered. It is supervisor-wide, never proof about one runner — read that runner's own `/proc/<pid>/cgroup`. |
| GET | `/health/stream` | SSE stream of real-time health data |
| POST | `/supervisor/restart` | Self-restart supervisor (user-owned runners — primary, named, external — are left running; temp runners are reaped). Spawn-and-exit: the replacement process is spawned, the shutdown is latched so in-flight handlers get a window to answer, then `std::process::exit(0)`. **Temp runners, per platform:** on Windows that exit closes the kill-on-exit JobObject handle, which reaps every **assigned** (temp) runner; off Windows the job is a no-op stub, so the one-shot shutdown sweep (`process::shutdown_sweep`, bounded ~2.5 s) stops them between the latch and the exit. The latch happens only AFTER the replacement spawn succeeds — latching first would turn a failed restart into an outage. **Refused with 409** (`SelfRestartRefused`) when this supervisor is the MAIN process of its own systemd service (how `supervisor-verbs.sh start` runs it on Linux once plan `2026-11-04-linux-dev-supervisor-dies-with-its-launcher-and-orphans-its-temp-runners` Phase 2 lands), or when that cannot be read: the replacement would be spawned into the same unit and killed with it. Restart such a supervisor with that verb's `stop` and then `start`. |

### Runner Management

| Method | Path | Description |
|--------|------|-------------|
| GET | `/runners` | List all runners with status. **Read `liveness`, not `running`** — see "Liveness" below. Each entry carries **commit-based build provenance** for the exe it is actually running: `build_sha` (full 40-char SHA), `build_source` (`live_tree`/`origin_main`/`override`), `build_source_root`, `build_built_at`. `null` = unknown provenance (never started by this supervisor, or a legacy artifact with no sidecar) — do NOT read it as "current". Prefer these over the adjacent `stale_binary`, which is an **mtime** comparison and is blind to commit staleness. On Linux each entry also carries `isolation` (the last spawn's verdict: `{mechanism, unit?, reason?}`, null when this supervisor never started it) and `isolation_unit` — the RUNNING runner's own scope, the full unit name ending in `.scope` (`systemctl --user stop <isolation_unit>` stops it), null otherwise. |
| POST | `/runners` | Add a runner config to the registry. A name colliding with a registered runner's (sanitized and case-folded, as for spawn-named) is refused **409** `name_collision`; so is a settings row that collides (`settings::add_runner` returns the refusal and writes nothing). A settings file written before this can hold a colliding pair: startup warns once per pair, and `DELETE` on one of them reaps only its id-keyed state (instance root, WebView2 profile) while the other is registered. `DELETE` removes the settings row first (never for a temp runner; a failed removal answers 500 with nothing reaped and the entry kept), then reaps, then drops the registry entry, so the name stays held, and a same-named spawn is refused 409, until its tree is gone. Every settings writer refuses a settings file that exists but does not parse rather than saving an empty list over it, and every settings load-modify-save holds one process-wide mutex (`settings::settings_rmw_lock`). |
| POST | `/runners/spawn-test` | Spawn ephemeral test runner on next free port (9877-9899). Body: `{rebuild?, use_lkg?, wait?, wait_timeout_secs?, requester_id?, queue_timeout_secs?, git_ref?, worktree_path?, from_working_tree?, frontend_only?, async?, paired_profile_id?, extra_env?, fresh_device_identity?}` (`fresh_device_identity: true` — no projected identity or pairing, a `device_identity` block in the response; see the instance-root section). **`rebuild: true` builds a supervisor-owned `origin/main` worktree by default**, NOT the shared working checkout. Returns `{id, port, api_url, ui_bridge_url, build_id, source, build_sha, build_source_default, build_source_warning}` plus `used_lkg`/`lkg` when `use_lkg: true`. See "Build provenance: spawn-test builds `origin/main` by DEFAULT" and "Last-known-good (LKG) fallback for agents" below. Auto-cleaned on stop. |
| POST | `/runners/spawn-named` | Spawn persistent named runner. Body: `{name, rebuild?, port?, wait?, wait_timeout_secs?, protected?, queue_timeout_secs?, extra_env?, paired_profile_id?, fresh_device_identity?}`. `extra_env` has spawn-test's contract (applied last; a `DISPLAY` there satisfies the Linux display preflight) and is persisted with the runner. `fresh_device_identity: true` spawns it under its own device id — see "`fresh_device_identity: true` makes the subject its own device" above; the response then carries `device_identity`. A default spawn projects the primary's paired state (`paired_user.json` + `auth_tokens.enc`; or the `paired_profile_id` snapshot, spawn-test's contract) into the runner's secure-storage dir at registration only (a restart never re-copies), and the response carries `paired_state`; a `fresh_device_identity: true` spawn projects none. Persisted to settings, NOT auto-cleaned. Name must not be empty, "primary", or start with "test-" (400). A name that collides with a registered runner's is refused **409** `{error: "name_collision", message, existing_id, sanitized_name}` before anything is reserved: names are compared sanitized (`[A-Za-z0-9-_]`, everything else `_`) and case-folded (`process::instance_name_collision_key`), because two such runners would share one `instance-<name>` app-data tree. The primary holds no name (it keys no such tree). A colliding persisted settings row is refused the same way (an unreadable settings file answers 500) under the reservation lock, before anything is built or started (`settings::refuse_persisted_name_collision`); the post-start `settings::add_runner` stays the final authority. That check covers this supervisor's registry only, while the trees sit in per-user data dirs another supervisor or a hand-launched runner may share, so a spawn refused after its start (a start failure, a settings-row collision, the frontend refusal) reaps its id-keyed state plus only the `instance-<name>` trees its own start created; a tree that existed before the start is kept (`manager::reap_refused_spawn_instance_state`). When its stop fails, nothing is reaped and the entry stays registered (stop it and `DELETE` it). Returns `{id, port, api_url, ui_bridge_url}`. |
| GET | `/runners/spawn-test/in-flight` | The spawn-test builds running right now, each with the `id` + `port` reserved for it plus `build_id` / `logs_url` / `stop_url` and its dev-action's fields (`action_id`, `outcome_url`, …). Optional `?requester_id=` narrows to one caller. **Recovery for a lost spawn-test answer** — see "A lost spawn-test answer" below. |
| POST | `/runners/purge-stale` | Remove runners whose processes are no longer alive. Optional body `{requester_id?}` scopes the purge; a bodyless POST purges every stale test runner. |
| DELETE | `/runners/{id}` | Remove a runner from the registry. **409** `RunnerLifecycleBusy` while a start or a stop holds it. |
| POST | `/runners/{id}/start` | Start a runner. Mints a `spawn` dev-action trial on it (its fields in every response after the mint, a failed start's included; `action_id` on its spawn ring entry; the start's terminal result recorded on it); an unknown id is a 404 that mints nothing. |
| POST | `/runners/{id}/stop` | Stop a runner. Optional body `{force?}`; a bodyless POST is fine (see "Optional request bodies" below). **`force` is the restart-readiness override** — see "The restart-readiness gate". |
| POST | `/runners/{id}/restart` | Restart a runner. Body `{rebuild?, source?, force?, from_working_tree?, handoff?}` — every field defaults but **the body itself is required** (this route takes `Json`, not `OptionalJson`, unlike `/runners/{id}/stop`), and unknown fields are **rejected** rather than ignored, so a misspelled `from_working_tree` is a **422** (axum's `JsonDataError`, not the hand-rolled 400 the spawn-test alias guard returns) and never a silent revert to origin/main. **`force` is the restart-readiness override** — see "The restart-readiness gate". **`handoff` (default `false`) forwards the handoff intent** — see "Handoff restarts". **`from_working_tree` defaults to `false`**, so a rebuild of the PRIMARY through this route compiles a fresh `origin/main` worktree; it is inert for named/temp runners, which build the live tree regardless. The **build source** then matches `POST /runner/restart`, but the two doors are not otherwise equivalent: both mint a dev-action trial (`build` with `rebuild: true`, `restart` without, through the one helper `dev_action::mint_action`, and both bodies carry `action_id` — on this route's rebuild 202 it reads `null` when the id names no runner, which mints nothing, and the no-rebuild arm answers that case with a plain 404), but only the singular route acts on the risk prediction (LKG bias), optionally waits for the runner to bind its port, and attaches `origin_main_drift` to the recorded outcome — and that last one only on the **escape-hatch** (live-tree) rebuild, since an origin/main worktree is at origin/main by construction and the default path deliberately records `null`. The readiness gate is shared (it lives inside `restart_runner_by_id`), so the safety half is the same; the observability is not. `rebuild: true` returns **202** `{status:"rebuilding", build_id, poll, build_source, action_id, states_active, predicted, expectations_basis, risk, outcome_url}`; `build_source` (`origin_main` \| `live_tree`) names the tree the rebuild selects and is `null` when the id names no registered runner — see "The 202 says which tree". |
| POST | `/runners/{id}/rebuild-and-restart` | Build the **live tree** (the old runner keeps serving) → stop → start any **non-primary** runner, **detached**. Body `{source?, force?, handoff?, wait?, wait_timeout_secs?}` — every field defaults but **the body itself is required** (`Json`, not `OptionalJson`), and unknown fields are **rejected** (422); `force` is the restart-readiness override, `handoff` the handoff intent (see "Handoff restarts"). Refuses the primary. Returns **202** `{status:"rebuilding", build_id, submission_id, poll:"/builds", build_source, action_id, …}` — `build_source` is `live_tree`, or `null` when the id names no runner or the primary (and then `action_id` is `null` too: only a build that can run mints a `build` trial) (see "The 202 says which tree"). Poll `GET /build/{id}/status` for the terminal outcome. |
| POST | `/runners/{id}/protect` | Toggle protection on a runner |
| POST | `/runners/{id}/watchdog` | Control watchdog for a specific runner |
| GET | `/runners/{id}/logs` | Log history for a specific runner |
| GET | `/runners/{id}/logs/stream` | SSE log stream for a specific runner |
| GET/POST | `/runners/{id}/ui-bridge/{*path}` | Proxy UI Bridge requests to a specific runner |

### Liveness — read `liveness`, not `running`

Served on **`GET /runners`, `GET /health` (the top-level `runner` block AND
every `runners[]` row) and the SSE health stream** — the same object, the same
value, from the same refresher tick. Every row carries it as an **additive**
field beside the pre-existing `running` / `api_responding` / `pid`, which keep
their meanings and values:

```json
"liveness": { "state": "wedged", "unresponsive_since": "2026-08-30T04:11:07.918+00:00" },
"answered_this_boot": true,
"last_seen_responding_at": "2026-08-30T04:11:07.918Z",
"port_open": true,
"spawn_up": false
```

| `state` | Meaning |
|---|---|
| `responding` | The API answered on the most recent probe. |
| `wedged` | **The port is held and the API is silent** — the process is ALIVE and not answering. `unresponsive_since` is when it was last seen responding. |
| `stopped` | The API is silent, the port is not held, and it HAS been seen responding before. Positive evidence of absence. |
| `unknown` | No positive evidence either way — never seen responding, or the supervisor believes it spawned a process that has not bound its port yet (`running`, or `spawn_up`: the newest spawn's pid is alive). Never read this as "stopped". |

`liveness` reads `last_seen_responding_at`, which is never cleared, so it
answers for the runner's history under this supervisor, not for the running
process. Two additive fields answer per boot:

- **`answered_this_boot`** (`RunnerState::answered_this_boot`): whether that
  stamp is at or after this boot's `started_at` (set at every spawn and at
  adoption). `null` is UNKNOWN (no boot recorded), never `false`. `wedged` with
  `false` here is a boot that has held its port and never answered, carrying a
  previous boot's stamp. The stamp is dated from BEFORE the probe that saw the
  answer, so a probe in flight across a restart, answered by the old process,
  does not count for the new boot.
- **`spawn_up`**: the third input to `liveness` (`CachedPortHealth::spawn_up`,
  measured only when the API is silent and the port free). `true` is a spawn
  alive that has not bound its listener; it reads `unknown`, and the restart
  readiness gate still answers `NotRunning` for it, exactly as for `stopped`.

`unresponsive_since` is `null` for every state but `wedged`; the key is always
present, and `state` is always a string, so a consumer never branches on the
JSON type to read the verdict.

**Why this exists.** `running` is a two-state answer to a three-state question,
and it answered "healthy" for a runner that was neither. On 2026-08-30 the
primary sat alive for ~14h with 26178s of CPU, holding `:9876` and accepting
TCP connections it never replied to (3x30s, 0 bytes); the mobile "Account
Usage" widget errored and every liveness check on the box reported the runner
healthy, because they all read `running`. `RunnerState::liveness` had
classified it correctly since Phase 3b and the health refresher was already
escalating it (`RUNNER WEDGED: port is held but the HTTP API has not answered
for Ns`) — the classification simply never reached this response.

**It is not a second liveness system.** All three inputs (`port_open`,
`api_responding`, `spawn_up`) come from the same `managed.cached_health` snapshot the
health refresher wrote, so every surface, and the escalation log, cannot
disagree. A runner the refresher has not reached yet reads `unknown` — on the
SSE path a missing snapshot (first ticks after boot, a contended lock) is
`unknown` too, never healthy.

**The dashboard renders it.** The fleet table shows a red `Wedged` badge that
OVERRIDES `derived_status`, because `derived_status` is provably wrong here:
`derive_runner_status` maps "believed up, API silent" to `starting`, so a
runner wedged for 14 hours showed a blue *Starting* pill, and a wedged primary
(whose `running` is synced down to the probe) showed a grey *Offline* one for a
live process holding its port. The header line reads `WEDGED (alive, API
silent)` instead of falling through to `stopped`. Action gating treats a wedge
as UP — Stop and Restart are offered, Start is not — because the process is
alive.

**`running` is deliberately NOT redefined.** For a supervisor-managed
(`test-*` / `named-*`) runner it is latched `true` at spawn, so a wedged temp
runner reads `running: true, liveness.state: "wedged"`; for a user-managed
runner the refresher syncs it down to the probe, so the wedged primary reads
`running: false` with the same `wedged` verdict. Either way the wedge is now
visible without reinterpreting a field existing consumers depend on.

**The stamp and the escalation are not gated on ownership.** Both
`last_seen_responding_at` and the `RUNNER WEDGED` escalation used to live inside
the health refresher's `!is_supervisor_managed` guard — which exists for the
`running` sync (a latched supervisor-managed flag must never be synced to the
probe) and has nothing to do with either. The consequence was that a temp or
named runner never received a stamp, so a held port plus a silent API
classified `(true, None) => Unknown` and `wedged` was **unreachable** for the
whole class, with no escalation logged either. A supervisor-managed runner is
exactly the kind an agent spawns and then waits on. The guard now covers only
the `running` sync and the pid rules; `health_cache`'s
`the_wedge_signal_is_not_gated_on_runner_ownership` pins it by scanning the
guard's brace span, because a prose comment saying "every runner kind" cannot
notice being moved back inside one. The escalation's reason clause is no longer
kind-aware: it says what the serving arm decided on that tick
(`serving_decision_clause`), or that no decision was evaluated.

**The escalation is keyed on the classification, not on the raw probes.** It
used to fire on `!responding && port_open`, which is BROADER than the `wedged`
verdict: with no `last_seen_responding_at` stamp that same pair classifies
`unknown`. Extending it to temp runners would therefore have reported
*"the process is ALIVE and not responding — capture a thread dump"* about
runners that had simply not finished booting, which every `spawn-test`
produces (a runner holds its port through a 30s-per-stage PG bootstrap). Both
states are still counted at 30s and re-escalated every ~5 min; they now say
what they are — `RUNNER WEDGED` at ERROR for a runner that answered before and
stopped, and a WARN naming the honest UNKNOWN (*"has held port N for Ns and has
NEVER answered its HTTP API"*) for one that never answered at all. The serving
watchdog's coord alert for that second state, and for a respawn that has not
answered during this spawn, skips a spawn still inside the first-healthy budget
(`never_answered_alert_is_due`), so a cold boot inside it posts none. A spawn no first-healthy watchdog tracks alerts once on passing the budget, and
that watchdog's kill posts `first_healthy_kill`; an adopted runner has no such budget.

**One classification bug was fixed along the way.** `RunnerState::liveness`
short-circuited on `self.running`, which is only synced to the probe for
*user-managed* runners — so a wedged temp/named runner classified as
`Responding`, the exact false-healthy the enum exists to prevent. It now takes
the API-probe observation as a parameter: the bookkeeping flag says what the
supervisor *believes it started*, only the probe says what answered. Relatedly,
`stopped` is no longer claimed while the supervisor still believes it owns a
live process — that is `unknown`, since `stopped` asserts positive evidence of
absence.

**Queue behavior for spawn-test and spawn-named:**
- **Default (blocking):** If all build slots are busy, the HTTP request holds open until a slot frees. Optional `queue_timeout_secs` bounds the QUEUE wait (permit + frontend lock, and first, for a spawn-test that builds in a managed `.spawn-<ref>` container — the default `origin/main` build or a `git_ref` — that container's lock) and returns 504 on timeout; it stops counting once the build is doing work, so it can never 504 an in-flight compile. `queue_timeout_secs: 0` means "a free slot now, else a 504 at once" — a spawn with a free permit reaches its build whenever nothing before the permit yields (the build is polled before the watcher, `biased;`, and marks `SlotHeld` the instant its permit is held; proven by tests with the disk/memory floors off and an uncontended state). **Residual:** the pre-permit disk and memory guards take a lock and emit logs while the marker still reads `AwaitingSlot`, so a contended yield there, or a memory-guard deferral, can still 504 a zero budget.
- **Every refusal gives the reserved port back.** spawn-test's placeholder entry is owned by a `PlaceholderReservation` from its insert on, released on every outcome that starts no runner (`Err`, a pre-start `Ok` refusal such as the frontend 503, a panic, a cancelled future) and disarmed only once `start_managed_runner` returns `Ok`; it removes the entry only while it is still its own `ManagedRunner` (`Arc::ptr_eq`).
- **`X-Queue-Mode: no-wait` header:** Returns immediately with **503 Service Unavailable** and body `{error: "build_pool_full", queue_position, active_builds: [...]}`, or, for a spawn-test whose managed container another build holds, `{error: "spawn_container_busy", container, holder}`.

### The restart-readiness gate

**Before the supervisor stops or restarts a runner it asks that runner whether
it is safe to**, by GETting `http://127.0.0.1:<runner-port>/restart-readiness`
(IPv4 loopback, never `localhost`). A verdict of `safe_to_restart: false`
**refuses** the operation with `409`; the long-advertised `force: true` on the
request body is the documented override. Code: `src/restart_readiness.rs`; plan
`2026-08-29-no-single-answer-to-is-it-safe-to-restart-the-runner`, Phase 3.

**What this replaced was not a weaker check — it was nothing at all.**
`manager::restart_runner_by_id` declared the parameter `_force: bool` and never
read it; `manager::stop_runner_by_id` took no force parameter; `stop_runner`'s
`_force` was dead the same way; `RebuildAndRestartRequest::force` was documented
as "currently a no-op"; and `ManagedRunner::is_protected()` was read only to
render a flag on `GET /runners`, never inside a stop/restart decision. The doc
comment on the restart handler nevertheless asserted *"Protected runners require
`force: true` in the request body."* An operator sending `force: false` got
exactly what one sending `force: true` got. The plan's "every advertised restart
protection in this fleet is inert" finding, instance 3 of 3.

**Every unknown refuses.** Unreachable, non-2xx, unparseable JSON, and JSON
missing `safe_to_restart` are all UNKNOWN — and UNKNOWN is a refusal, because
this gate is consulted precisely when the next step is destructive. `404` is
UNKNOWN too, but reported with its own message (*"THIS RUNNER'S BUILD PREDATES
the restart-readiness endpoint … This is an OLD RUNNER, not an idle one"*) so an
operator can tell an old build from a busy runner. **No error path resolves to
"safe."**

**The refusal never recommends a drain it cannot honour.** `POST /drain` acts on
the AI/task-run plane; the census that counts terminal-hosted agent sessions
explicitly exempts that plane, so a drain is a documented fast no-op for the
population most restarts destroy. With terminal sessions live the refusal says
so — *"there is NO graceful path for this plane … Do not drain and retry"* — and
names the drain as a remedy **only** when the runner itself reported a non-empty
AI plane that a drain covers. Recommending a no-op drain would manufacture the
false confidence the plan exists to destroy, carrying the runner's own
authority. Pinned by `terminal_sessions_refusal_never_recommends_a_drain`.

**Refusal bodies** are `409` with `{error, cause, runner_id, action, message,
would_be_lost: {terminal_sessions, ai_sessions}, drain, boundary, readiness,
readiness_url, override}`, plus the action fields on a no-rebuild restart, whose door
answers with it after minting a trial. A rebuild restart's refusal lands in `GET
/build/{id}/status` as a bare result, its 202 having named the action, and a stop mints
none. `cause` is `sessions_live` |
`readiness_endpoint_absent` | `readiness_unreachable` | `readiness_error_status`
| `readiness_unparseable`. On an UNKNOWN, `would_be_lost` and `readiness` are
**`null`, not zero** — the counts were never learned.

**Three exemptions, each decided from supervisor state before any probe** (an
exemption is not an error path; a failed probe is UNKNOWN and refuses):

| Skip | Why |
|---|---|
| `temp_runner` | The supervisor's own lifecycle stops `test-*` runners constantly (failed-probe teardown, frontend-stale teardown, `purge-stale`, the max-age reaper, the build-slot exe-lock breaker). Gating those would make `spawn-test` unusable and leak a zombie on every failed spawn. Note every temp is minted `protected: true`, so a protection-keyed exemption would not work here — the same reasoning the max-age reaper already records. |
| `runner_not_protected` | `POST /runners/{id}/protect {"protected": false}` is an explicit operator statement that this runner may be stopped without ceremony. **This is the only place `is_protected()` has ever participated in a stop/restart decision.** |
| `runner_not_running` | Neither tracked-running nor API-responding: no in-flight work to destroy. Both signals must be negative, because an ADOPTED runner can sit at `running: false` while alive and its `/health` is what says so. |

**Every refusal, every override, and every allow is logged with the verdict**
that produced it — refusals at `Warn`, overrides at `Error` (the override is the
louder one: it is the line that destroys work), allows at `Info`. A gate that
recorded only what it blocked could not be audited for what it let through.

The probe timeout is **15s**, sized against the tail: `/health` on a loaded box
has been sampled between 296 ms and 10120 ms, and `/restart-readiness` computes
a fresh process-table cross-reference rather than serving the 600 s census
cache. An under-sized timeout converts load into false refusals.

### Handoff restarts — `handoff: true` forwards an intent, nothing more

`POST /runners/{id}/restart`, `POST /runner/restart` and
`POST /runners/{id}/rebuild-and-restart` take `handoff: bool` (default
`false`). With `true` the runner detaches its holder-backed panes instead of
killing them, so the successor runner can adopt them (plan
`2026-10-21-graceful-runner-restart-detaches-holder-panes-instead-of-killing-them`,
D7). **The decision and the mechanism live in the runner; the supervisor only
forwards the intent and gates on the runner's answer** — it is dev-only, and
nothing a user has depends on it. Internally the flag is
`manager::CloseIntent` (`Kill` / `HandoffHolders`). What changes, and
only these:

- **The close-request carries `{"handoff":"holders"}`** as JSON. Without
  `handoff` it is the bodyless POST it always was.
- **The readiness gate reads `safe_with_handoff` instead of
  `safe_to_restart`.** Holder panes block `safe_to_restart` by design, so
  before this the only way through was `force`, which skips the question.
  `true` proceeds; `false` refuses `409 restart_refused_unsafe_for_handoff`
  (`cause: handoff_unsafe`); **absent or `null` refuses the same way**
  (`cause: handoff_verdict_absent`, `safe_with_handoff: null`) — an older
  runner that does not serve the field would also ignore the handoff body and
  kill every pane, so it is UNKNOWN, never safe. The UNKNOWN
  arm is unchanged, and `force` overrides every refusal exactly as before.
- **The `temp_runner` and `runner_not_protected` exemptions do NOT apply under
  a handoff.** They answer "is there work to protect?"; a handoff asks "will
  this runner honour the intent?", which only the runner can answer, so the
  probe runs and the same refusals apply. `runner_not_running` still skips —
  no runner process is there to receive the intent — and it does so for a
  stopped temp or unprotected runner too (`decide_skip_for_intent` re-runs the
  decision with the two work-to-protect exemptions off). A wedged door's **zero
  census does not admit a handoff** either (`handoff_verdict_absent`,
  `source: supervisor_census`): the runner could not be asked, and a holder
  process need not sit in its process subtree.
- **The graceful wait before the PID kill is 30 s instead of 3 s**
  (`config::RUNNER_HANDOFF_GRACEFUL_STOP_TIMEOUT_MS`), above the runner's own
  teardown `FORCE_EXIT_BUDGET` (25 s = `WORKER_BUDGET` 22 s + 3 s margin,
  `mod shutdown_budget` in qontinui-runner `src-tauri/src/main.rs`), so the
  supervisor's kill never cuts a handoff teardown that is still inside its
  budget. The wait ends when the **target PID is gone**, not when `running`
  flips: for the primary `running` mirrors `/health`, so one failed probe
  mid-teardown would end it early. A PID that came from a probe rather than
  the registry is only a candidate, so the wait also ends on `running` false
  **and** the port free together (never on the flag alone). With no known PID
  it falls back to `running` and says so at `Warn`.
- **The reap escalation never runs a tree or process-group kill** — both
  escalation steps run only `proc_kill::kill_listeners_by_port`, a plain
  per-PID kill of each listener. The normal ladder's `kill_by_pid_tree` and
  `kill_by_port` (which on Unix tree-kills each listener, `-(pgid)`) would
  signal the holders. The tree rung is recorded as skipped; the choice is the
  `manager::reap_kills` table. A handoff close-request that does not land is logged at `Warn`
  (a normal one stays at `Debug`).

The serving watchdog and every other internal stop pass `CloseIntent::Kill`.

### Dev-action trials: what a snapshot stamps, and what an ACK says about coord's answer

**Every snapshot names the code that attributed it.** `SnapshotIngestBody.metadata`
carries `supervisor_build_sha`, `supervisor_build_dirty` (both `null` when the build
could not establish them) and `attribution_epoch`, the constant
`dev_action::ingest::ATTRIBUTION_EPOCH`. `GET /health` → `supervisor.attribution_epoch`
serves the same value, so a box's stamp can be read without a snapshot having been
posted. A missing key there is UNKNOWN: builds from #270 and #272 stamp their snapshots
(epoch 2) and predate the field. The constant's doc comment says what each epoch means.

**Bump `ATTRIBUTION_EPOCH` whenever attribution semantics change**: what a `spawn`,
`restart` or `build` verdict is attributed to, what it closes as, or the window it is
read over. A change that moves only a row's category or evidence owes a bump too, even
though coord's stats key on signatures: one epoch means one thing on a row. Without the
bump, coord cannot tell rows recorded under the two semantics apart. A change to which
kind a row is filed under owes one as well, since coord's expectations are served per `action_kind`: epoch 7
marks the `restart` / `restart_lkg` split below, so a `restart` row stamped 6 or below may
be an LKG-routed restart and one stamped 7 is not (save a resend carrying
`metadata.refused_kind`).

**Coord does not act on the stamp yet** (read at coord `6846970ac`, 2026-11-03; re-read
it there rather than trusting this line). It stores `metadata` and counts every row in
`dev_action_stats` whatever its epoch. Phase 5 of plan
`2026-11-03-supervisor-dev-action-residuals-coord-resolvers-restart-door-and-pre-fix-ledger-rows`
is to skip that count when the epoch is missing or below a
`MIN_SUPERVISOR_ATTRIBUTION_EPOCH`, and to reset the stats once. A later bump would get
the same treatment only if that minimum is raised as well, and rows already counted stay
counted without another reset.

**A restart's snapshot carries the `route_lkg` shadow, and an LKG-routed restart is its
own kind** (plan `2026-10-27-bayesian-consequence-model-for-the-dev-twin` Phase 6c, S3).
A `restart` whose expectations coord answered stamps `metadata.route_lkg_shadow`: what
an expected-loss rule would decide at the declared cost ratio `c_LKG / c_fail`
(`SUPERVISOR_ROUTE_LKG_RATIO`, default 0.5, read at each mint; a value outside (0, 1]
falls back to 0.5 with a WARN) beside what the live rule decided, `use_lkg` (which exe
ran), and the inputs and expected losses that re-score it at any other ratio. Its loss
model is in `dev_action::policy::RouteLkgShadow`. The live rule is unchanged; at 0.5 the
shadow equals it on every prediction, which a test pins. A restart is minted `restart`,
and the door that points its start at an existing LKG exe (`POST /runner/restart`, by
the auto-bias or `use_lkg: true`) re-keys it to `restart_lkg` once that start has run
(`restart_runner` returned `Ok`), before any run result is recorded; a refused or
failed restart ran no exe and stays `restart`. A coord
that does not accept that kind yet refuses it with a 400; the ingest then re-sends the
snapshot once as `restart` with `metadata.refused_kind: "restart_lkg"`, so no trial is
lost whatever order the coord and web changes deploy in, and none needs a flag flipped.

**An ACK's `risk: null` is not one answer.** The LKG restart guard fails open on an
empty expectations list, so `risk: null` beside `predicted: []` reads the same whether
coord has no rows or never answered. `expectations_basis` separates them. It is coord's
top-level `evidence_basis` for that kind and state set, verbatim. It travels with
`action_id`: `MintedAction::ack_fields` renders both, so a response with no `action_id`
has no `expectations_basis` either. That absence means the door answered before it minted
anything, not that coord gave no answer. Every response a door answers with after its mint
is stamped, a refusal's or a failure's included (`MintedAction::answer_failure`), so a
caller whose act failed can read the verdict. A request that joins an in-flight build
(`deduplicated: true` on spawn-test and fix-and-rebuild) mints nothing and names the action
it joined, and so does each `GET /runners/spawn-test/in-flight` row: those callers are
usually retrying an answer they never read. The outcome spawn-test stores for `GET
/build/{id}/status` is stamped too. The other detached doors store a bare build result
there, their 202 having named the action. The in-memory record outlives neither the
supervisor nor the ring, so after a restart `outcome_url` can answer 404. `GET
/actions/{id}/outcome` serves the field as `action.expectations_basis`.

| `expectations_basis` | Meaning |
|---|---|
| `exact`, `marginal`, `prior_only` | Coord answered. This is the WEAKEST basis among every row it served (up to 100), not only the five in `predicted`. |
| `prior_only` with `predicted: []` | Coord answered with no rows: no trials yet, or trials that never emitted a signature. The ACK cannot tell those two apart. |
| `null` | **Coord gave no answer** (none configured, unreachable, non-2xx, unparseable) or predates the field. UNKNOWN, never "no rows". |

Any other value is passed through unchanged, so the `re-accruing` Phase 5 plans would
reach the ACK with no change here. The field decides nothing: the risk assessment reads
the rows themselves, so a weak basis does not stop `risk` tripping, and with no rows it
cannot trip whatever the basis says.

**Both dev-action calls to coord carry the device bearer, through one cache.** The
expectations GET at every mint and the snapshot POST resolve it through
`fleet::resolve_device_bearer_cached_for`, which runs the transport guard first (a
cleartext non-loopback base gets no token) and then remembers, in one process-global
slot keyed on the sources asked, what the cascade last found:

- **a token** is reused while its `exp` is more than `EXPIRY_SKEW_SECS` (60 s) away; a token with no readable `exp`, or one already inside that skew,
  is used once and not cached;
- **a miss** is remembered for `NEGATIVE_BEARER_CACHE_SECS` (60 s), so a box with a
  signed-out, unpaired or wedged runner and nothing seeded pays the cascade, runner mint
  included, once a minute rather than on every action and every ingest attempt. A token
  seeded or a runner paired inside that window is picked up when it ends, and a
  snapshot whose attempts fall in it is sent anonymously. Coord observes the bearer and
  never requires it, so that costs device attribution, never the trial.

Sources that read no identity (`DeviceSources::for_access` under `At` / `Ignore`) never
read or fill the cache. The expectations fetch gives the lookup
`EXPECTATIONS_BEARER_BUDGET` (750 ms) and then goes anonymously. The budget publish,
the resource sample and the serving-watchdog alert use the uncached
`resolve_device_bearer_for`. A test that reaches the cache with identity-reading sources
(`DeviceSources::fixture`) over an https or loopback base must hold
`fleet::tests::BEARER_CACHE_TESTS`.

**Snapshot delivery is counted on `GET /health` → `supervisor.dev_action_ingest`**
(`ingest::ingest_counters`): `delivered` (coord answered 2xx), `retried` (retry attempts
sent), `refused` (a 4xx other than 408 / 429; coord answered, so not a drop),
`dropped_retries_exhausted` (after `INGEST_MAX_ATTEMPTS` = 4, backoff 5 s / 30 s /
120 s), `dropped_buffer_full` (`INGEST_MAX_PENDING` = 64 already in delivery) and
`pending` (in delivery now). They count since this process started, and the buffer is
in memory: a supervisor exit loses what it holds, and no later process counts that. A
missing key is a build that predates the buffer, not zero drops. The counters live on
the delivery buffer (`IngestStats`), so a test delivers through a private buffer
(`deliver_snapshot_in`) and asserts exact counts.

### Optional request bodies — `OptionalJson`, not `Option<Json<T>>`

Three routes take a body every field of which defaults, so the body as a whole
is optional: `POST /runner/stop`, `POST /runners/{id}/stop`,
`POST /runners/purge-stale`. They use the **`OptionalJson<T>` extractor**
(`src/routes/optional_json.rs`). **An empty body is `None` whatever the
`Content-Type` says**; a non-empty body is handed to axum's `Json` verbatim, so
it keeps axum's content-type check and rejection bodies.

**Do not "simplify" these back to `Option<Json<T>>`.** Field-level
`#[serde(default)]` does not make a bodyless POST work: axum 0.8 branches on the
`Content-Type` header and never looks at whether there are bytes to parse.

| `Content-Type` | body | `Option<Json<T>>` (old) | `OptionalJson<T>` (now) |
|---|---|---|---|
| absent | empty | `None` | `None` |
| `application/json` | `{}` | `Some` | `Some` |
| `application/json` | *empty* | **400** EOF while parsing | `None` |
| `application/x-www-form-urlencoded` | *empty* | **415** | `None` |
| `application/x-www-form-urlencoded` | `{...}` | 415 | 415 (unchanged) |
| absent | `{"force":true}` | `None` — **silently dropped** | **415**, named |

The two empty-body rejections are what an ordinary client sends for a bodyless
POST: `.NET`'s `HttpWebRequest` — and so PowerShell 5.1's `Invoke-RestMethod
-Method Post` with no `-Body` — defaults to `application/x-www-form-urlencoded`,
and so does `curl -d ''`. That is not hypothetical: it is how
`scripts/verify-scoped-cleanup.ps1` came to leak the temp runner it spawned while
reporting all 9 assertions passed (2026-08-09, PR #138 fixed that one caller).

The last row is a deliberate behavior change: a body sent with no `Content-Type`
is now refused instead of vanishing. Silently dropping `force: true` on a stop
turns an operator's deliberate force-stop into a `409` restart-readiness refusal
they explicitly overrode — the same reason `spawn-test` answers 400 on a
misspelled provenance selector rather than ignoring it.

Browser `fetch(url, {method: 'POST'})` sends no `Content-Type` and no body, so
the dashboard's own stop/start buttons were never affected either way.

### Parallel Build Pool

The supervisor runs a fixed pool of **N concurrent cargo builds**. N is **derived from the machine** at startup (`src/build_sizing.rs`): `max(1, min(host_sizing::suggested_concurrent_builds(host), built_slots + (free_disk − disk_floor) / one_target, 3))` — the CPU+memory term is the shared `qontinui_types::host_sizing` rule; the disk term uses the one-target size and built-slot count the footprint refresh persists to `target-pool/one-target-estimate.json` (UNKNOWN → ignored), credits slots already built (their bytes are already out of `free_disk`), and subtracts the floor the guard will enforce (the env override when set). Slot dirs beyond a shrunk pool are named in a startup WARN, and the **cap of 3 is deliberate** (the shipped default; served policy `production-and-cost` `spawns-outrank-ci-and-builds` puts background builds last, and slot occupancy on `/health` is the evidence for a later raise). `QONTINUI_SUPERVISOR_BUILD_POOL_SIZE` still sets N explicitly. **Every supervisor cargo invocation** (prewarm, slot build, sidecar build, `/build/submit`) carries `CARGO_BUILD_JOBS = host_sizing::build_jobs(host, N − 1)` — the per-slot share, so a full pool's jobs sum to at most the cores — unless the supervisor's own environment already carries `CARGO_BUILD_JOBS`. **The pre-permit disk floor follows the machine too**: `max(30, min(N × largest built slot target dir, 10% of the volume))` GB, from the cached footprint, else the persisted estimate until the first walk (UNKNOWN → exactly 30; `QONTINUI_SUPERVISOR_MIN_FREE_DISK_GB` overrides, `0` disables). `GET /health` → `build.pool` shows pool size + `source` (`derived`/`override`) + its derivation, the per-slot jobs + source, `slots_busy`/`queue_depth`, and `disk_floor` with its inputs and source (`derived`/`override`/`default_unknown`). Each slot has its own `CARGO_TARGET_DIR` at `qontinui-runner/target-pool/slot-{k}/` so concurrent builds do not contend on a shared `target/`. Frontend (`npm run build`) is serialized behind a dedicated mutex since Tauri embeds a single `dist/`.

**Pre-permit memory guard (2026-07-31).** Before acquiring a permit, a build waits while free **commit** is below `QONTINUI_SUPERVISOR_MIN_FREE_RAM_GB` (default 5). This mirrors `cargo-guard.sh`'s `MIN_FREE_GB` and `ci_node`'s `MIN_FREE_RAM_GB` — the supervisor was the only build lane without a memory floor, which is why it was the lane that OOM'd. It **defers, never rejects** (unlike the disk guard, which refuses with 507): memory pressure is transient, so failing the build would turn a recoverable condition into an error. After `QONTINUI_SUPERVISOR_MEM_WAIT_MAX_SECS` (900s) it builds anyway, and it fails open on an unreadable probe — a mis-measuring box degrades to the old behavior rather than wedging the lane. The wait happens **before** permit acquisition, so it never holds a slot.

It measures free COMMIT, not free physical RAM, deliberately: the binding constraint for a big rustc is the commit limit, and builds here have died at ~90% commit while free-physical looked healthy. On Windows it reads `GlobalMemoryStatusEx().ullAvailPageFile` — the same counter `cargo-guard.sh` reads via `Win32_OperatingSystem.FreeVirtualMemory`.

**Second floor: free PHYSICAL (2026-08-29).** The paragraph above is
misleading *for the commit question* only — it is not "physical never
matters". The two pools are exhausted **independently** on this fleet, and a
commit-only gate is blind to half of it. Measured on the MSI box 2026-08-29:
free commit **30 GB** (6x the 5 GB floor, so that arm passed instantly) while
free physical was **629 MB**, with one `rustc` at 7.4 GB resident and
`vmmemWSL` at 9.6 GB of a 32.5 GB box. Two builds died — `os error 1455`
(`ERROR_COMMITMENT_LIMIT`), cascading into ~170 **bogus** compile errors in
unrelated crates, then `memory allocation of 1835008 bytes failed` →
`rust_oom` → `0xc0000409`.

So `check_ram_guard` now defers when **either** floor is short:

- `QONTINUI_SUPERVISOR_MIN_FREE_PHYS_GB` (default **3**) reads
  `GlobalMemoryStatusEx().ullAvailPhys` — the *same syscall* the commit probe
  already made, whose physical fields were being thrown away, so the second arm
  costs zero extra syscalls.
- **3 GiB is deliberate: the floor must be REACHABLE.** The guard sleeps up to
  `MEM_WAIT_MAX_SECS` and then builds anyway, so an unreachable floor protects
  nothing and only delays every build by the whole window. That box **idles at
  4.9-8.8 GB** free physical and **died at 0.36-0.63 GB**; 3 clears the death
  band and stays under the idle band. `config.rs`'s
  `the_physical_floor_is_reachable_at_this_boxs_measured_idle` pins both ends at
  compile time.
- **The arms are independent in every direction.** Each floor's `0` disables
  **only its own arm**; each probe's `None` fails open on **its own arm** only,
  so a box that can read commit but not physical behaves exactly as before, and
  a box that can read neither is allowed. The two readings are never folded into
  one number — that collapse is the "different quantities sharing a unit" bug
  the §A3 rename fixed.
- **Windows-only, by design.** `build_monitor::available_phys_bytes` returns
  `None` off Windows, where `available_commit_bytes` already reads
  `MemAvailable` (physical-available) and a second probe would apply two floors
  to one quantity. Same choice as `cargo-guard.sh`'s `free_phys_mem_gb`.
- **Every message names WHICH pool is short and reads it against that pool's
  own total** — `physical 0.61 of 31.71 GB < 3 GB
  (QONTINUI_SUPERVISOR_MIN_FREE_PHYS_GB)`, both pools joined by `; ` when both
  are short. A bare "0.61 GB" is unreadable; the remedies differ per pool (close
  a peer build vs. shrink WSL).
- **`MEM_WAIT_MAX_SECS` is load-bearing for this arm specifically** and must not
  be removed: free physical pins low under saturation and may never climb back
  over a threshold, so a lane waiting on it alone could wait forever. The timer
  is the non-physical release path that makes the physical floor safe to add.

This mirrors `cargo-guard.sh`'s two-arm `ensure_memory_headroom`
(qontinui-claude-config PR #428) — the lanes are meant to agree — but nothing in
this repo can observe that lane, so the agreement is a shared derivation from
one measurement, not an invariant anything here pins.

**sccache S3-backend degrade (2026-08-04, `src/sccache_guard.rs`).** All **four** compiling cargo spawns the supervisor makes in-process are guarded: the pool build, the sidecar build (`qontinui-shim` / `qontinui-pr` / `qontinui_profile`) and the slot prewarm go through `sccache_guard::guarded_cargo()`; the build-submission runner (`build_submissions::run_submission` — `POST /build/submit`, `submit_detached`, and the **spawn-test** `submit_spawn`) is a bare `tokio::process::Command`, so it applies the same decision via `sccache_guard::degrade_cargo_env_if_s3()`. Two cargo spawns are excluded deliberately: `process::manager`'s two are inside `#[cfg(test)]`, and `routes::runners`' `cargo clean --target-dir` compiles nothing so `RUSTC_WRAPPER` cannot affect it. If the **live** sccache server reports an S3 backend (the `s3,` marker in `sccache --show-stats`), the spawn gets `RUSTC_WRAPPER=""` and a loud WARN naming the regression and the fix; the build still runs, uncached. This closes the one hole in the two shipped guards: `cargo-guard.sh`'s `maybe_degrade_on_s3_backend` only fires when a **shell** invokes it, and the `sccache-backend-guard.sh` PreToolUse hook only intercepts an **agent's** Bash calls — so the most-built path on this machine had no guard at all.

Three properties are load-bearing, not style: (1) the predicate probes the server's **actual latched backend**, never `SCCACHE_BUCKET` — the env var misses a latched server whose spawning env was since cleaned and false-fires on a set-but-unused value; (2) the probe reads `--show-stats` **stdout only** (a bucket name in an sccache diagnostic on stderr must not read as a latched backend) and runs **only when a listener already holds the pinned sccache port** — resolved env → the nearest repo `.cargo/config.toml` `[env]` → **`$CARGO_HOME/config.toml`** (the user-level tier, which is where this machine's 4230 pin actually comes from) → 4226 — and never starts the daemon, because starting it from a polluted env is the exact mechanism that re-pins the machine to S3. That ordering is a strong mitigation rather than an absolute guarantee (sccache can idle out between the check and the probe), which is why the probe child also has the S3 selectors stripped from its env. The listener check binds the port to test it, so it now runs briefly before every guarded cargo spawn — no `SO_REUSEADDR`, never listened on, so it leaves no TIME_WAIT behind; (3) it **degrades, never fails**, and fails **open** on any inconclusive probe — withholding caching on a question it could not answer would be worse than the regression.

**It is a safety net, not a cure.** It stops a build entering an already-starved box and prevents the poisoned-cache cascade, but it cannot guarantee headroom 40 minutes later when the single `qontinui_runner` bin-crate rustc peaks (~5-6 GB). If that rustc's allocator fails, rustc aborts with `0xc0000409` (`STATUS_STACK_BUFFER_OVERRUN` — Rust's `__fastfail`, NOT a real buffer overrun) and the slot's incremental cache is corrupted. The durable fix on a 32 GB box is raising the Windows pagefile so the commit ceiling clears the peak.

### Resource telemetry (fleet resource sample)

The cached footprint snapshot is also the supervisor's **capacity sample** (plan
`2026-08-02-fleet-resource-telemetry-and-ci-allocation` §A2). `compute_snapshot`
adds, alongside the existing artifact sizes:

- `mem_total_bytes` / `mem_available_bytes` — physical, from sysinfo.
- `commit_total_bytes` / `commit_available_bytes` — **the pre-permit memory
  guard's own probe** (`build_monitor::available_commit_bytes`, and its ceiling
  `total_commit_bytes`), i.e. the same `ullAvailPageFile` number
  `cargo-guard.sh` reads. Published under its own name so a lane that drifts
  onto physical-available becomes *visible* rather than silently disagreeing.
- `swap_total_bytes` / `swap_used_bytes` — **not published on Windows.**
  sysinfo derives Windows swap from the commit counters
  (`CommitLimit/CommitTotal − PhysicalTotal`), so `swap_total − swap_used` is
  identically `commit_available_bytes` in the same row: publishing it would be
  the commit reading under a second name, and a consumer that ranks
  `swap_used / swap_total` reads ~0.77 on an **idle** box and calls it
  saturated. The fields are left null (`footprint::SWAP_IS_DERIVED_FROM_COMMIT`),
  and the commit pair above is the lead saturation metric here.

  **The rule is per-platform, not per-lane.** A `host` lane on a Linux machine
  has a real, independent swap device and publishes it — a future Linux
  supervisor must not inherit this omission. The measured
  swap-leads-`mem_available` finding (mem-available pinned by the kernel reserve
  at −13.5 ± 11.2 M/day while swap moves +138.6 ± 41.7 M/day) still governs the
  `wsl` / `container` rows other publishers write. The sibling runner publisher
  applies the same platform rule, so a `swap_*` value's presence is a property
  of the machine, never of which publisher wrote the row.
- `disk_total_bytes` / `disk_mount` next to the existing `disk_free_bytes`, so a
  free-byte figure is readable against its own capacity and attributable to a
  volume.
- `build_slots_total` / `build_slots_busy` / `build_queue_depth`, from
  `BuildPool::occupancy()` — derived from the same per-slot `busy` scan and
  `queue_depth` counter `GET /builds` already renders. There is exactly one
  accounting of the pool; "busy" means what the dashboard means by it.

Every field is `null` when its probe failed. **Null is UNKNOWN, never zero** — a
zero would render as "no headroom" or "idle pool", the false-safe class this
telemetry exists to remove.

The same footprint timer (default 15 min,
`QONTINUI_SUPERVISOR_FOOTPRINT_REFRESH_SECS`) POSTs the snapshot to coord's
`POST /coord/devices/:device_id/resource-sample` as a `lane="host"`,
`source="supervisor"` row (`src/resource_sample.rs`). It is deliberately **not**
a second timer: the sample is a projection of this snapshot, so a separate
cadence could only publish numbers that disagree with `GET /builds`.
`lane_instance` is NULL (the supervisor is the sole publisher for the host
lane); `ci_jobs_running` is NULL (each host runs two Actions runner services in
one WSL VM, so the supervisor cannot count jobs — deriving one from
idle/busy would be a fabricated number in a column an allocator reads). The WSL
lane is a different pool and is not the supervisor's to report.

`cpu_temp_c` is the CPU package temperature in Celsius, read from `/sys` on Linux
only (MAX over `x86_pkg_temp` thermal zones, else MAX over `coretemp` hwmons; raw
sysfs outside `1..=150000` millidegrees is rejected). It is NULL on Windows and
anywhere no sensor exists — unmeasured, never zero — and is display only: it must
not feed any pressure or headroom ranking.

Publishing is **best-effort and silent on failure**: the coord base comes from
`coord_client::coord_base` under the config's `ambient_coord` (so `Ignore`
publishes nothing and reads nothing), machine identity from
`~/.qontinui/machine.json` exactly as `fleet::publish_budget` reads it, a device
bearer is attached when `$COORD_DEVICE_JWT`, `~/.qontinui/coord-device-jwt` or a
mint from the primary runner yields one — identity and bearer under `Read` only;
under `At(<stub>)` no identity is read and the sample skips for want of a device
id — and every failure
path returns after one WARN (subsequent ones DEBUG). A coord outage must never
touch the build lane.

| Method | Path | Description |
|--------|------|-------------|
| GET | `/builds` | Snapshot of the parallel build pool: pool size, available permits, queue depth, per-slot state (`idle` or `building` with `started_at`/`elapsed_secs`/`requester_id`/`rebuild_kind`), `last_successful_slot`, and a top-level `active_builds` array. **Invariant:** `pool_size == available_permits + active_builds.len()`. `active_builds` and `available_permits` are derived from the same per-slot iteration as `slots[]` so the three views can never disagree mid-release. A separate `semaphore_permits` field exposes the raw `Semaphore::available_permits()` value for debugging transient release-ordering divergence inside `run_cargo_build_with_dir` — at steady state it equals `available_permits`. **This handler performs no network I/O** — see "`/builds` must not run git" below. |
| GET | `/builds/{slot_id}/log/stream` | SSE stream of cargo stderr lines for this slot's currently-running build. Events: `status` (one-shot prelude with `{state: "idle"\|"building", ...}`), `cargo` (one per stderr line, data is the raw line), `lagged` (broadcast drop count when the subscriber falls behind), `completed` (one frame on each building→idle transition, then the stream stays open for the next build). Returns 404 with `{error: "slot_not_found", ...}` if `slot_id` is out of range. Best for "tail cold cargo builds spawned via `POST /runners/spawn-test {rebuild: true}` so the user has progress visibility without polling `/builds/{slot_id}/log`." |
| DELETE | `/builds/caches` | Clear build caches across all pool slots |
| POST | `/build/reset` | Reset build state |

#### `/builds` must not run git

`GET /builds` used to compute `origin_main_drift` **inline**, and computing it
runs `git fetch origin` — a network call, with no deadline of its own. Measured
2026-08-10 on this fleet: `/builds` took **4.07s–27.12s** across 12 samples
while `/health` answered in 0.0–0.1s and the disk queue sat at 0. The cost was
neither disk nor memory; it was a per-request fetch. Any consumer with a
timeout under ~30s therefore saw the route as intermittent — which is exactly
how `verify-scoped-cleanup.ps1` came to fall back to a **guessed** pool size
(PR #139).

The drift is now computed by a background ticker (`refresh_origin_drift`,
default every 120s, override `QONTINUI_SUPERVISOR_ORIGIN_DRIFT_REFRESH_SECS`)
and the handler serves whatever is cached — the same stale-while-revalidate
shape as `footprint`. `fetch_origin` is additionally bounded by
`QONTINUI_SUPERVISOR_GIT_FETCH_TIMEOUT_SECS` (default 20s); an abandoned fetch
lands as `fetched: false`, which already means "compared against a possibly
stale local `origin/main`".

Because the reading is now cached, `origin_main_drift: null` alone cannot say
whether it means *up to date* or *never computed* — the confident-looking
default fleet policy `verification-and-evidence`
`unknown-must-not-render-as-a-default` forbids. A sibling
**`origin_main_drift_probe`** makes the two distinguishable:

| `state` | Meaning |
|---|---|
| `pending` | No reading has ever been computed (`computed_at`/`age_secs` null). |
| `fresh` | The cached reading answers for the CURRENT LKG sha. |
| `superseded_lkg_moved` | The LKG advanced since the reading; it answers a superseded question, and `origin_main_drift` is withheld. |
| `not_computable` | `origin/main` could not be resolved (no remote / not a repo). |

It also carries `computed_at`, `age_secs`, and `computed_for_sha` so a reader
can judge the reading's age instead of assuming it is current.

### Logs

| Method | Path | Description |
|--------|------|-------------|
| GET | `/logs/history` | Recent log entries from circular buffer |
| GET | `/logs/stream` | SSE stream of real-time log events |
| GET | `/logs/file/{type}` | Read `.dev-logs/` files |
| GET | `/logs/files` | List available log files |

### Expo

| Method | Path | Description |
|--------|------|-------------|
| POST | `/expo/start` | Start Expo dev server (requires `--expo-dir`) |
| POST | `/expo/stop` | Stop Expo dev server |
| GET | `/expo/status` | Running state, PID, port, configured flag |
| GET | `/expo/logs/stream` | SSE stream filtered to Expo log source |

### Velocity (HTTP Span Tracing)

| Method | Path | Description |
|--------|------|-------------|
| POST | `/velocity/ingest` | Ingest HTTP span data |
| GET | `/velocity/summary` | Aggregated latency summary (P50/P95/P99) |
| GET | `/velocity/endpoints` | Per-endpoint latency breakdown |
| GET | `/velocity/slow` | Slowest requests |
| GET | `/velocity/timeline` | Latency over time |
| GET | `/velocity/compare` | Before/after comparison |
| GET | `/velocity/trace/{request_id}` | Detailed trace for a single request |

### Velocity Tests

| Method | Path | Description |
|--------|------|-------------|
| POST | `/velocity-tests/start` | Start a velocity test run |
| POST | `/velocity-tests/stop` | Stop a running test |
| GET | `/velocity-tests/status` | Current test status |
| GET | `/velocity-tests/runs` | List past runs |
| GET | `/velocity-tests/runs/{id}` | Get a specific run |
| GET | `/velocity-tests/trend` | Performance trend across runs |

### Velocity Improvement

| Method | Path | Description |
|--------|------|-------------|
| POST | `/velocity-improvement/start` | Start improvement analysis |
| POST | `/velocity-improvement/stop` | Stop running analysis |
| GET | `/velocity-improvement/status` | Current analysis status |
| GET | `/velocity-improvement/history` | Past improvement results |

### Evaluation (AI Response Scoring)

| Method | Path | Description |
|--------|------|-------------|
| POST | `/eval/start` | Start an evaluation run |
| POST | `/eval/stop` | Stop a running evaluation |
| GET | `/eval/status` | Current evaluation status |
| POST | `/eval/continuous/start` | Start continuous evaluation |
| POST | `/eval/continuous/stop` | Stop continuous evaluation |
| GET | `/eval/runs` | List past evaluation runs |
| GET | `/eval/runs/{id}` | Get a specific run |
| GET | `/eval/test-suite` | List test prompts |
| POST | `/eval/test-suite` | Add a test prompt |
| PUT | `/eval/test-suite/{id}` | Update a test prompt |
| DELETE | `/eval/test-suite/{id}` | Delete a test prompt |

### AI Provider/Model Config

Used by the evaluation and velocity systems to select which AI provider and model to use. Not related to debug sessions.

| Method | Path | Description |
|--------|------|-------------|
| GET | `/ai/provider` | Get current AI provider/model selection |
| POST | `/ai/provider` | Set AI provider/model |
| GET | `/ai/models` | List available AI models |

### Spawn-Monitor Placement

The supervisor pulls placement config from the primary runner via `GET http://127.0.0.1:9876/spawn-placement/temp?index=N&overflow=wrap` (`SpawnPlacementClient::temp`), N = the number of other `test-*` runners, when spawning a temp runner. Configuration lives in the runner's Settings → Runner Instances UI.

### Proxies

| Method | Path | Description |
|--------|------|-------------|
| GET/POST | `/ui-bridge/{*path}` | Proxy to runner at `http://127.0.0.1:9876/ui-bridge/*` |
| GET/POST | `/runner-api/{*path}` | Proxy to runner at `http://127.0.0.1:9876/*` |
| POST | `/graphql` | Proxy GraphQL queries to runner |
| GET | `/graphql/ws` | Proxy GraphQL WebSocket subscriptions to runner |

Returns `502 Bad Gateway` with descriptive error if the runner is not responding.

### Origin and Host guard (every route)

Every route, the four runner proxies included, sits behind one middleware
(`src/origin_guard.rs`; plan `2026-09-17-retire-the-runner-origin-guard-dev-grace`
Phase 1). The proxies copy only `content-type` to the runner, so the runner sees
every proxied call as non-browser; before the guard, any web page open on this
machine could read a coord device JWT through
`POST /ui-bridge/invoke/get_coord_device_token` here.

- **Agents are unaffected.** A request with no `Origin` (and `Sec-Fetch-Site`
  absent, `none` or `same-origin`) and a loopback `Host` passes exactly as
  before. No credential is added.
- **Host gate:** `127.0.0.1`, `localhost` or `[::1]` on the bound `--port`, or a
  value in `QONTINUI_SUPERVISOR_ALLOWED_HOSTS`. With no `Host` header the request
  URI's authority is judged instead; only a request with neither is admitted.
  Else 403 `HOST_NOT_LOOPBACK` (the DNS-rebinding control).
- **Origin gate:** the supervisor's own `http://localhost|127.0.0.1|[::1]:<port>`
  (the dashboard), the runner webview, or an origin in
  `QONTINUI_SUPERVISOR_ALLOWED_ORIGINS`. Anything else, preflights and WebSocket
  upgrades included, is 403 `CROSS_ORIGIN_REFUSED` with a body naming the origin,
  the path and the env var that would admit it. Refusals carry
  `Vary: Origin, Sec-Fetch-Site` and `Cache-Control: no-store`.
- **Runner webview origins:** `tauri://localhost` on every OS;
  `http://tauri.localhost` and `https://tauri.localhost` (WebView2) on Windows
  only. **Windows residual:** `tauri.localhost` resolves to loopback, so a page
  served by any local process on port 80 or 443 carries exactly those origins
  and is admitted there.
- **Link navigations to the dashboard:** a cross-site or same-site top-level
  navigation (GET/HEAD, `Sec-Fetch-Mode: navigate`, `Sec-Fetch-Dest: document`,
  no `Origin`) is admitted only to `/` or to an unmatched path that falls through
  to the SPA fallback outside `origin_guard::API_SEGMENTS`. Never to an API route,
  never as an iframe. A tripwire test keeps `API_SEGMENTS` covering every
  registered route.
- CORS echoes only an admitted origin (never `*`), with `Vary: Origin`. The
  middleware appends `Vary: Sec-Fetch-Site, Sec-Fetch-Mode, Sec-Fetch-Dest` to
  an **admitted** response as well — every Fetch Metadata header the verdict
  reads: `Sec-Fetch-Site` decides it outright when no `Origin` is present, and
  `Mode`/`Dest` decide the SPA-shell navigation carve-out. A cache keyed on
  `Origin` alone could otherwise serve an admitted non-browser response to a
  cross-site request. Nothing is appended when the guard is off — there is no
  verdict to vary on.
- `QONTINUI_SUPERVISOR_ORIGIN_GUARD=0` turns both gates off. All three env vars
  are read once when the router is built, so they apply at the supervisor's next
  start. Never restart a supervisor just to apply one: its JobObject reaps temp
  runners. An `ALLOWED_ORIGINS` entry that does not parse as an origin is
  **dropped with a WARN naming it**, and so is an `ALLOWED_HOSTS` entry that is
  an origin, a URL, a path, a query string, userinfo, an unbracketed IPv6
  address, bracket junk, or carries a port that is not a bare `u16`. The natural
  mistake is pasting an origin (`http://box.local:9875`) into the variable that
  wants a Host (`box.local:9875`); a kept-but-unmatchable entry would leave the
  operator reading a 403 that points at the env var they had already set. That
  list is what is checked — it is deliberately not stated as "anything that
  could never be a Host", which would claim more than the code delivers.
- `GET /health` → `originGuard { enabled, requesterClass, refusals{host,origin},
  logSaturated{host,origin}, recent, killSwitchEnv, admitOriginEnv, admitHostEnv }`;
  `recent` (the last 20 refusals) is shown only to non-browser and same-origin
  callers. **Read `logSaturated` before reading an absence of refusal WARNs as an
  absence of refusals** — each gate logs at most `LOG_KEYS_CAP` (256) distinct
  subjects, and both keys are attacker-multipliable (wildcard DNS for hosts, N
  cross-origin iframes for origins). The counters keep counting after saturation.

**What an admitted origin actually gets.** The four proxies copy only
`content-type` to the runner, so the runner classifies every proxied call as
non-browser and grants it **full local trust** — its own origin guard, its
credential-door list and its route policy never see any browser provenance. That
is the design (origin is decided once, here), but it means
`QONTINUI_SUPERVISOR_ALLOWED_ORIGINS` is **strictly more powerful than the
runner's own allow-list**: an origin added here reaches the runner's credential
doors, `POST /ui-bridge/invoke/get_coord_device_token` included, whatever the
runner admits. Use it for a trusted first-party dev origin only — never as a
convenience switch for a page that merely wants `/health`.

**The Vite dev proxy is now the only dev path to the supervisor.** The dev server
(`frontend`, port 5174) proxies to `:9875` with `changeOrigin` and rewrites an
`Origin` in a fixed set built from its `server.port` (`http://localhost:5174`,
`http://127.0.0.1:5174`) to the supervisor's. The supervisor deliberately does
not admit `:5174`, because any project's page on that port would then reach every
route. A dev page used to be able to route around a missing proxy entry by
calling `http://localhost:9875` cross-origin under `ACAO: *`; the Origin gate
closes that. So the proxy list must cover **every** `origin_guard::API_SEGMENTS`
value or that route is unreachable in dev and fails silently, with Vite answering
the SPA shell where JSON was expected. The tripwire
`every_api_segment_is_reachable_through_the_dev_proxy` pins it.

### Supervisor Bridge

UI Bridge relay so the dashboard's own webview can be inspected/controlled by automation agents.

| Method | Path | Description |
|--------|------|-------------|
| GET | `/supervisor-bridge/commands/stream` | SSE stream of pending commands |
| POST | `/supervisor-bridge/commands` | Submit a command response |
| POST | `/supervisor-bridge/heartbeat` | Dashboard heartbeat |
| GET | `/supervisor-bridge/health` | Bridge health status |
| GET | `/supervisor-bridge/control/snapshot` | Full snapshot of dashboard UI. Includes `registration: {totalRegistered, everHadRegistrations, byRoute}` so callers can distinguish "no elements on this page" from "this app has no bridge coverage". |
| GET | `/supervisor-bridge/control/elements` | List dashboard UI elements |
| POST | `/supervisor-bridge/control/element/{id}/action` | Execute action on dashboard element |
| POST | `/supervisor-bridge/control/discover` | Trigger element discovery |
| GET | `/supervisor-bridge/control/console-errors` | Get console errors from dashboard |
| POST | `/supervisor-bridge/control/page/evaluate` | Evaluate JS in dashboard webview |
| POST | `/supervisor-bridge/control/page/navigate` | Navigate dashboard page. Body: `{url, mode?: "soft"\|"hard"}`. Default `"hard"` (full webview reload); `"soft"` uses `history.pushState` + synthetic `popstate` so injected globals (fetch patches, test state) survive. |
| POST | `/supervisor-bridge/control/page/refresh` | Refresh dashboard page |
| POST | `/supervisor-bridge/control/network/stubs` | Register a fetch stub. Body: `{urlPattern, method?, response: {status?, headers?, body\|bodyJson}, times?: 1\|"always"}`. Returns `{id}`. Stubs persist across soft navigations, cleared on hard reload. |
| GET | `/supervisor-bridge/control/network/stubs` | List active stubs with hit counts + remaining matches |
| DELETE | `/supervisor-bridge/control/network/stubs/{id}` | Remove one stub by id |
| DELETE | `/supervisor-bridge/control/network/stubs` | Clear all stubs. Returns `{cleared: <count>}` |

### Diagnostics

| Method | Path | Description |
|--------|------|-------------|
| GET | `/diagnostics` | Build/restart event history |
| POST | `/diagnostics/clear` | Clear diagnostic events |

### Dev actions

Every start and restart of a runner is a dev-action trial, whichever door it came through, and so is a rebuild through a runner route (`dev_action::prepare_action` and `commit_action`, which `mint_action` composes). A plain stop is not, nor is a compile through `POST /build/submit`, which acts on no runner. `requester_id` says who asked: the caller's own id on the spawn routes that take one, `watchdog` for the serving watchdog's restart, `crash_watchdog` for the crash watchdog's, `boot_start` for the `--auto-start` boot start, and `null` for an operator door that takes no requester. These read the in-memory store, so they answer for this supervisor process only; the durable ledger is coord's.

A start no HTTP caller is held open on takes its verdict from a detached health wait, `process::health_probe::wait_for_action_boot_healthy`: the watchdogs, the boot start, `POST /runners/{id}/restart`, the rebuild doors, and `?wait=false` / `wait: false`. It runs up to the first-healthy budget (default 90 s, at most 300 s whatever the override says), not the 30 s a held-open request gets, and it is held to the action's own spawn: once that spawn has exited or a later one has replaced it, the verdict is `runner_unhealthy_after_start`, whoever answers the port. So a crash-watchdog respawn's answer is not read as the crashed boot's. The held-open waits (`POST /runner/restart` with no rebuild, `POST /runners/{id}/start`, spawn-test's probe and wait, spawn-named's `wait: true`) still ask the port, since their caller's question is whether the runner is up, and that answer stands. The trial asks about its own boot, so `dev_action::held_to_own_boot` holds their `Ran` to the action's spawn the same way before recording it, as of when the port answered, so a boot stopped during the slow work after a spawn route's wait still reads as up: a caller told 200 can sit beside a trial reading `runner_unhealthy_after_start`, when a respawn answered for a boot that crashed. **Residual:** the budget is a bound, not proof: the first-healthy watchdog stands down once the health cache lowers a booting primary's `running`, so a primary answering past the budget reads as failed while alive.

A failed `process::health_probe` wait says how it ended. The action's `runner_unhealthy_after_start` reason words it, and the 503 of `POST /runner/restart` and `POST /runners/{id}/start` and the `unhealthy_after_start` body of `GET /build/{id}/status` carry it as `ended`. The spawn routes have a wait of their own and do not carry it.

| `ended` | Meaning |
|---|---|
| `budget_spent` | Nothing gave a healthy answer for the whole budget. The runner may only be slow, which is how a primary answering past the budget reads. |
| `boot_ended` | The action's own spawn exited or a later one replaced it. Only a wait nobody is held open on ends this way, and `elapsed_ms` can be far below the budget. |
| `runner_removed` | The runner left the registry while the wait ran. |

| Method | Path | Description |
|--------|------|-------------|
| GET | `/actions` | Most-recent-first list of trials. Optional `?limit=` (default 50, capped at the store's size) |
| GET | `/actions/{id}/outcome` | One trial and its folded outcome, the `outcome_url` of a door's ACK. `outcome` is `null` while its window is open. 400 for an id that is not a UUID, 404 for one this process does not hold |

### Other

| Method | Path | Description |
|--------|------|-------------|
| GET/POST/DELETE | `/test-login` | Get/set/clear test login credentials for runner spawning |
| GET | `/ws` | WebSocket endpoint |
| POST/GET | `/runner/stop` | Stop runner (legacy single-runner endpoint, targets the primary). Optional body `{force?}`; a bodyless POST is fine (see "Optional request bodies"). `force` is the restart-readiness override — it reaches `manager::stop_runner`, where it used to be a dead `_force`. |
| POST | `/runner/restart` | Restart runner (legacy single-runner endpoint, targets the primary). Body `{rebuild?, force?, from_working_tree?, use_lkg?, handoff?}` (`handoff`: see "Handoff restarts") — every field defaults, and unknown fields are **rejected** (422, `#[serde(deny_unknown_fields)]`), so a stale caller sending `trigger_auto_continue` or `wait_timeout_seconds` fails loudly instead of being ignored. `use_lkg` is only meaningful on the `rebuild: false` restart: `null` lets the supervisor auto-bias toward the last-known-good exe when the risk assessment flags the restart as high-risk, `true` pins LKG, `false` opts out of the bias. **`rebuild: true` is detached from the HTTP connection** — returns **202** `{status:"submitted", build_id, poll:"/builds", build_source, action_id, …}` immediately — `build_source` (`origin_main` \| `live_tree`, `null` with no configured primary) names the tree the rebuild selects — and runs the stop→build→start sequence in a background task (a client disconnect / short HTTP timeout can no longer abandon the build mid-flight). Poll `GET /builds` (or `GET /build/{id}/status`) for the terminal outcome. **`from_working_tree` defaults to `false`** → the rebuild compiles a fresh `origin/main` worktree (provenance `origin_main`), so the primary runs latest-green-main; set `from_working_tree: true` to compile the live working tree (legacy `live_tree`). See "Primary rebuild builds origin/main by default". `rebuild: false` stays synchronous (fast restart, 200 on success / 503 if unhealthy after start). |
| POST | `/runner/watchdog` | Control watchdog (legacy single-runner endpoint) |
| POST | `/runner/rebuild-when-idle` | Watch the primary until its Claude sessions drain, then rebuild it from `origin/main`. Optional body `{deadline_secs?, poll_secs?}` (default 6 h and 30 s, clamped to 60 s–24 h and 5–600 s). Returns **202** `{status:"watching", build_id, build_source:"origin_main", action_id, …}`; **404** with no primary. The deadline expires the wait and never converts into a rebuild. Poll `GET /build/{id}/status`: `detached.body.status` ends as `rebuilt` (200), `rebuilt_unhealthy` (502, carrying the `error`: the rebuild ran and its own boot was not confirmed healthy, because it did not answer within the wait, ended early, or no primary was left to check; a boot past the wait may still answer, and a crash-watchdog respawn may be up by then), `gave_up_waiting` (408: nothing rebuilt, nothing stopped), `aborted` (404: the primary left the registry), `error` (500: the restart failed, or the readiness gate refused it at fire time; the `error` text says which) or `panicked` (500: the task panicked; every detached submission can end this way). Only `rebuilt` reads as `status.state: "succeeded"`. The submission store is in memory, so a supervisor restart during the wait loses it: the poll answers 404. |
| POST | `/runner/fix-and-rebuild` | Rebuild the live runner tree, **detached from the HTTP connection**. Returns **202** `{status:"accepted", build_id, submission_id, poll, build_source, action_id, …}` immediately (`build_source` is always `live_tree` — this route has no origin/main arm); the ~10-20min build runs in a background task (so a client disconnect can't cancel it mid-flight) and writes the provenance sidecar + LKG. Poll `GET /build/{id}/status` for the terminal outcome. A second call while one is in flight returns the existing submission id and its action (`deduplicated: true`). |

### Debug endpoints (gated)

Debug-only endpoints under `/control/dev/*` are admitted **only** when the supervisor is started with `QONTINUI_SUPERVISOR_DEBUG_ENDPOINTS=1`. The env var is read once at startup and cached on `SharedState`; an unset / `0` / empty value makes every endpoint here return `403 {"error": "debug_endpoints_disabled"}`. These are for local manual testing — never set this in shared deployments.

| Method | Path | Description |
|--------|------|-------------|
| POST | `/control/dev/emit-build-id` | Inject a synthetic `buildId` value (body: `{"buildId": "<string>"}`) into the live `/health/stream` SSE without rebuilding the supervisor. Returns `{"ok": true, "emitted": "<buildId>", "subscribers": <usize>}`. The on-disk `build_id` is unchanged; only the next streamed health event carries the override. Used by `/manual-test` to exercise `BuildRefreshBanner` without a full rebuild + restart. |

## Dashboard

The supervisor serves a React SPA dashboard at `GET /`. Open `http://127.0.0.1:9875/` in a browser.

**Features:**
- Real-time service health table with status dots and action buttons
- Runner fleet management: spawn, start, stop, restart, protect
- Build pool status: per-slot state, queue depth, last successful slot
- Log viewer with source/level filtering, pause/resume, auto-scroll
- Velocity and evaluation dashboards
- Confirmation dialogs for destructive actions

**Implementation:** React + TypeScript SPA in `frontend/` directory, built with Vite, and served through `rust-embed`. A release build embeds `dist/` in the binary; a debug build (which is how the supervisor is deployed) embeds nothing and reads the build tree's `dist/` from disk at run time. Falls back to legacy `static/dashboard.html` if the SPA dist is missing.

**Style values:** `frontend/src/index.css` reads its values from `frontend/src/design/tokens.css`, which design-kit compiles from `frontend/design/language.dtcg.json`. Components still hold some values of their own. Of the compiled files only `tokens.css` reaches `dist/`. Each media file is declared in `frontend/design/assets.json`. How to change either is in `CONTRIBUTING.md` under "Style values and media".

**A tree with no `dist/` still builds.** When `dist/index.html` is missing, `build.rs` installs the frontend's dependencies and runs `npm run build`. A missing or failing npm is a build warning, not an error: `Assets` is `#[allow_missing = true]`, so the crate compiles and `/` serves the legacy dashboard. While `dist/` is missing, every cargo build re-runs `build.rs`, retries npm and recompiles the crate; `cd frontend && npm ci && npm run build` ends that. How npm is launched and installed is documented in `build.rs`, and the CI step *The crate compiles when npm fails and there is no dist/* holds the fallback.

**Data flow:**
- SSE `GET /health/stream` for real-time health data
- SSE `GET /logs/stream` for real-time log entries
- Fetches runner, build, velocity, and evaluation data via REST

## Build provenance: spawn-test builds `origin/main` by DEFAULT

**`POST /runners/spawn-test {rebuild: true}` compiles a supervisor-owned detached worktree pinned to `origin/main` — NOT the shared working checkout.** The supervisor fetches and hard-resets that worktree on every spawn, so a rebuild is reproducible and can never inherit whatever branch a peer session parked `qontinui-runner/` on, nor their uncommitted WIP.

**Why this is the default.** It used to build the shared checkout. On 2026-07-22 that checkout sat on `fix/runner-terminal-copy`, **72 commits behind `origin/main`** (it had been 45 behind at the previous incident — it drifts monotonically, it does not self-heal). A session that landed a fix on `origin/main` and spawned a test runner to verify it got a binary that did not contain the fix, with no warning. **A fix that is merely ABSENT reads as REGRESSED** — that misdiagnosis burned a full `/manual-test-loop` iteration.

To build something else, pass **exactly one** provenance selector:

| Param | Builds | Provenance class | Notes |
|-------|--------|------------------|-------|
| *(none)* | Managed detached worktree at `origin/main` | `origin_main` (vouched) | **The default.** `source: "origin_main"`. Requires `rebuild: true` (without it no build happens and the exe comes from a slot / the LKG). |
| `git_ref` | A managed detached worktree at the ref (branch/tag/SHA) | `origin_main` if the ref IS canonical `origin/main`, else `override` | Supervisor materializes `<ws>/.spawn-<ref>/` with the schemas sibling pinned to the sha the ref's `.github/sibling-pins.conf` declares (else `origin/main`; a malformed pin line is refused); the response's `schemas_pin_ref` / `schemas_pin_source` / `schemas_sha` say which. `source: "worktree"`. Requires `rebuild: true`. |
| `worktree_path` | An **existing caller-owned** checkout at that absolute path | `override` | Built in place, **never mutated, never cleaned up** (the caller owns it). `source: "worktree_path"`. Requires `rebuild: true`. |
| `from_working_tree: true` | The **shared live working checkout** | `live_tree` | **Explicit opt-in only.** Use when you deliberately want to test uncommitted edits in the shared checkout. `source: "live_tree"`. Requires `rebuild: true`. |

**Classification is by what was COMPILED, not by how the request was spelled.** An explicit `git_ref: "origin/main"` is classified `origin_main` exactly like the default, because the binary genuinely is merged truth. A **local** `main` is deliberately NOT canonical — it can lag `origin/main` or carry unpushed commits, so vouching for it would reopen the hole. Only `origin/main` and `refs/remotes/origin/main` count (`git_provenance::is_canonical_main_ref`).

**This also fixes LKG hygiene.** `origin_main` is a *vouched* source, so a default spawn-test rebuild is LKG-promotable. Previously LKG was advanced by `live_tree` builds — i.e. by whatever branch the shared checkout happened to be parked on, which is how `use_lkg: true` came to ship binaries built from feature branches.

**Rejected aliases (400, not silently ignored).** `branch`, `worktree`, and `ref` are **not** spawn-test fields. Passing any of them returns `400` naming the correct field. Always check the response `source` field (`"origin_main" | "worktree" | "worktree_path" | "live_tree"`) to confirm what you actually got.

**Mutual exclusion.** Setting more than one of `git_ref` / `worktree_path` / `from_working_tree` → `400 provenance_conflict` naming all of them. Any selector without `rebuild: true` → `400 <field> requires rebuild:true` (provenance is never inferred — without a recompile you'd get an existing exe while believing you got your tree).

**Staleness is loud now, and commit-based.** On a `rebuild: true` spawn the response carries:

- `build_sha` — the full 40-char SHA the binary was compiled from. This is the field that settles provenance definitively: `git merge-base --is-ancestor <fix-sha> <build_sha>`.
- `build_source_default` — `true` when the supervisor picked `origin/main` for you.
- `build_source_warning` — `null` when the compiled tree IS current merged truth; otherwise an object with `behind_count`, `diverged`, `origin_main_sha` and a message naming the remedy. With the default flipped this is unreachable in the normal case; it fires for `from_working_tree: true` and for an explicit stale `git_ref`.

**`worktree_path` validation (each a precise 400):**
- path must exist and be a directory;
- must NOT be the live runner tree (`worktree_path_is_live_tree`) — this param can never touch the live tree;
- must contain `src-tauri/Cargo.toml` (`not_a_runner_worktree`);
- must have a `../qontinui-schemas/rust/Cargo.toml` **sibling** (one level up from the worktree root, because the runner's path-deps are `../../qontinui-schemas/rust` relative to `src-tauri/`) → `path_deps_unresolved`.

The response echoes `schemas_path`, `schemas_sha`, and `schemas_is_shared` so you can see whether the build resolved its schemas path-dep against the **shared** `qontinui-root/qontinui-schemas` checkout (drift hazard — a peer may park it on a WIP branch) versus a pinned one. `git_ref_resolved_sha`/`_short` carry the worktree's HEAD when it is a git checkout.

**`frontend_only` fast path.** Requires a provenance selector (`git_ref` or `worktree_path`) — a `frontend_only` build of the live tree is refused (it would touch the shared tree). When true it **forces** a fresh `pnpm run build` in the isolated tree (re-embedding a TS change made after the tree's last build, which the default dist-present idempotency gate would otherwise skip), while skipping `pnpm install` **only when the installed deps are provably fresh** (see "Dep-install freshness gate" below).

**Dep-install freshness gate.** A `.spawn-<ref>` container is REUSED across refs — `prepare_worktree` force-resets the same dir to the new ref but does not touch `node_modules/`. The install is therefore **freshness-gated, not presence-gated**: `prebuild_worktree_frontend` hashes the dep-governing manifests (`pnpm-lock.yaml`, `package.json`, `pnpm-workspace.yaml` — the runner is a pnpm workspace; there is no `package-lock.json` and pnpm never reads one) and compares against a sidecar at `<worktree>/node_modules/.qontinui-supervisor-dep-hash` written after the last successful `pnpm install`. Reinstall fires when the marker is absent, the sidecar is absent, or the hash differs. Every failure mode degrades toward *reinstall* (slow, correct), never toward a stale skip. Without this, a container reused across a dep bump compiles the new ref's TypeScript against the **old ref's** `node_modules` — the 2026-07-12 P0, where a stale `@qontinui/navigation@0.1.5` against a `^0.2.0` pin produced a phantom `TS2339` that looked exactly like a red `origin/main` (runner `origin/main` built clean).

**A `.spawn-<ref>` container is in use while its lock is held, and ages from its last use** (plan `2026-11-13-spawn-test-opportunistic-prune-deletes-the-container-it-just-built`). Every builder holds the container's lock (`spawn_worktree::SpawnContainerLocks`) from before `prepare_worktree` until it last reads the tree, and the lock carries its holder's name (`SpawnContainerLocks::holder`), so every wait and refusal can say who holds it. The lock is keyed on the container path lowercased on every platform, because a Linux or WSL workspace can sit on a case-insensitive mount too (`/mnt/c` over drvfs, an ext4 casefold directory): two spellings of one directory always share one lock, and the only cost is that refs differing only in case serialize.

- **spawn-test** holds it through its frontend verdict, then releases it and only then runs its opportunistic sweep. Its wait for the lock is a queue wait: `X-Queue-Mode: no-wait` answers 503 `{error: "spawn_container_busy", container, holder}` at once instead of waiting, and `queue_timeout_secs` counts the wait against its budget (a 504 that names the holder), the build's own queue waits getting what is left. A wait that leaves nothing of the budget is a 504 at once, naming the build it waited for, and a 504 from the build's own queue wait after a container wait says how many seconds of the budget each wait took.
- **The primary's origin/main rebuild** takes it BEFORE it stops the primary and holds it through the stop, the preparation and the build, so a queued spawn cannot leave the primary stopped while it waits. When it had to wait (`SupervisorState::take_spawn_container_lock` logs the wait and the holder), it asks the restart-readiness gate again once it holds the lock, since sessions may have started on the primary meanwhile. Before that ask, a rebuild that waited is abandoned (`409`, `RebuildAbandoned`, logged as a `Warn`) when the runner was asked to stop during the wait by anything but a restart: its `stop_requested_at` moved and is not the one a restart marked as its own stop (`RunnerState::restart_stop_at`). So it does not start a runner that was stopped after it was asked for. A stop a restart made does not count (the restart marks it in the same write that latches it, and only when its request is the one that set `stop_requested_at`, so an operator stop latched before a restart's is never read as the restart's: `RunnerState::latch_restart_stop_request`), since the container may be held by another primary rebuild, which stops the runner and releases the container before its start. A stop latches seconds after it is asked (its own readiness probe, its wait for the lifecycle lock), so every stop but a restart's is also counted when it is asked (`RunnerState::stop_asks`, never decreased: a stop the readiness gate then refuses still counts), and the rebuild compares that count too (`manager::StopsSince`). The check runs after the wait, again after the second readiness ask (which can take seconds), inside the rebuild's own stop (before its probe, and under its lifecycle lock before anything is latched), and once more after the build, before the start. A stop asked during the build therefore leaves the runner stopped and fails the rebuild as one that acted. Every primary rebuild takes this baseline when it is admitted (`manager::admit_restart`, before its readiness probe), waited or not, and from either tree (`from_working_tree: true` included), so a stop asked during the admission probe, or during the build of a rebuild that never waited, abandons it too. What is still not seen: a stop asked AND latched during the door's dev-action mint, before admission (up to about 2.75 s while coord is slow: the expectations fetch's 750 ms bearer budget plus its 2 s timeout, `dev_action::expectations`), which is concurrent with the rebuild request; and a stop asked between that last check and the start's lifecycle lock, which waits for that lock and then stops the runner the restart started, so it still wins. The check errs toward the stop on purpose: a stop asked just before the rebuild read its baseline, and latched later, abandons it too.
- **Every sweep** (the startup sweep, the sweep after a spawn-test build, `DELETE /spawn-worktrees`, `older_than_hours=0` included) runs on its own task (`SupervisorState::sweep_spawn_worktrees`), only TRIES the lock, keeps a container whose lock is held (its `kept` reason names the holder) and holds the lock it took until the container is gone. Because the sweep is its own task, an HTTP client hanging up on `DELETE /spawn-worktrees` cannot release a lock while that container's removal is still running.

`prepare_worktree` stamps the container's mtime on every success, so the retention window (48 h, 96 h when dirty) counts idle time, and the footprint's `spawn_containers.oldest_mtime` is the least recent use. spawn-test reads its frontend verdict before it starts a runner and refuses there, so a refused spawn never starts one only to kill it. A build that failed into `allow_stale_fallback` reads no tree, at spawn-test and spawn-named alike: its exe is a previous build's, which no tree on disk speaks for (and `cleanup_worktree_on_fail` may just have removed the tree), so only the build slot's frontend flag is read. A verdict on a tree that no longer exists is `frontend_build_tree_removed` (`frontend_stale_reason: "build_tree_removed"`), refused like `frontend_dist_missing` but never with an `npm run build` remedy, and its remedy depends on the tree: a managed container comes back when the spawn is retried, while for a caller-owned `worktree_path` or the live checkout the message says a retry cannot help and names what can. The response's provenance compares (`build_older_than_lkg`, `build_source_warning`) run in the runner repo for a managed container, which shares its objects and refs and outlives it.

**Frontend build failures carry the compiler error.** `tsc`/`vite` print diagnostics (`error TS####`) to **stdout**; stderr usually holds only pnpm harness noise and is often empty. The prebuild captures **both** streams, embeds the tail in the returned error, and records it on the slot via the same plumbing a cargo failure uses (`<slot>/last-build.stderr` → the submission's `stderr_tail`; `last_build_stderr_capture` → `SlotHistory::last_error_detail` / `last_error_log`) — so a failed spawn-test never comes back with an empty error body.

**`frontend_only` still runs cargo.** A Tauri binary embeds `dist/` at `cargo build` time (`rust-embed`), so a fresh `dist/` is only picked up by recompiling. "Fast" means **don't re-fetch / don't reinstall unchanged node_modules / don't touch the live tree** — NOT "skip cargo." If you combine `frontend_only` with `use_lkg`/`allow_stale_fallback` and the spawned exe comes from LKG/stale reuse, the response carries `frontend_only_warning`: the reused exe embeds the OLD dist.

**`build_id`.** Every spawn-test response (sync 200 body and async poll body) carries `build_id` = the build submission id. It correlates with `GET /build/{build_id}/status`. Both the synchronous and `async: true` paths drive the same build-submissions state machine.

**`GET /build/{id}/status` reports the build's ACTUAL source root.** `worktree_path` on the submission is the cargo source root the build compiled — the `.spawn-<ref>/qontinui-runner/src-tauri` container for a `git_ref` build, `<caller-checkout>/src-tauri` for a `worktree_path` build, `project_dir` for a live-tree build — and `source` labels it with the same `worktree` / `worktree_path` / `live_tree` vocabulary the spawn-test response uses. It previously always reported the supervisor's live `project_dir` regardless of provenance, which made a worktree-spawned build look like it came from the live tree. Set before the build starts, so it is honest while the build is still in flight.

**Operational: the running supervisor binary must be rebuilt to carry newly-merged spawn code.** The motivating incident hit a supervisor binary that predated the merged `git_ref` support, so the param was unknown and silently dropped. After merging any spawn-test change, rebuild + restart the supervisor (`cargo build` then relaunch) before relying on the new behavior — the supervisor does not hot-reload its own code.

## CRITICAL: Manually Building the Runner Binary

**Strongly prefer letting the supervisor build** (via `POST /runners/spawn-test {rebuild: true}` or `POST /runners/spawn-named {name: "...", rebuild: true}`). The supervisor handles the frontend build, feature flags, slot selection, and deploy copy correctly.

If you **must** build manually, the command MUST match what the supervisor runs:

**Correct manual build command (exe mode):**

```bash
cd qontinui-runner
# 1. Rebuild the frontend so dist/ is fresh — Tauri embeds this at cargo build time.
npm run build
# 2. Build into a supervisor build-pool slot so the supervisor picks it up.
cd src-tauri
CARGO_TARGET_DIR=../target-pool/slot-0 \
    cargo build --bin qontinui-runner --features custom-protocol
# 3. Also build the sidecar roster into the same slot, in ONE --keep-going
#    invocation (seconds on the warm target dir): qontinui-shim (the identity
#    stub), qontinui-pr (the session CLI) and qontinui_profile (the CLI
#    POST /runners/pair-with-token shells out to). The runner materializes the
#    shim and the session CLI from next to its own exe; skipping this deploys
#    a stale stub and leaves the 0-byte qontinui-pr placeholder copy that the
#    runner's build.rs + tauri-build write, which the runner then puts on every
#    terminal's PATH. --keep-going keeps one sidecar's compile error from
#    costing the others.
CARGO_TARGET_DIR=../target-pool/slot-0 \
    cargo build --keep-going -p qontinui-runner -p qontinui-pty-holder \
        --bin qontinui-shim --bin qontinui-pr --bin qontinui_profile \
        --bin qontinui-pty-holder --features custom-protocol
```

**The sidecar roster is `build_monitor::RUNNER_SIDECARS`, and `SIDECAR_BUILD_ARGS` names exactly it** (a unit test pins both). `qontinui-pty-holder` is the odd one out: it is a bin of the workspace's `crates/pty-holder` package, not the runner package, so the invocation also names `-p qontinui-runner -p qontinui-pty-holder` (from a member dir cargo otherwise selects that package only), `declared_bin_targets` reads the workspace `members` as well, and `sidecar_build_args` drops `-p qontinui-pty-holder` for a ref that lacks the crate. The runner spawns the holder from `current_exe().parent()`; without it `terminal.pty_holder` falls back to an in-process PTY that dies with the runner. The supervisor passes only the roster bins the checked-out runner tree declares (`declared_bin_targets` reads its `src-tauri/Cargo.toml` `[[bin]]` names and `src/bin/` files; `sidecar_build_args` filters): `--keep-going` does **not** cover an unknown `--bin` — cargo rejects the whole invocation before compiling anything, so a `git_ref` spawn-test of a runner ref that predates `qontinui-pr` would otherwise lose the shim too. After cargo returns — on every outcome, not only success — each built sidecar is checked by name to exist AND be non-empty, with one WARN per sidecar that is missing or zero-length.

**What holds about a zero-length sidecar, and when.** The LKG carry never carries one — it judges the bytes it actually copied, because the slot is released before LKG capture and a queued build can rewrite the file in between — and it removes a zero-length copy already in the LKG dir. `deploy_sidecar` never deploys one, and on **every** outcome (copied, source empty, source missing, copy failed, same directory) removes a zero-length copy already beside the runner exe. `resolve_qontinui_profile_path` skips one, and the pair route runs a private temp copy of what it resolved, never the build directory's file. That is true **at deploy (runner start) time**, not for the runner's lifetime: the primary's sidecar directory is the runner's own cargo `target/debug/`, and tauri-build refills it with 0-byte placeholder copies on any non-pool build-script run (a `dev-start.ps1` rebuild, a manual `cargo build`) until the runner half of the plan (Phase 1a) lands. Temp and named runners deploy into a directory of their own that nothing else writes. And the supervisor's refusal is load-bearing on its own: on runner `origin/main` the materializer publishes any `is_file()` beside its exe — its size/format check is the runner's Phase 1b, not yet landed. Why: the runner's `build.rs` writes 0-byte `binaries/<name>-<triple>` placeholders, tauri-build copies them over `<target>/<profile>/<name>` on every build-script run, and while this supervisor built only `--bin qontinui-shim` the 0-byte `qontinui-pr` copy was what sat beside every runner it started — so `qontinui-pr create` exited 0 having opened no PR (plan `2026-09-27-qontinui-pr-zero-byte-sidecar-placeholder-published-as-session-cli`).

**Why `--features custom-protocol` is mandatory:** without it, the `tauri` crate compiles with `cfg(dev)` active and the binary loads the frontend from `devUrl` (`http://localhost:1420`) instead of embedding `dist/`. No Vite dev server is running, so the webview would show `ERR_CONNECTION_REFUSED`.

**Why you must build into a slot dir:** the supervisor's `resolve_source_exe` picks the source exe from `last_successful_slot` first, then scans other slots, and reaches the non-pool cargo target dir only as a last-resort fallback — or by adopting it over a staler slot, which requires a vouched provenance sidecar your manual build does not write. On every runner start it copies the source over `target/debug/qontinui-runner-{id}.exe` — so building into a non-pool `target/` means the supervisor may overwrite it with a stale slot exe. It is also the only build that produces **no provenance sidecar**, so if resolution ever does reach it, the start is refused as unverified (see "Exe resolution order" below) unless you opt in explicitly.

**Supervisor source of truth:** the exact args are assembled in `src/build_monitor.rs::run_build_inner`. If this doc drifts from that code, that file wins.

## Test Runner Binary Paths

### Target directories by spawn mode

| Directory | Purpose | Who writes it |
|-----------|---------|---------------|
| `target-pool/slot-{0,1,2}/debug/` | Supervisor parallel build pool (default 3 slots). Each spawn with `rebuild: true` claims a slot and sets `CARGO_TARGET_DIR` to the slot dir. | Supervisor via `run_cargo_build` |
| `target/debug/` | Non-pool build output — a manual `cargo build`, and everything `dev-start.ps1` compiles. Used as a last-resort fallback when no slot exe exists, **or** adopted over a staler slot when it proves what it is (see "A newer local build wins" below). | Manual `cargo build`, `dev-start.ps1` |

### Exe resolution order (when `rebuild: false`)

`resolve_source_exe()` in `src/process/manager.rs` picks the binary in this order:

1. `target-pool/slot-{last_successful_slot}/debug/qontinui-runner.exe`
2. Any `target-pool/slot-{k}/debug/qontinui-runner.exe` that exists on disk
3. The **non-pool cargo target dir**, resolved through cargo's OWN target-dir
   precedence — `CARGO_TARGET_DIR` → `build.target-dir` from the applicable
   `.cargo/config.toml` → the workspace default `<runner>/target` — taking the
   first candidate that actually holds a runner exe.

…with one **override on 1/2**: a non-pool build that is NEWER than the picked
slot and can prove what it is beats that slot. See the next section.

#### A newer local build wins over a staler slot

`dev-start.ps1` compiles the runner with **no `CARGO_TARGET_DIR`**, so its
artifact lands in the non-pool `target/debug/`. While that path was reachable
only as preference 3 ("no slot has an exe"), and slots effectively always
exist, an operator rebuild was discarded *by construction* while the console
printed "Runner binary rebuilt". Measured 2026-08-29: the operator's build
landed at 15:59Z, the supervisor resolved slot 0 (built 22:31Z the previous
day), and two rebuilds in a row silently ran 17.5-hour-old code.

Resolution now compares the two and **prefers the newer local build**, but only
when `local_build_is_adoptable` — a vouched (`live_tree` / `origin_main`)
provenance sidecar that is **at least as new as the exe it describes**. mtime
says *when* a file was written, not *what is in it*, so an unidentified artifact
is never promoted over a slot on mtime alone. The sidecar-freshness half is what
stops `npm run tauri dev` — which rewrites the same path without
`custom-protocol`, writes no sidecar, and shows "refused to connect" when
launched standalone — from being adopted on the strength of an older stamp it
did not write.

When the local build is newer but NOT adoptable, the slot still wins and the
operator is told plainly, at WARN, that their build is not what is running.
Adoption itself logs at INFO — it is the healthy outcome, and putting it at WARN
would train the reader to skim past the line that matters.

**The two outcomes are different `ExeOrigin`s, and the difference is
load-bearing.** Adoption reports `adopted_local_build:<precedence-level>`;
the last-resort fallthrough reports `cargo_target_dir:<precedence-level>`. They
are the same *path* under opposite *conditions* — "something better existed and
proved itself" versus "nothing better existed and this has no identity" — and
both are slot-less. The `LEGACY_EXE_FALLBACK` dev-state
(`src/dev_action/states.rs`) keys on the FALLTHROUGH origin via
`ExeOrigin::is_legacy_fallback()`, **never** on `slot_id.is_none()`: that
spelling reported the 2026-06-07 white-screen incident state on every healthy
`dev-start.ps1` rebuild, feeding a risk model (`dev_action::policy`) that can
route a start to the LKG binary — i.e. to code OLDER than the operator just
built, re-creating the defect adoption exists to fix.

An explicit LKG request never reaches any of this: `source_exe_override`
short-circuits resolution upstream.

**`GET /builds` answers "is my build what runs?" without starting anything.**
`pool_behind_local_build` is non-null whenever the picked slot is older than the
local build, and carries `adopted` (true = the local build runs; false = the
slot runs and your build does not), plus `legacy_path`, both mtimes,
`picked_slot_id`, `target_dir_source`, `local_build_sha` / `local_build_source`
(`null` = no sidecar, which is also *why* `adopted` is false) and the same
message the log carries. It is derived from the same evaluator the start path
runs, so the two can never disagree. The adjacent `legacy_target_debug_warning`
is the **opposite** direction (legacy older than every slot) and the two are
mutually exclusive by construction.

**Preference 3 used to be a hardcoded `<runner>/target/debug/`, and that was a
verification-integrity defect.** Every build on this fleet exports
`CARGO_TARGET_DIR=<runner>/src-tauri/target` (cargo-guard.sh, the dev docs, and
every agent told to reuse the warm shared target dir), so cargo wrote to the
override while the supervisor read the un-overridden default — where a
**54-day-old** artifact was still sitting. Measured 2026-08-06:

```
qontinui-runner/target/debug/qontinui-runner.exe            2026-06-12 17:29  259,355,136 B
qontinui-runner/src-tauri/target/debug/qontinui-runner.exe  2026-08-06 02:54  340,434,432 B
```

A `spawn-test {rebuild:false}` meant to verify a branch launched the June
binary; it came up healthy and served the UI Bridge, so nothing looked wrong —
the test simply measured the wrong code. Repointing the constant at
`src-tauri/target` would have inverted the bug onto every environment that sets
no override, hence the precedence ladder.

**A unit-test build reads neither ambient rung.** `SupervisorConfig.ambient_target_dir`
is `AmbientTargetDir::Read` in production and `Ignore` when `from_args` runs
under `cfg(test)`, so the ladder is the workspace default alone: a test never
resolves a runner exe through the developer's `CARGO_TARGET_DIR` or a
`.cargo/config.toml` above the checkout. A session's `CARGO_TARGET_DIR` once
named a runner target holding a real exe, and two restart tests started it; the
runners outlived the suite (coord finding `46f09ce5`, #253). Two things it does
not cover, and one test, `config::tests::no_test_config_is_rooted_at_the_working_directory`,
holds both by scanning every `.rs` file under `src/` and `tests/`:

- **The candidates under `project_dir` itself** (slots, LKG, workspace default).
  A project dir of `.` makes `runner_npm_dir()` return `""`, so all of them
  resolve against the working directory. A test state therefore roots its
  config in an empty tempdir (`config::config_over_an_empty_runner_tree`), and
  the scan fails on the literal working-directory spellings it lists
  (`working_directory_needles`), split across lines or not: `--project-dir .`,
  `--project-dir ./`, `--project-dir=.`, `-p .` and `-p.`, and a `project_dir`
  field or assignment of `PathBuf::from(".")`, `PathBuf::new()`, `".".into()`
  or `"".into()`. It matches spellings, not paths: a single-component relative
  project dir (`src-tauri`, whose parent is also `""`) behaves the same and is
  not caught.
- **Integration tests under `tests/`**, which link the library without
  `cfg(test)`: `from_args` gives them `Read`. So no file there calls
  `from_args` (the scan fails on one that does); one that needs a config builds
  a `SupervisorConfig` literal that sets `ambient_target_dir: AmbientTargetDir::Ignore`.

**No test reaches the live runner on port 9876 either.** A box that runs the
suite can have a live runner there that hosts other people's sessions, and a
fixture that registers a primary on its port is one flipped default (`running`,
`pid`, `runner_port_open`) away from a `force` stop: a terminal `POST /drain` and
a close request. So `RunnerConfig::default_primary()` (9876) is for production
alone. A unit test takes `RunnerConfig::test_primary()`, on a port nothing holds
(`test_ports::unheld_port`, one per test process), which is also what `from_args`
seeds under `cfg(test)`. An integration test takes `test_primary()` and
`new_state(..)` from `tests/common`, since the library it links has the real port
in `SupervisorState::runner_api_port`. Production code that calls the primary
uses that field, never the `RUNNER_API_PORT` constant, which no fixture can move;
the one exception is the device-credential mint (`DeviceSources::ambient`), which
only `AmbientCoord::Read` builds.
`test_ports::tests::nothing_names_the_live_runner_port_without_a_reason` fails on
a new mention of the port anywhere under `src/` and `tests/`; a mention that is
only data gets a row, with its reason and count, in
`src/test_ports/live_port_scan/permitted.rs`.

**A unit-test build touches no real `boot.id` either.** The boot id resolves
through `SupervisorConfig.ambient_user_dirs` (`config::AmbientUserDirs`, above):
`Read` in production, and `Ignore` when `from_args` runs under `cfg(test)`, where
`SupervisorState::new` mints a fresh id and neither reads nor creates
`qontinui-supervisor/boot.id`. `At(<tempdir>)` is how a test proves the state reads
the config (`state::tests::a_state_takes_its_boot_id_from_the_configured_user_dirs`).
An integration test names `Ignore` or `At` in its struct literal, and
`config::tests::no_user_dir_resolver_outside_ambient_user_dirs` fails a `Read` named
outside `from_args` and the reasoned exceptions it lists.

**A unit-test build reaches no ambient coord either.** `SupervisorConfig.ambient_coord`
decides where every supervisor path that reaches coord goes: the dev-action
client (the expectations GET at every mint, `dev_action::prepare_action`, and the
attribution watcher's snapshot POST), the fleet budget publish, the serving-watchdog alert, the
resource sample, the CI-runner registration-token fetch and the lineage proxy,
all resolved by the one resolver, `coord_client::coord_base`. The publishes that
attach a device JWT resolve the base FIRST, so under `Ignore` they read no
`machine.json` and mint nothing from the runner. `AmbientCoord::Read` is production
(`COORD_HTTP_URL`, else the active profile's `coord_url`); `from_args` picks
`Ignore` under `cfg(test)`, which makes no request and reads none of the
environment, `profiles.json` or `machine.json`; `At(<url>)` is how a test plants
rows (`dev_action::test_support::serve_planted_expectations`). It replaced a
`cfg!(test)` return in the POST that an integration test never took and that
left the read open, so `restart_runner`'s `use_lkg: None` branch could turn on
production rows (coord finding `ab7c97d7`). An integration test names `Ignore` in
its struct literal, and `config::tests::no_test_config_reads_the_ambient_coord`
fails on an `ambient_coord` field set to `Read` outside `from_args` (a source scan
of field and binding forms, so a value passed through a local is not caught).
The identity follows the same value: a device-authed publish takes its
`fleet::DeviceSources` from `DeviceSources::for_access`, which reads
`machine.json`, the seeded JWT rungs and the primary runner's mint under `Read`
only. Under `At(<stub>)` it reads none of them, so the budget and the resource
sample skip for want of a device id and the serving-watchdog alert goes to the
stub with no identity; a test that wants one passes `DeviceSources::fixture`
through the `_from` seams. The dev-action snapshot POST follows the same rule:
it reads `ingest::resolve_device_id` / `resolve_tenant_id` under `Read` only.
`config::tests::no_ambient_coord_resolver_outside_coord_base` is a source scan
with an exact per-file count for each spelling: a `COORD_HTTP_URL` literal, a
literal ending in `profiles.json`, a `"coord_url"` literal, a `coord_url:`
field, a literal ending in `COORD_URL`, `load_machine_file`, and a
`::ambient(` call. Each is allowed only in its sanctioned files —
`coord_client.rs`; `process/instance_root.rs`, which projects `profiles.json`
into a subject's home; `symbol_watcher/`, a separate CLI subcommand outside the
switch by design with its own `QONTINUI_COORD_URL`; `fleet.rs`; and
`dev_action/ingest.rs`'s private machine-file reader — and a count that moves
in a sanctioned file fails the scan as surely as a match anywhere else.
It matches spellings, not behaviour: a path assembled another way
(`concat!("profiles", ".json")`, `.with_extension("json")`), or a
`DeviceSources { .. }` struct literal built by hand from its `pub(crate)` fields,
is not caught.

**The preference-3 FALLTHROUGH refuses rather than spawning silently.** (An
adopted local build is unaffected — it carries a vouched sidecar by
construction, which is this gate's own allow condition.) A fallthrough artifact
carries no provenance sidecar, so its build identity is unknown — and unknown
reads as *refuse*, not as *fine* (`unverified_exe_gate`). The start fails with
`409 {"error": "unverified_runner_exe"}` naming the resolved path, its mtime,
its build identity and which target-dir precedence level produced it. Slot
artifacts are unaffected — they keep `start_provenance_gate`'s posture (refuse
only on positive evidence of a foreign tree). Two explicit opt-ins keep the
"run whatever exists" case available, and **both state the staleness in the
response** instead of going quiet:

- `spawn-test` / `spawn-named` body `{"allow_stale_fallback": true}`;
- supervisor env `QONTINUI_SUPERVISOR_ALLOW_UNVERIFIED_EXE=1`.

**Every spawn response (and `GET /runners`) now carries `source_exe`** —
`{path, origin, slot_id, target_dir_source, mtime, build_sha, build_source,
unverified_warning}`. `origin` distinguishes `slot-N` /
`adopted_local_build:<level>` / `cargo_target_dir:<level>` / `pinned_override`;
`target_dir_source` is non-null for BOTH non-pool origins, so the
env-override-vs-workspace-default split is visible on the adoption path too. Nothing reported the path before, which is the whole
reason the stale spawn survived a full manual-test iteration.

Every runner start copies the resolved source exe to its `config::runner_exe_copy_path` — `target/<profile-dir>/qontinui-runner-primary.exe` for the primary (the profile of the artifact deployed), `target/debug/runners/<pool-name>/qontinui-runner.exe` for temp/named runners — so the build artifact is never locked by a running process. The sidecar roster (`build_monitor::RUNNER_SIDECARS`: `qontinui-shim`, `qontinui-pr`, `qontinui_profile`, `qontinui-pty-holder`) rides along: the supervisor builds all four into the same slot right after the runner build (one fail-open `--keep-going` invocation), preserves them in the LKG dir, and on every start copies the three the runner resolves beside its own exe — the `qontinui-shim` stub, the `qontinui-pr` session CLI and the `qontinui-pty-holder` — from next to the source exe to next to the exe copy (`deploy_sidecar` in `src/process/manager.rs`). `qontinui_profile` is built and carried but not deployed: nothing in the runner resolves it beside its exe; `POST /runners/pair-with-token` resolves it from the non-pool `target/debug/` and `target/release-checked/`, the slots, `target-pool/primary/` and the LKG dirs, and runs a private temp copy of it (with `kill_on_drop`), never the file in place. The `qontinui-git-credential` helper is deployed the same way (from the source exe's dir, else the non-pool `target/debug/`), because the runner also finds it only via `current_exe().parent()`. The runner materializes terminal identity shims and the session CLI from next to its own exe (`current_exe().parent()`), so a missing/stale sidecar breaks pane claude launches — a failed sidecar build/copy logs a WARN naming the sidecar (e.g. "identity shims will be stale") but never fails the build or start. A **zero-length** sidecar is never deployed, and no zero-length copy survives a deploy beside the runner exe — at start time; the primary's `target/debug/` can be refilled with one by a later non-pool build until the runner's Phase 1a lands (see "Correct manual build command").

### Last-known-good (LKG) fallback for agents

The supervisor preserves the most recently successfully-built runner exe of each profile at `target-pool/lkg/<profile-dir>/qontinui-runner.exe` (`lkg/debug/` from pool builds, `lkg/release-checked/` from primary builds; a legacy flat `target-pool/lkg/` is still read as the dev LKG) after every successful **vouched** (`live_tree` or `origin_main`) `cargo build`. Slot dirs can be clobbered by a subsequent failed build that overwrites or partially-deletes the slot's exe; the LKG copy is independent and survives those events. A sidecar `lkg.json` beside it records `{built_at, source_slot, exe_size, sha, source, profile}` and is hydrated into `state.build_pool.last_known_good` (dev) / `release_checked_lkg` at supervisor startup so it survives restarts.

**Override builds are never promoted to LKG; vouched builds are.** A `spawn-test {git_ref}` / `{worktree_path}` build of a foreign tree carries `provenance.source == override`; `update_lkg_after_success` skips LKG promotion for it entirely (the slot's exe + provenance sidecar are still written — only LKG is gated) and logs `skipping LKG promotion (override build of <path>)`. This is the root fix for the 2026-06-05 incident where a branch exe became LKG and a restart deployed it to the primary. The gate is `BuildSource::is_vouched()` — it promotes BOTH `live_tree` AND `origin_main` (the default primary rebuild path, which materializes an `origin/main` worktree — see "Primary rebuild builds origin/main by default" below) and skips only `override`. So `lkg.json` records `source: "live_tree"` **or** `source: "origin_main"` (taken from `provenance.source`, never hard-coded). `sha` is the git SHA of the built tree (the `origin/main` resolved sha for an `origin_main` build; the live tree's HEAD for a `live_tree` build; `null` if the git probe failed). Legacy `lkg.json` files predating these fields still hydrate: missing `sha` → `null`, missing `source` → `live_tree`.

**When this matters.** Multiple concurrent agents share the build pool. Agent A's broken build can leave the slots in a state where Agent B's `spawn-test {rebuild: false}` would either fail or run a worse binary than the LKG. If Agent B's own changes are *already in the LKG* (because Agent B's edits predate the most recent successful build), Agent B can pin to the LKG instead of waiting for the slots to recover.

**The comparison rule — agents MUST do this themselves; the supervisor does not enforce it.**

1. Read LKG metadata from `GET /health` → `build.lkg.built_at` (RFC3339), or `GET /builds` → `lkg.built_at`. Both surface the same value.
2. Take the maximum mtime across every file you've changed in the runner workspace (`stat -c %Y` on Linux, `(Get-Item path).LastWriteTime` in PowerShell, etc.).
3. Compare:
   - **`max(mtime of changed files) <= lkg.built_at`** → the LKG was built AFTER your changes, so those changes are already compiled into the LKG binary. Safe to spawn with `{rebuild: false, use_lkg: true}`.
   - **`max(mtime of changed files) > lkg.built_at`** → the LKG predates your changes. Pinning to it would silently run stale code. You must rebuild instead.
4. If you have NO uncommitted changes, the LKG always covers you (any clean checkout's tracked files have mtimes from the original git checkout, which is older than every build).

**Why timestamps for UNCOMMITTED edits.** For bytes you edited in a working tree and never committed, there is no sha to compare — mtime answers "do the bytes I edited live in this binary" directly. The risk case (agent edits file at T1, LKG at T0 < T1) is exactly the case where the comparison correctly says "do not use LKG."

**But mtime CANNOT answer "does this binary contain commit X" — use `commit_provenance`.** `git checkout` rewrites mtimes wholesale, so a binary built from a branch parked 72 commits behind `origin/main` has perfectly fresh mtimes while missing all 72 commits. That is precisely how a landed fix came to read as a regression. `GET /lkg/coverage` therefore also returns a **commit-based** block:

```bash
# What commit is the LKG built from, and is it merged truth?
curl -s '127.0.0.1:9875/lkg/coverage' | jq '.data.commit_provenance'
# → {"lkg_sha": "…", "lkg_source": "origin_main",
#    "behind_origin_main": 0, "is_ancestor_of_origin_main": true,
#    "contains_query": null, "contains": null}

# Definitive: is MY fix in the LKG binary?
curl -s '127.0.0.1:9875/lkg/coverage?contains=<fix-sha>' | jq '.data.commit_provenance.contains'
# → true  = the commit IS in the binary
# → false = provably absent
# → null  = NOT COMPUTABLE (no LKG sha, or a sha unknown to the local object db).
#           null must NEVER be read as false.
```

`contains` is `git merge-base --is-ancestor <contains> <lkg_sha>` computed server-side. Prefer it over `file_newer_than_lkg_secs` whenever the question is about a commit rather than an uncommitted edit.

**API.**

```bash
# Inspect LKG state
curl 127.0.0.1:9875/health   | jq '.build.lkg'
curl 127.0.0.1:9875/builds   | jq '.lkg'
# → {"built_at": "2026-04-26T15:30:00Z", "source_slot": 1, "exe_size": 253749760, "sha": "a1b2c3d4e5f6", "source": "live_tree"}
# → null if no successful build has happened yet on this checkout

# Spawn a test runner pinned to LKG (no rebuild)
curl -X POST 127.0.0.1:9875/runners/spawn-test \
     -H 'content-type: application/json' \
     -d '{"rebuild": false, "use_lkg": true, "wait": true}'
# Response includes: "used_lkg": true, "lkg": {"built_at": ..., "source_slot": ..., "exe_size": ...}
```

**Interaction with `rebuild`.**

| `rebuild` | `use_lkg` | Behavior |
|-----------|-----------|----------|
| `false`   | `false`   | Default. Uses freshest slot exe via `resolve_source_exe`. |
| `false`   | `true`    | Skip the build, run from the dev LKG, `lkg/debug/qontinui-runner.exe` (a legacy flat `lkg/qontinui-runner.exe` is read as the dev LKG only). The primary's `use_lkg` reads its own profile's, `lkg/<profile-dir>/`. |
| `true`    | `false`   | Build, then run the freshest slot exe (which is the just-built one). |
| `true`    | `true`    | Build, then run from LKG. On build success, LKG is updated first, so this runs your fresh build. On build failure the request fails — `use_lkg` is NOT an automatic build-failure fallback; the agent decides whether to retry without `rebuild`. |

**LKG capture happens after every successful build** in `build_monitor.rs::update_lkg_after_success`. Capture is best-effort — failures are logged but do not fail the build itself. The previous LKG stays intact if the new copy can't be written. Only real `cargo build` success updates LKG; the `cargo check` prewarm path does not.

### spawn-test / spawn-named `{rebuild: true}` behavior

**Synchronous by default.** The HTTP request blocks for the entire build+spawn cycle: always for spawn-named, and for spawn-test unless the body sets `async: true`. spawn-named has no `async` field, and serde ignores an unknown key there, so `async: true` on it still blocks. With `async: true`, spawn-test reserves the port, registers the build with the build-submissions state machine, and answers `202 {submission_id, id, port, poll_url, …}` immediately. The same build+spawn future then runs detached. `GET /build/{submission_id}/status` carries the terminal outcome, and its `spawn` field holds the status and body the synchronous call would have returned (`SpawnTestRequest::r#async`, the `want_async` branch of `spawn_test`). The steps are the same on both paths:

1. **Port reservation** — atomically claims a free port (9877-9899) and inserts a placeholder.
2. **Build** — acquires a build pool permit (blocks if all slots busy), runs `npm run build` (serialized via `npm_lock`), then `cargo build --bin qontinui-runner --features custom-protocol` with `CARGO_TARGET_DIR` set to the slot dir.
3. **Spawn** — snapshots the paired state into the runner's instance dir (a `paired_profile_id` snapshot, else the primary's live `paired_user.json` + `auth_tokens.enc`; nothing under `fresh_device_identity: true`), reported as `paired_state` (`status: "fresh_device_identity"` for a flagged spawn), copies the built exe to `target/debug/runners/<pool-name>/qontinui-runner.exe`, and launches the process. Once the child answers `/health`, its `coordCredential` block is relayed as `coord_credential` (a typed `unknown` when it could not be read). Expect `posture: "unknown"` from a freshly booted child: its device-JWT refresher has usually not completed a pass by first `/health`, so re-read the child's own `/health` to judge the copied pairing. A Linux spawn-test or spawn-named that can only end in `no_display` is refused before the build starts. **The copy does not isolate the primary from a child built from the wrong source.** Every runner from qontinui-runner `c0f11c35a` on lists the primary's bare-default `paired_user.json` among its own binding-store candidates. One built from source containing qontinui-runner `c0f11c35a` but not the #1756 fix (`5e24b941c` + `90cc00b1d`) also renames that file to `paired_user.json.superseded-<date>`. The primary's refresher then idles on `runner not paired yet` until its device JWT expires. This happened three times on merytshost 2026-09-23..25. Default `rebuild:false` runs an existing exe whatever its age (the freshest slot exe, or the LKG under `use_lkg: true`), so it can spawn such a child. With `rebuild:true`, the source depends on the door:
   - **spawn-test** builds `origin/main` by default, and `origin/main` carries the fix. That default comes from `resolve_spawn_build_source`, whose only two call sites are on the spawn-test path; see "Build provenance: spawn-test builds `origin/main` by DEFAULT" above. On this door, an explicit `from_working_tree: true`, or a `git_ref` / `worktree_path` naming an older tree, builds one that may lack the fix.
   - **spawn-named** has no source selector. Its rebuild goes through `build_monitor::run_cargo_build_with_requester`, which always compiles the shared live checkout (`BuildSourceKind::LiveTree`).
   - **`POST /runners/{id}/restart {rebuild: true}`** on a temp or named runner also compiles the live checkout, because `BuildTree::compiles_origin_main` is gated on `is_primary()`.

   The last two doors build whatever commit the shared checkout is parked on, and that commit may lack the fix. So after a temp or named spawn on a box whose primary matters, check the primary's `<data_local_dir>/com.qontinui.runner/`. Symptoms and recovery are in qontinui-claude-config `knowledge-base/qontinui-specific/dev-supervisor.md` → "Key facts about temp runners" item 9.
4. **Optional wait** — if `wait: true`, polls `GET /health` on the spawned runner every 2s until healthy or `wait_timeout_secs` (default 120s) elapses.

**Timeouts:**
- **Build watchdogs: NO-PROGRESS, not wall-clock** (2026-08-03). A cargo build is bounded by two budgets. The **no-progress watchdog** (default 20 min, override `QONTINUI_SUPERVISOR_BUILD_NO_PROGRESS_SECS`, clamped [60, 7200]) kills the build only after it has produced *nothing* for that long — no new cargo output **and** no new artifact under the slot's `CARGO_TARGET_DIR` (`debug/deps`, `debug/incremental`, `debug/build`, `debug/.fingerprint` mtimes, plus each `debug/build/<pkg>/<hash>/out` — where cargo's per-unit layout writes, having no `deps/` — and each `debug/incremental/<crate>/<session>`; `release-checked/` in place of `debug/` for an optimized primary build). The **absolute backstop** (default 6h, override `QONTINUI_SUPERVISOR_BUILD_TIMEOUT_SECS` — the historical name, clamped [300, 86400]) only catches a build that churns forever. The error names which budget fired.

  The single wall-clock cap is gone because it measured **load, not stuckness**: 5400s killed a build at 2650 of ~2800 compile units with rustc actively working, on a box carrying 6-7 peer cargo builds. Worse, the kill classified as an environmental failure, so the poisoned-slot self-heal wiped the slot and the retry started **cold**. Two consequences are now pinned by tests: the artifact probe is what keeps a silent multi-minute single-crate `rustc` from reading as wedged, and **a timeout never triggers the slot wipe** (`build_monitor::should_self_heal_slot`) — a timed-out build's incremental cache is kept so the retry starts warm.
- **Queue timeout: bounds the QUEUE only.** `queue_timeout_secs` bounds the phases where the request is blocked on a lock — for a build in a managed `.spawn-<ref>` container (the default `origin/main` build or a `git_ref`) first that container's lock (see "A `.spawn-<ref>` container is in use while its lock is held"), then the pre-permit memory guard and a cargo permit (`AwaitingSlot`) and the serialized frontend lock (`AwaitingNpmLock`, which a worktree build waits on twice: in its frontend prebuild and again before `pnpm run build`), which get what the container wait left of the budget. **Only time spent in those phases is charged** — the clock does not run while the build works under its permit (`SlotHeld` / `BuildingFrontend`), and `Compiling` stops it for good — so no value of `queue_timeout_secs` can 504 a build that is already compiling, and work between two waits is never charged to the second. Until 2026-08-03 it wrapped the whole build+spawn future despite its name and docs, so "don't make me queue >60s" also abandoned the caller's live compile at 60s, discarding everything it had built. The timeout message still NAMES the blocked phase — "waited Ns, blocked on the frontend (pnpm) lock with M cargo permits free" vs "waited Ns for a cargo build slot" — so the error tells you whether it was slot exhaustion or frontend serialization. `GET /builds` surfaces the same contention via `npm_lock_held` (bool, best-effort sample) and `npm_lock_waiters` (count of spawns blocked on the frontend lock); free `available_permits` with `npm_lock_held: true` does NOT guarantee a prompt start. A spawn waiting >60s on the frontend lock while cargo permits are free emits a `tracing::warn!` in supervisor.log.
- **Wait timeout:** configurable via `wait_timeout_secs` (default 120s). Only applies when `wait: true`. Returns successfully even if the runner doesn't become healthy — `status` field will say `"timeout"`.
- **No-wait mode:** pass the `X-Queue-Mode: no-wait` header to get an immediate 503 with queue info instead of blocking on a full pool, or on a spawn container another build holds (`spawn_container_busy`, naming the holder). The check runs inside the build future (`execute_spawn_build_inner`). So an `async: true` spawn-test still answers 202, and the 503 lands in the submission's `spawn` outcome.

If the build fails, the placeholder port reservation is cleaned up and the error is returned.

**Every outcome names the runner it reserved.** `spawn_test` mints the runner id
and reserves its port *before* the build begins, but only the success body used
to name them: every failure body rendered from a `SupervisorError` carried
`{"error": …}` and nothing else. Since the id is the caller's only handle on
`GET /runners/{id}/logs` and `POST /runners/{id}/stop`, a caller whose spawn
failed could not read why or clean up after itself.
`routes::runners::attach_spawn_identity` now merges `id` / `port` / `api_url` /
`ui_bridge_url` / `logs_url` / `stop_url` into **both** arms of
`execute_spawn_build` — the same uniformity contract `attach_build_slot_id`
already has, and pinned by the same style of test.
Once the build's tree is prepared (a managed `git_ref` / default `origin/main`
worktree, or a validated `worktree_path`), a failure body also carries the same
build-tree fields as the success body: `source`, `git_ref` /
`git_ref_resolved_sha`, `worktree_path`, `schemas_path` / `schemas_sha` /
`schemas_is_shared`, and for a managed worktree `schemas_pin_ref` /
`schemas_pin_source`. One renderer writes them on both arms
(`SpawnBuildTree::attach`). The fields matter most on a compile failure against
the schemas sibling, where the caller needs to know which schemas commit was
built. They describe the tree that was built or attempted, not the exe that ran (`source_exe` says that). A failure before the tree was ready carries none of them. A failed
primary `origin/main` rebuild names the same two commits in its stored
`BuildFailed` error (`manager::name_the_primary_rebuild_tree`).
A build that panics answers the same way, with `status: "panicked"`: `finish_spawn_build`
catches it where the reservation is known, then frees the dedup key. `submit_spawn`'s own catch
stays as the backstop that keeps a panic from leaving the submission `Running`.

### A lost spawn-test answer

A synchronous `spawn-test {rebuild: true}` holds its HTTP connection open for
the **entire** build (40-50 min cold) without writing a byte. That made a
supervisor restart during a build produce a **split brain**, observed twice:

1. Axum's `with_graceful_shutdown` drops the **listener** the instant a shutdown
   is signalled, so port 9875 frees immediately and the **replacement**
   supervisor binds it — answering `GET /runners/<id>/logs` with
   `Runner not found` from its own empty in-memory registry.
2. It then waits for in-flight **connections**, which this handler holds for the
   rest of the build. The OLD process therefore stayed alive, still compiling,
   addressable by nobody — the "orphaned build".
3. When that zombie was finally force-killed (`restart-supervisor.ps1`
   escalates ~10s after the graceful POST), the caller's connection closed with
   no response written at all: `curl` reports `HTTP=000`.

Three changes close it, and they are load-bearing together:

- **`main::shutdown_signal` arms a bounded drain** (`SHUTDOWN_DRAIN_DEADLINE_SECS`,
  10s) at **signal** time. The pre-existing `HARD_EXIT_DEADLINE_SECS` watchdog is
  armed only after `serve_future.await` returns — i.e. after the very thing that
  hangs — so it could never bound this. Exiting is also what **reaps the build**:
  `GuardedCommand` wraps every build tree in a `KILL_ON_JOB_CLOSE` job, so
  *staying alive* is what orphaned it.
- **The synchronous wait is shutdown-aware.** It races `await_terminal` against
  `state.shutdown_signal()` and answers **503** `spawn_abandoned` naming the
  reserved `id`, `port` and `build_id`. "Abandoned" is deliberately distinct
  from both "failed" and "succeeded" — the caller must be able to tell
  *it did not happen* from *it worked and I was not told*.
- **`GET /runners/spawn-test/in-flight`** recovers the id when no answer arrived
  at all (a client-side timeout, a hard kill). It reads the single-flight index,
  which already holds `(submission_id, runner_id, port, action)` keyed by
  requester, so it is exact — unlike polling `GET /runners` and guessing by
  `requester_id`. Each row names its action, so the caller can reach the verdict
  as well as the runner.

**Registrations are deliberately NOT persisted across a restart.** A temp runner
is terminated by the kill-on-exit JobObject when the supervisor process exits, so
a persisted registration would point at a dead process — a different way of
losing the state, dressed up as durability. The contract is instead: bound the
abandonment window, reap the build with the process, and *tell the caller*.

**Nothing in-process restarts the supervisor.** There is no watchdog, self-update
or config-reload path that does — `POST /supervisor/restart` is reachable only
over HTTP, and `symbol_watcher` is a separate binary that never touches
supervisor lifetime. A restart observed around a spawn-test came from outside
(`scripts/restart-supervisor.ps1`, `dev-start.ps1 -Supervisor`).

**FIXED (2026-07-22): spawn-test `rebuild: true` no longer compiles the shared working checkout.** It builds a supervisor-owned `origin/main` worktree — see "Build provenance: spawn-test builds `origin/main` by DEFAULT" above. The old hazard (the supervisor didn't fetch, didn't compare against any expected ref, and silently produced a binary from whichever feature branch a peer session had `git switch`ed the shared checkout to) is structurally gone: the build source is no longer the shared checkout at all, so no amount of branch-parking by a peer can reach it.

The old workaround — "build locally in a worktree off `origin/main` and `cp` the exe into `target-pool/slot-N/debug/`" — is **obsolete**; that is now exactly what the default does. **Do not `git switch` the shared checkout to work around a stale spawn**; it touches state another agent's session may be using, and there is nothing left to work around.

Verification surfaces (still the right thing to check before drawing conclusions from a spawned runner):

1. **`build_sha` on the spawn-test response** — the full 40-char SHA the binary was compiled from. Settle containment exactly with `git merge-base --is-ancestor <fix-sha> <build_sha>` rather than reasoning from timestamps.
2. **`build_source` / `source`** — `origin_main` for the default. Anything else means you (or a stale caller) asked for a different tree.
3. **`build_source_warning`** — non-null only when the compiled tree is behind or diverged from `origin/main`, with the behind-count and the remedy.
4. **`GET /runners`** — every runner carries `build_sha` / `build_source` / `build_source_root` / `build_built_at` for the exe it is actually running. (`stale_binary`, next to it, is an **mtime** comparison and cannot see commit staleness — prefer `build_sha`.)

### Primary rebuild builds origin/main by default

A **primary** rebuild-restart (`POST /runner/restart {rebuild: true}` → detached `manager::restart_runner`) does **not** compile the contested working checkout by default. It materializes a fresh `origin/main` worktree via `spawn_worktree::prepare_worktree(project_dir, "origin/main")` — which fetches origin itself and pins the `qontinui-schemas` sibling to the sha origin/main's `.github/sibling-pins.conf` declares (else schemas `origin/main`) — and compiles that worktree's `src-tauri`. The resulting build is provenance-classified `origin_main` (a third `BuildSource` alongside `live_tree` and `override`): it is LKG-eligible and allowed to start as the primary, so the primary always runs latest-green-main and the 2026-06-07 silent-stale-build incident cannot recur. A `log::info!` (and a `Build` log entry) names the chosen source + resolved sha before the build so the next operator restart self-documents which commit the primary will run.

- **Escape hatch:** `POST /runner/restart {rebuild: true, from_working_tree: true}` reverts to the legacy behavior — compile the live working tree (`project_dir`, provenance `live_tree`) — for the rare case the operator deliberately wants the primary to run uncommitted local changes. **The canonical WIP-test path is a temp runner via spawn-test, not the primary.**
- **Scope — the two RESTART doors, keyed on the runner, not on the route.** `restart_runner_by_id` selects the origin/main build with `build_tree.compiles_origin_main(is_primary())`, so **both** restart doors apply it: `POST /runner/restart` and `POST /runners/primary/restart` each compile `origin/main` by default. Named/temp runners keep the legacy live-tree build through either door — `is_primary()` is already false for them, so the build-source argument is inert there. spawn-test is unchanged (see the spawn-test hazard above).

  **One other build path still puts a `live_tree` build under the primary, and this policy does NOT cover it:**

  - `POST /runner/fix-and-rebuild` builds the live tree (`BuildSourceKind::LiveTree`) — for a `dev` primary into a pool slot via `build_monitor::run_cargo_build` (*"Runner rebuilt (restart manually to apply)"*), for an optimized primary into `target-pool/primary/<profile-dir>/` via `primary_start::primary_build` (*"Runner rebuilt into target-pool/primary/release-checked/; POST /runner/restart (no rebuild) applies it"*). Either way a subsequent no-rebuild restart then starts the primary on the contested checkout. Same outcome as the defect fixed below, reachable through a different door.

  `manager::restart_all` used to build the same way; it had no caller, so it was deleted rather than converted.

  > **The build source is a two-variant `BuildTree` enum, not a `bool`, and that is load-bearing.** Until 2026-09-13 it was a bare `bool` in the sixth positional slot of `restart_runner_by_id`, and the per-runner route passed a **literal `true`** — on the premise, stated in a comment, that it "targets named/temp runners". `primary` is a registered runner id and reaches that route, so the premise was false and a primary rebuild through it silently compiled the contested checkout. Measured 2026-09-09: the resulting binary was 384 commits diverged from `origin/main` and served for four days, with only a `WARN` to show for it. A bare `true` no longer compiles at those call sites, which is why there is no grep-level test guarding this — the defect is unrepresentable rather than merely tested-for. Plan `2026-09-13-supervisor-per-runner-restart-hardcodes-from-working-tree`.
- **The 202 says which tree.** The rebuild `202` of both restart doors carries `build_source` (`origin_main` | `live_tree`), computed by `BuildTree::compiles_origin_main` — the same predicate `restart_after_gate` decides with — so a lost or misread `from_working_tree` is visible before the build runs rather than after it put the wrong binary under the primary. It is `null` when there is no runner to build for — no registered runner with that id on `POST /runners/{id}/restart`, no configured primary on `POST /runner/restart` — since no label could be true there. A non-null value is the build the restart *selects*, not a promise that it runs: a restart the readiness gate refuses, or an automated `source` that is blocked, still carries one. The provenance of the exe actually running is still `build_sha` / `build_source` on `GET /runners`. The deferred door `POST /runner/rebuild-when-idle` echoes the same field in its `202 {status:"watching", …}` — always `origin_main`, from the one `REBUILD_WHEN_IDLE_TREE` constant its detached rebuild also passes (it 404s before the 202 when there is no primary). `POST /runner/fix-and-rebuild`, which builds without restarting, echoes it too — always `live_tree`, from `FIX_AND_REBUILD_SOURCE`, on the fresh and the deduplicated 202 alike. `POST /runners/{id}/rebuild-and-restart` echoes it as well — `live_tree`, from `REBUILD_AND_RESTART_SOURCE`, for a non-primary runner, and `null` for an unknown id or the primary, both of which its detached task refuses. The dashboard toasts the value when `POST /runner/restart`, `POST /runners/{id}/restart` or `POST /runner/rebuild-when-idle` is submitted; it has no caller for fix-and-rebuild or rebuild-and-restart, and `frontend/src/lib/api.ts` carries no client wrapper for either (an unused `runnerFixAndRebuild`, which posted a `prompt` body the handler never read, was deleted).
- **Provenance signal:** the build path can't tell a primary origin/main build from a spawn-test `git_ref` override by path alone (both arrive as `Some(src_tauri)`). The caller threads an explicit `BuildSourceKind` (`LiveTree` / `OriginMain { resolved_sha }` / `Override`) into `run_cargo_build_with_dir` → `compute_build_provenance`; the kind alone decides the recorded `BuildSource` (and, for `OriginMain`, the recorded sha = `prepare_worktree`'s `resolved_sha`).

## Key Constants

| Constant | Value |
|----------|-------|
| Supervisor port | 9875 |
| Runner API port | 9876 |
| Expo port | 8081 |
| Build no-progress watchdog | 20min (1200s) of no output AND no new artifact, override `QONTINUI_SUPERVISOR_BUILD_NO_PROGRESS_SECS` (clamped [60, 7200]) |
| Build absolute backstop | 6h (21600s), override `QONTINUI_SUPERVISOR_BUILD_TIMEOUT_SECS` (clamped [300, 86400]) |
| Pre-permit memory floor (commit) | 5 GB free **commit**, override `QONTINUI_SUPERVISOR_MIN_FREE_RAM_GB` (0 disables this arm only); defers up to `QONTINUI_SUPERVISOR_MEM_WAIT_MAX_SECS` (900s) then builds anyway |
| Pre-permit memory floor (physical) | 3 GB free **physical**, override `QONTINUI_SUPERVISOR_MIN_FREE_PHYS_GB` (0 disables this arm only). Windows-only probe (`ullAvailPhys`); inert elsewhere. Same 900s defer window |
| Port wait timeout | 120s |
| Graceful kill timeout | 5s |
| Log buffer | 500 entries (override: `QONTINUI_SUPERVISOR_LOG_BUFFER_SIZE`, clamped [100, 10000]) |
| Log file segment size | 64 MiB (override: `QONTINUI_SUPERVISOR_LOG_MAX_BYTES`, clamped [1 MiB, 8 GiB]) |
| Log file segment age | 24h (override: `QONTINUI_SUPERVISOR_LOG_MAX_AGE_SECS`, clamped [60, 2592000]) |
| Retained rotated segments | 5 per log, live file excluded (override: `QONTINUI_SUPERVISOR_LOG_MAX_RETAINED`, clamped [1, 100]) |
| Stopped-runners cache cap | 1000 entries (override: `QONTINUI_SUPERVISOR_STOPPED_CACHE_CAP`, clamped [100, 100000]) |
| Stopped-runners cache TTL | 3600s / 60min (override: `QONTINUI_SUPERVISOR_STOPPED_CACHE_TTL_SECS`, clamped [60, 86400]) |
| Build pool size | derived from the machine, capped at 3 (override: `QONTINUI_SUPERVISOR_BUILD_POOL_SIZE`); see `GET /health` `build.pool` |
| Pre-permit disk floor | `max(30, min(pool × one-target GB, 10% of volume))`, UNKNOWN → 30 (override: `QONTINUI_SUPERVISOR_MIN_FREE_DISK_GB`, `0` disables) |
| Temp runner port range | 9877-9899 |
| Temp runner max age | 24h (86400s) default, override `QONTINUI_SUPERVISOR_TEMP_RUNNER_MAX_AGE_SECS` (clamped [3600, 604800]; **0 disables**). `RunnerKind::Temp` only; measured from `started_at`; `protected` does not exempt. |
| First-healthy watchdog budget | 90s (override: `QONTINUI_SUPERVISOR_FIRST_HEALTHY_TIMEOUT_SECS`); poll interval 3s. The detached dev-action health wait takes the same budget, capped at 300s |
| Crash-restart backoff ladder | 5s → 30s → 120s; max 3 auto-restarts per rolling 30min, then disarm (kill-switch: `QONTINUI_SUPERVISOR_NO_CRASH_RESTART=1`) |
| origin/main drift refresh | 120s (override: `QONTINUI_SUPERVISOR_ORIGIN_DRIFT_REFRESH_SECS`, min 1) — background ticker; `GET /builds` never computes it inline |
| `git fetch` deadline | 20s (override: `QONTINUI_SUPERVISOR_GIT_FETCH_TIMEOUT_SECS`, min 1) — an abandoned fetch reads as `fetched: false`, not an error |

## Diagnosing failed builds

**A failed build's stored error names its own cause.** `build_diagnostics::render_build_failure` composes it in three parts, in this order:

1. the headline (exit status, or the lines matching `BUILD_ERROR_PATTERNS`);
2. **fatal signatures scanned across the WHOLE log**, each with its line number, ranked most-causal-first (`ResourceExhaustion` → `ProcessAbort` → `CompilerDiagnostic` → `LinkFailure` → `GenericError`);
3. a **head + tail** excerpt (first 6 KB + last 4 KB) with the elided byte/line count marked explicitly.

**Why not just the tail.** It used to be the last **2 KB** and nothing else. For the runner's bin crate the final `rustc` command line alone is longer than that, so the window held only linker flags plus `(exit code: 0xc0000409, STATUS_STACK_BUFFER_OVERRUN)`. The real cause — `memory allocation of 2097152 bytes failed` — was **line 18**, matched no `BUILD_ERROR_PATTERNS` entry, and was cropped out entirely; the diagnosis followed the exit code and cost hours (2026-07-31). Compiler diagnostics and abort reasons are emitted when they happen, i.e. EARLY, so a window anchored only at the end is anchored at the wrong end. The signature scan is the redundant second mechanism: it hoists a known-fatal line out of the elided middle where no positional window would reach it.

The signature table is deliberately wider than rustc diagnostics — it covers allocator aborts, Windows commit-limit exhaustion (`os error 1455` / "paging file is too small"), disk-full, `LLVM ERROR`, stack overflow, panics, `exited abnormally`, and the `0xc0000409`/`0xc0000005` status codes. Add to it rather than widening the 2 KB window.

**Timeout-killed builds persist their output too** (same fix). The `TimedOut` / `Cancelled` / spawn-failure arms of `run_build_inner` used to early-return before any persistence, so a build the supervisor's own timeout killed wrote **no** `<slot>/last-build.stderr`, no `last_build_stderr_capture` and no `last_build_log` — leaving the sidecar dated from whatever build last exited normally (two failing builds on 2026-07-31 were diagnosed against a day-old file). All three arms now recover the partial stderr — taking whichever of `GuardedOutcome`'s `PartialOutput` bytes (a complete read-back of the redirect file) and the live line consumer (a bounded broadcast channel that *drops* frames when it lags) is **longer** — write `<slot>/last-build.stderr`, `last_build_stderr_capture` and `last_build_log`, and render through `render_incomplete_build`, which labels the excerpt **PARTIAL** so a missing terminal "could not compile" summary is not misread as "the build was fine until we killed it". They still do **not** set `state.build.last_build_stderr` (the smart-rebuild AI fix prompt's input); that remains exit-status-path only.

## Diagnosing failed runner spawns

**Which of the two codes a failed post-spawn probe returns is decided by the spawn ring, not the registry `pid`** (`manager::spawn_liveness`; plan `2026-12-13-supervisor-spawn-test-health-probe-times-out-each-request-at-500ms`). `500 runner_died_during_startup` means the ring shows THIS spawn exited — its exit monitor stamped `exited_at`, or its pid is gone. `502 runner_started_but_unresponsive` means the spawn is alive **or its liveness is unknown** (no ring entry, or the newest entry is another action's spawn). Both bodies carry `process_liveness: "alive" | "exited" | "unknown"` and `process_liveness_evidence` naming what decided it; `unknown` is stated, never folded into either side. The registry `pid` used to decide, and the health cache and the stale-runner sweep clear it while the process lives, so a living runner could read as dead. **Each probe request is bounded by the window left** (capped at `config::RUNNER_HEALTH_WAIT_REQUEST_TIMEOUT_MS`, 15 s, floored at 250 ms), not by a fixed 500 ms: `/health` on a loaded box answers in up to ~10 s, and the 500 ms bound made an 85 s probe stop a runner that was serving. The spawn-test, spawn-named and rebuild-and-restart wait loops share that 15 s bound; the health-cache refresher keeps its own 3 s (`RUNNER_HEALTH_TICK_REQUEST_TIMEOUT_MS`), because it probes every runner in turn each 2 s tick and counts wedge escalation in ticks.

When a temp runner dies during startup (`spawn-test` returns `error: runner_died_during_startup`), the supervisor surfaces three diagnostic surfaces:

| Endpoint | Returns |
|----------|---------|
| spawn-test response itself | `recent_logs` (last ~10 lines) + `early_log_path` |
| `GET /runners/{id}/early-log` | Full early-log file content (capped at 1 MB tail) — survives in `stopped_runners` cache after the runner is purged. No stop deletes the file (`POST /runners/{id}/stop` included); the max-age sweep prunes it once unwritten for `early_log::EARLY_LOG_RETENTION` (the longest attribution backstop, 2 h, plus 30 min), except a live spawn's: a runner alive but silent that long keeps its log (`manager::live_early_log_paths`). 200 is `{runner_id, path, content, size_bytes, truncated}`, where `size_bytes` is the whole file's size, not the returned content's. Every miss is a 404 carrying `runner_id`. `error` is `runner_not_found` when neither the registry nor the stopped cache holds the id. Otherwise `error` is `early_log_unavailable` with a `reason`, in one of three shapes. With no `path`, this runner's latest spawn captured none: there was no managed spawn, or its file failed to open. With `path` plus `retention_secs`, no file is at that path. `retention_secs` is `EARLY_LOG_RETENTION` in seconds, the time since the last write after which the sweep prunes a log that is not live. The 404 does not prove the sweep removed the file. With `path` alone, the read failed some other way |
| `GET /runners/{id}/crash-summary` | `{exit_code, duration_alive_ms, last_phase_log, panic_excerpt}` for already-stopped runners |

**Recurring pattern: runner hangs in PG bootstrap.** Force-killing runners (with `Stop-Process` or `taskkill /F`) leaves PG backend connections holding row-level locks for ~2 minutes until PG's idle-in-transaction sweeper times them out. The next runner's `apply_canonical_schema` / `run_migrations` hits these locks and hangs. The runner now has 30s per-stage timeouts (commit on `qontinui-runner` adds `PG bootstrap: <stage>...` bracketed logs + a `pg_stat_activity` dump on timeout). If a fresh runner spawn hangs at "applying canonical schema" within the first 6s, check for stuck PG sessions:

```sql
SELECT pid, query, wait_event_type, wait_event,
       EXTRACT(epoch FROM (now() - query_start)) AS elapsed_secs
  FROM pg_stat_activity
 WHERE datname = 'qontinui_runner' AND state != 'idle';
```

Either wait ~2 min for PG to clean up, or `SELECT pg_terminate_backend(<pid>)` the offending sessions. **Avoid force-killing runners** when the supervisor can stop them via API — graceful stop closes PG connections cleanly.

## Claude CLI spawning — strip inherited markers at EVERY spawn site

**Every `Command` the supervisor spawns must call
`process::claude_env::StripInheritedClaudeMarkers::strip_inherited_claude_markers()`.**
Never open-code `.env_remove("CLAUDECODE")` or
`.env_remove("CLAUDE_CODE_CHILD_SESSION")` — a unit test
(`every_spawn_site_goes_through_the_shared_strip`) fails the build if you do.

Claude Code sets `CLAUDECODE` and `CLAUDE_CODE_CHILD_SESSION` to describe a
process's place in a session tree. Both are inherited by the whole process tree
and **nothing clears them**. The supervisor is normally launched from a Claude
Code session, so it carries both and would hand them to every child — the
`claude` processes it launches directly (`evaluation/judge.rs`,
`velocity_improvement.rs`), the runners that go on to launch more, and the
replacement supervisor spawned by `POST /supervisor/restart`. A genuine
top-level session then claims to be the child of a session that exited long ago.

`INHERITED_CLAUDE_MARKERS` (`src/process/claude_env.rs`) is the single source of
truth for the list; adding a marker there covers every site at once.

**Why the rule is code and not just prose.** It used to be prose plus a
copy-pasted `env_remove` line. That is exactly how `CLAUDE_CODE_CHILD_SESSION`
came to be missing from all six spawn sites for months while `CLAUDECODE` was
stripped at every one of them: nothing could notice the omission, and the leak
was then misdiagnosed for a week as a transcript-persistence failure (it is
not — see plan `2026-07-28-runner-transcript-persistence-env-leak` §0/§7a; the
marker does **not** suppress transcript persistence). The grep-level test is the
durable fix; the `strip_inherited_claude_markers()` calls are just today's
instance of it.

**The escape hatch is deliberate and must be preserved.** The strip goes on the
base `Command`, *not* into `process::env_forwarders` — that registry is for
things to *set* and is applied afterwards, with `ExtraEnv` last. So
`POST /runners/spawn-test {extra_env: {"CLAUDE_CODE_CHILD_SESSION": "1"}}` can
still re-inject a marker to test the marked-child case on purpose.

The supervisor's own inherited marker is reported once at startup
(`claude_env::warn_if_child_session_marker_inherited`), naming where the marker
entered the fleet. Clearing that requires launching the supervisor from a shell
that does not carry it — a self-restart no longer propagates it.

## Machine-local artifacts and tree cleanliness

The runner drops machine-local artifacts into every repo it manages. The roster
is enumerated in code — qontinui-runner
`src-tauri/src/fleet.rs::MANAGED_REPO_EXCLUDES` — and **it grows**: it was
`.mcp.json`, `agent-worktrees/`, `.agent-worktrees/` and `.coord-mcp-status`
when this section was written, and gained `.claude/worktrees/` in runner commit
`703123d50`. None of them is source. Read the count off the runner's constant,
never off this paragraph — a count in prose is exactly what
`tests/machine_local_artifacts.rs` exists to stop anybody relying on.

**Why that is not cosmetic.** `dev-start.ps1`'s `Resolve-PrimaryTreeStaleness`
reads a non-empty `git status --porcelain` as uncommitted WIP and *skips* its
`merge --ff-only origin/main`. A single unignored artifact therefore pins the
primary checkout behind main indefinitely — this repo sat 26 commits behind for
weeks because of two stale `.claude/` command files (#166).

The roster reached `.gitignore` in three separate rounds — `.mcp.json`, then
`.claude/` (#166), then `.agent-worktrees/` and `.coord-mcp-status` (#167) —
and each round left the next one behind, because nothing checked the roster as
a whole. `tests/machine_local_artifacts.rs` now does, in CI: every entry must be
ignored **by the tracked `.gitignore`** (not merely by `.git/info/exclude`,
which is local-only, lost on a fresh clone and in CI, and which the runner
writes best-effort while swallowing every IO error); none may have reached the
index; and the roster is cross-checked against the runner's own constant.

**That cross-check reads `origin/main`, never a working tree, and it runs in
CI.** As #168 shipped it, it read a sibling checkout's working tree and skipped
entirely in CI — so its verdict was a property of the reader's box rather than
of the roster, and both halves showed on 2026-09-05 against the same
`origin/main`: on a box 337 commits behind it PASSED against a stale
four-entry roster (a cache read reported as fleet state, the failure
[policy: working-tree-is-not-fleet-evidence] names), while on a current box it
FAILED correctly and produced `ca98051`, which reconciled the roster. CI never
ran it either way — every run on `main` between #168 and `ca98051` was green
while the check skipped, which is why `ca98051` describes a failure "on main"
that no CI run ever saw. Now: `ci.yml` sparse-checks out `qontinui-runner`'s
`fleet.rs` and points `$QONTINUI_RUNNER_FLEET_RS` at it, so the check runs on
every PR; a sibling checkout is read via `git show origin/main:…`; and an
unresolvable source is **UNKNOWN, never a pass** — a hard failure under
`CI=true`, since CI is where the source is supplied and a green is
load-bearing.

### A clean `.gitignore` is NOT sufficient — the tree is still dirty

`Cargo.lock` is tracked (`25857fe`, to pin registry deps after a broken
`tinyvec 1.13.0` reddened CI on every qontinui-schemas PR). It records a version
for the `qontinui-types` **path dep**, resolved from the *shared*
`../qontinui-schemas` checkout, and cargo rewrites that line on every build to
whatever that sibling's manifest says. So the tree reads ` M Cargo.lock`
whenever the sibling is not at exactly the committed version — which is most of
the time: qontinui-schemas release-bumps roughly weekly, and the shared schemas
checkout is **not** auto-fast-forwarded (`Resolve-PrimaryTreeStaleness` is
called for Supervisor and Runner only).

Measured 2026-09-04: committed `1.9.0`, shared checkout `1.8.0` (8 commits
behind `origin/main`); the primary supervisor tree read ` M Cargo.lock` and was
pinned 2 commits behind main — i.e. #166/#167 promoted every artifact they
name and the auto-fast-forward they exist to unblock still did not run.
qontinui-runner shows the same single-line churn in the **opposite** direction
(committed `1.7.0`, sibling `1.8.0`), so **no single sibling version cleans
both**. That is what makes this structural rather than a stale-checkout
accident.

There is no in-repo fix: cargo always records a path dep's resolved version,
and the lock must stay tracked. The remaining blocker belongs to the *consumer*
of the signal — `Resolve-PrimaryTreeStaleness` (qontinui-claude-config
`scripts/dev-start.ps1`) tests "porcelain is empty" as a proxy for "there is WIP
to protect", while `git merge --ff-only` already refuses on its own to clobber a
locally-modified file. **Do not spend a fourth round on `.gitignore`; the
remaining blocker is not there.**

## Code Standards

- Idiomatic Rust, `Result` types for errors
- `tracing` for logging, `thiserror` for error types
- `cargo fmt` and `cargo clippy -D warnings` enforced via pre-commit hooks
