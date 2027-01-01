use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::process::Command;
use tracing::{debug, error, info, warn};

use crate::build_profile::RunnerBuildProfile;
use crate::config::{
    TargetDirSource, RUNNER_GRACEFUL_STOP_REQUEST_TIMEOUT_MS, RUNNER_GRACEFUL_STOP_TIMEOUT_MS,
    RUNNER_HANDOFF_GRACEFUL_STOP_TIMEOUT_MS,
};
use crate::diagnostics::{DiagnosticEventKind, RestartSource};
use crate::error::SupervisorError;
use crate::log_capture::{LogLevel, LogSource};
use crate::process::claude_env::StripInheritedClaudeMarkers;
use crate::process::env_forwarders;
use crate::process::executable_copy::copy_executable;
use crate::process::instance_root::{self, InstanceRoot};
use crate::process::port::wait_for_port_free;
pub use crate::process::primary_start::StartIntent;
use crate::process::stop_ledger::{
    resolve_stop_target, verify_target_image, PidSource, StopLedger, StopStrategy, StopTarget,
    TargetVerification as StopVerification,
};
#[cfg(target_os = "windows")]
use crate::process::windows::remove_webview2_user_data_folder;
use crate::process::{remove_instance_config_dir, remove_runner_app_data_dirs};
use crate::state::{ManagedRunner, SharedState};

// =============================================================================
// Runner Category Helpers
// =============================================================================

/// Classify a runner from its supervisor-assigned id.
///
/// Single source of truth for the prefix scheme — see
/// [`qontinui_types::wire::runner_kind::RunnerKind`] for the full mapping
/// and `routes::runners` for where the ids are constructed.
///
/// Note: this drops back to [`RunnerKind::from_id`] verbatim and exists
/// primarily to give callers a stable supervisor-side import path. For
/// classification that needs the user-friendly display name, prefer
/// [`RunnerConfig::kind`] which can mirror it from `RunnerConfig.name`.
pub fn runner_kind(runner_id: &str) -> qontinui_types::wire::runner_kind::RunnerKind {
    qontinui_types::wire::runner_kind::RunnerKind::from_id(runner_id)
}

/// Returns true if this runner is a temp/test runner managed by the supervisor.
/// Only temp runners can be started, stopped, or restarted by the supervisor.
/// All other runners (primary, user-opened) are observe-only.
///
/// Thin wrapper over [`runner_kind`] — kept as a standalone helper because
/// the boolean form is the most common predicate in the supervisor and
/// avoids a `match` ceremony at every call site. Migrating call sites to
/// `match runner_kind(id) { RunnerKind::Temp { .. } => ... }` is a
/// follow-up; out of scope for Item 2.
pub fn is_temp_runner(runner_id: &str) -> bool {
    runner_kind(runner_id).is_temp()
}

/// Has this runner outlived the max-age bound, and is it a kind the bound is
/// allowed to apply to?
///
/// The one sweep rule in the supervisor that kills a **healthy** process, so
/// its scope is written as an explicit `kind.is_temp()` **allowlist**, never as
/// `!kind.is_primary()` — exactly the shape (and for exactly the reason) of
/// [`crate::process::job::should_assign_to_ephemeral_job`]: `RunnerKind` is
/// `#[non_exhaustive]`, so a variant added upstream later must default to *not
/// reaped*, and getting that inverted was the 2026-07-27 incident. Primary,
/// named, and external runners are user-owned and are **never** age-bounded,
/// whatever `max_age` says.
///
/// `max_age: None` disables the bound entirely (see
/// [`crate::config::temp_runner_max_age`]).
///
/// How long has this temp runner been *running*, and by which clock?
///
/// **`ManagedRunner::created_at` is the wrong clock on its own.** It starts when
/// `spawn_test` reserves the placeholder — BEFORE the build. A cold
/// `spawn-test {rebuild:true}` is 40-50 min of `npm run build` + `cargo build`
/// (measured; `DEFAULT_BUILD_TIMEOUT_SECS` is 5400s for exactly that reason),
/// so charging build time to the runner's lifetime would reap a runner moments
/// after it finally bound its port, and the log would claim "alive 2700s" for a
/// process alive 90 seconds.
///
/// So prefer `RunnerState::started_at`, which `start_exe_mode_for_runner` sets
/// when the child actually starts (and `orphan_scan` sets on adoption). Fall
/// back to time-since-first-seen only when it is absent — a runner with
/// `running=true` and no `started_at` is an unexpected state, and the fallback
/// is conservative in the safe direction only insofar as it can never *under*
/// report.
///
/// A `started_at` in the FUTURE (clock skew, NTP step) yields a negative delta;
/// `to_std()` fails on it and we fall back rather than panic or wrap.
///
/// Returns the age plus a short human label naming which clock produced it, so
/// the kill log says which one it used instead of leaving the operator to guess.
/// Pure — every input injected — so it is unit-testable without a registry or a
/// real clock.
pub fn resolve_temp_runner_age(
    started_at: Option<chrono::DateTime<chrono::Utc>>,
    now: chrono::DateTime<chrono::Utc>,
    since_first_seen: Duration,
) -> (Duration, &'static str) {
    match started_at.map(|s| now.signed_duration_since(s)) {
        Some(delta) => match delta.to_std() {
            Ok(d) => (d, "since process start"),
            // Negative delta — `started_at` is in the future. Clock skew, not a
            // real lifetime; do not trust it.
            Err(_) => (
                since_first_seen,
                "since first seen (started_at is in the future)",
            ),
        },
        None => (since_first_seen, "since first seen (no started_at)"),
    }
}

/// Pure — every input injected — so the policy is unit-testable without a
/// registry, a clock, or the env.
pub fn exceeds_temp_runner_max_age(
    kind: &qontinui_types::wire::runner_kind::RunnerKind,
    age: Duration,
    max_age: Option<Duration>,
) -> bool {
    if !kind.is_temp() {
        return false;
    }
    match max_age {
        Some(max) => age >= max,
        None => false,
    }
}

/// Generic startup floor: how long ANY freshly started temp runner gets to bind
/// its port before a stale-runner sweep may read "state says running, port is
/// free" as a crash. Applies with or without a spawn-in-flight marker, so the
/// restart route, the watchdog restart, and every other start path are covered
/// too. A Tauri runner started ~1 s before a sweep has not bound its port yet;
/// without this floor that sweep deleted its record and instance dirs out from
/// under the starting process.
pub const STARTUP_GRACE_FLOOR: Duration = Duration::from_secs(60);

/// Is a temp runner inside its startup window, where an unbound port means
/// "still starting" rather than "crashed"?
///
/// - `in_flight` is [`ManagedRunner::spawn_in_flight`]: `Some(budget)` while a
///   spawn handler owns the runner.
/// - marker set, never started → protected (the handler is still building or
///   copying the exe — the post-build / pre-start window included).
/// - marker set, started → protected while `since_start < max(budget, FLOOR)`.
///   Bounded: a hung handler cannot protect a started runner forever.
/// - no marker, started → protected while `since_start < STARTUP_GRACE_FLOOR`.
/// - no marker, never started → NOT protected.
/// - a `started_at` in the future (clock step) counts as `since_start = 0`.
///
/// Pure — every input injected — so it is unit-testable without a clock.
pub fn startup_window_protects(
    in_flight: Option<Duration>,
    started_at: Option<chrono::DateTime<chrono::Utc>>,
    now: chrono::DateTime<chrono::Utc>,
) -> bool {
    let Some(started_at) = started_at else {
        return in_flight.is_some();
    };
    let since_start = now
        .signed_duration_since(started_at)
        .to_std()
        .unwrap_or(Duration::ZERO);
    let window = match in_flight {
        Some(budget) => budget.max(STARTUP_GRACE_FLOOR),
        None => STARTUP_GRACE_FLOOR,
    };
    since_start < window
}

/// [`startup_window_protects`] against a live registry entry, at `Utc::now()`.
pub async fn in_startup_window(managed: &ManagedRunner) -> bool {
    let in_flight = managed.spawn_in_flight();
    let started_at = managed.runner.read().await.started_at;
    startup_window_protects(in_flight, started_at, chrono::Utc::now())
}

/// The per-runner skip decision BOTH stale-runner sweeps make before their
/// liveness arms (`reap_stale_test_runners` here, and
/// `routes::runners::purge_stale_test_runners_core`). True when the runner is
/// inside its startup window AND either it has not started yet (a placeholder
/// in the build / post-build pre-start window) or it has started but its port
/// is not listening yet. A runner that IS listening returns false and proceeds
/// to the sweep's existing logic unchanged.
pub async fn skip_for_startup_window(managed: &ManagedRunner, is_running: bool) -> bool {
    in_startup_window(managed).await
        && (!is_running || !crate::process::port::is_port_listening(managed.config.port))
}

/// Decide the `QONTINUI_API_URL` value to set on a spawned runner child.
///
/// Policy (plan 2026-07-08-runner-relay-honor-persisted-backend-url):
///   - An explicit supervisor `QONTINUI_API_URL` (`explicit_env`) is forwarded
///     to EVERY runner — highest precedence in the runner's `get_api_base_url`
///     (operator / CI / local-E2E override; unchanged behavior).
///   - With no explicit env: **secondaries** (temp/named) are pinned to the
///     local backend so a shared prod `settings.json` can never route a local
///     build-test runner off-box; the **primary** is left UNSET (`None`) so the
///     runner's `get_api_base_url` falls through to the persisted paired backend
///     (`web_integration.backend_url`) — the backend the user signed into and
///     where its device JWT is verifiable.
///
/// Returns `Some(url)` to set the var, `None` to leave it unset.
fn resolve_child_api_url(explicit_env: Option<String>, is_primary: bool) -> Option<String> {
    match explicit_env {
        Some(url) => Some(url),
        None if is_primary => None,
        None => Some("http://127.0.0.1:8000".to_string()),
    }
}

/// Binary metadata for diagnostics — lets callers detect stale binaries.
#[derive(Clone, serde::Serialize)]
pub struct BinaryMeta {
    pub binary_mtime: String,
    pub binary_size_bytes: u64,
    /// Wall-clock seconds since the file was last modified, computed at the
    /// time `binary_meta` ran. Saturates at 0 if mtime is in the future
    /// (clock skew).
    pub binary_age_secs: u64,
}

/// Read mtime + size of a binary file.
pub fn binary_meta(path: &std::path::Path) -> Option<BinaryMeta> {
    let meta = std::fs::metadata(path).ok()?;
    let mtime = meta.modified().ok()?;
    let dt: chrono::DateTime<chrono::Utc> = mtime.into();
    let mtime_str = dt.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let now = chrono::Utc::now();
    let age_secs = (now - dt).num_seconds().max(0) as u64;
    Some(BinaryMeta {
        binary_mtime: mtime_str,
        binary_size_bytes: meta.len(),
        binary_age_secs: age_secs,
    })
}

// =============================================================================
// Stale-binary detection (Phase 2c — Item 9)
// =============================================================================

/// Minimum `slot_mtime - running_mtime` gap (in seconds) before we surface a
/// `stale_binary` entry. Tuned to absorb filesystem mtime resolution jitter
/// and near-simultaneous builds that racily complete around a running-runner
/// start. Anything finer than ~30s is not actionable ("rebuild now to pick it
/// up") because a user-issued restart at t=0 routinely reads a slot binary
/// stamped t+2s from the same cargo invocation. 30s keeps the badge meaningful.
pub const STALE_BINARY_THRESHOLD_SECS: i64 = 30;

/// Per-runner "newer build available" summary surfaced on `/runners` and
/// `/runners/{id}/logs`. `None` is the normal case (running binary is newer
/// than or equal to the newest slot, within the 30s jitter threshold).
#[derive(Clone, serde::Serialize)]
pub struct StaleBinary {
    /// Unix millis of the copy the supervisor made at start time
    /// (`config::runner_exe_copy_path`).
    pub running_mtime_ms: i64,
    /// Unix millis of the newest `target-pool/slot-*/debug/qontinui-runner.exe`.
    pub slot_mtime_ms: i64,
    /// Which slot holds the newer build.
    pub slot_id: u8,
    /// `slot_mtime - running_mtime` in whole seconds. Always positive when
    /// surfaced — the field is `None` when the running binary is newer.
    pub age_delta_secs: i64,
}

/// Stat the copy THIS runner is running and return its mtime.
///
/// Returns `None` when the copy does not exist yet (runner never started under
/// this supervisor, or the path resolver failed to copy). The live path is
/// determined by [`crate::config::SupervisorConfig::runner_exe_copy_path`] —
/// pool-named for `Temp`/`Named`, id-named for `Primary`/`External`.
///
/// A primary can run from a copy in either profile dir, and an old copy can
/// sit beside the live one, so "the first copy that exists" can name the wrong
/// binary. The copy is therefore the one this supervisor DEPLOYED (the
/// resolved record's profile), else — for an adopted runner it never started —
/// the live PID's own image path, else the configured copy path.
pub async fn running_binary_mtime(
    state: &SharedState,
    managed: &ManagedRunner,
) -> Option<std::time::SystemTime> {
    let deployed_profile = managed
        .resolved_exe
        .read()
        .await
        .as_ref()
        .map(|r| r.profile);
    let path = match deployed_profile {
        Some(profile) => state
            .config
            .runner_exe_copy_path_for(&managed.config, profile),
        None => {
            let pid = managed.runner.read().await.pid;
            let image = match pid {
                Some(pid) => crate::process::proc_kill::pid_exe_path(pid).await,
                None => None,
            };
            image.unwrap_or_else(|| state.config.runner_exe_copy_path(&managed.config))
        }
    };
    std::fs::metadata(&path).ok()?.modified().ok()
}

/// Scan every `target-pool/slot-*/debug/qontinui-runner.exe` and return the
/// `(slot_id, mtime)` of the newest. Returns `None` when the pool has never
/// produced a binary yet.
pub async fn newest_slot_binary_mtime(state: &SharedState) -> Option<(u8, std::time::SystemTime)> {
    let mut best: Option<(u8, std::time::SystemTime)> = None;
    for slot in &state.build_pool.slots {
        let path = slot.exe_path();
        let Ok(meta) = std::fs::metadata(&path) else {
            continue;
        };
        let Ok(mtime) = meta.modified() else {
            continue;
        };
        let slot_id_u8: u8 = slot.id.min(u8::MAX as usize) as u8;
        best = match best {
            Some((_, current)) if current >= mtime => best,
            _ => Some((slot_id_u8, mtime)),
        };
    }
    best
}

/// Convert a `SystemTime` to unix millis, saturating at i64 bounds. Values
/// predating the epoch return a negative ms count (shouldn't happen for
/// filesystem mtimes on sane clocks, but defined for test-fixture ergonomics).
fn system_time_to_unix_millis(t: std::time::SystemTime) -> i64 {
    match t.duration_since(std::time::SystemTime::UNIX_EPOCH) {
        Ok(d) => i64::try_from(d.as_millis()).unwrap_or(i64::MAX),
        Err(e) => -i64::try_from(e.duration().as_millis()).unwrap_or(i64::MAX),
    }
}

/// Compute a `StaleBinary` record from the raw mtimes. Pure function — the
/// actual `SystemTime` lookups live in `running_binary_mtime` /
/// `newest_slot_binary_mtime` so this is trivially testable.
///
/// Returns `Some` only when the newest slot binary is strictly newer than the
/// running copy by more than `STALE_BINARY_THRESHOLD_SECS`. Equal or
/// within-threshold deltas yield `None` (normal state — restart is a no-op
/// from a binary-freshness perspective).
pub fn compute_stale_binary(
    running: Option<std::time::SystemTime>,
    newest_slot: Option<(u8, std::time::SystemTime)>,
) -> Option<StaleBinary> {
    let running = running?;
    let (slot_id, slot_mtime) = newest_slot?;
    // Compute the delta in whole seconds. `duration_since` errors when the
    // left side predates the right (i.e. running > slot) — that's the "not
    // stale" case. Ignore it and return `None`.
    let delta_secs = slot_mtime.duration_since(running).ok()?.as_secs() as i64;
    if delta_secs <= STALE_BINARY_THRESHOLD_SECS {
        return None;
    }
    Some(StaleBinary {
        running_mtime_ms: system_time_to_unix_millis(running),
        slot_mtime_ms: system_time_to_unix_millis(slot_mtime),
        slot_id,
        age_delta_secs: delta_secs,
    })
}

/// Convenience wrapper: look up the runner's running copy + newest slot and
/// call `compute_stale_binary`. Returns `None` on any I/O miss — callers
/// treat the field as strictly informational.
pub async fn stale_binary_for_runner(
    state: &SharedState,
    managed: &ManagedRunner,
) -> Option<StaleBinary> {
    let config = &managed.config;
    let running = running_binary_mtime(state, managed).await;
    // An optimized primary is built into its own dir, not a pool slot: a
    // newer dev slot build is not a newer build of what the primary runs.
    let profile = state.config.runner_profile(config);
    let newest = if profile == RunnerBuildProfile::Dev {
        newest_slot_binary_mtime(state).await
    } else {
        std::fs::metadata(state.config.primary_exe_path(profile))
            .and_then(|m| m.modified())
            .ok()
            .map(|t| (crate::build_profile::PRIMARY_BUILD_SLOT_ID as u8, t))
    };
    compute_stale_binary(running, newest)
}

/// Resolve the last-known-good runner exe path.
///
/// Returns the path only when both the on-disk LKG exe AND in-memory
/// `LkgInfo` are present — callers that pin a runner to LKG need the
/// metadata (notably `built_at`) to make their staleness decision, so a
/// dangling exe with no sidecar is treated as absent.
///
/// If the on-disk exe has gone missing while the in-memory `LkgInfo` is
/// still populated (e.g. the user wiped `target-pool/lkg/` between builds,
/// or a subsequent rename never landed), the stale `LkgInfo` is cleared
/// before returning the error so `/health.build.lkg` no longer reports
/// metadata for an exe that doesn't exist.
///
/// Per profile: temp runners' `use_lkg` asks for the `dev` LKG; the primary's
/// fallbacks ask for its configured profile's. Where that LKG lives on disk is
/// [`crate::state::lkg_on_disk`] (which also reads a legacy flat `dev` LKG).
pub async fn resolve_lkg_exe(
    state: &SharedState,
    profile: RunnerBuildProfile,
) -> Result<std::path::PathBuf, SupervisorError> {
    let lock = state.build_pool.lkg_for(profile);
    let info_present = lock.read().await.is_some();
    if !info_present {
        return Err(SupervisorError::Process(format!(
            "No {profile} last-known-good runner binary recorded yet. Run a {profile} build \
             that succeeds first."
        )));
    }
    match crate::state::lkg_on_disk(&state.config, profile) {
        Some((_, p)) => Ok(p),
        None => {
            // Drop the stale in-memory entry so /health and /builds stop
            // reporting metadata for an exe that's no longer on disk.
            *lock.write().await = None;
            Err(SupervisorError::Process(format!(
                "{profile} LKG metadata is set but no exe is at {:?}. The LKG dir may have been \
                 wiped; rebuild to repopulate.",
                state.config.lkg_exe_path(profile)
            )))
        }
    }
}

/// Which profile's LKG exe `path` is, if it is one (the per-profile dirs and
/// the legacy flat dev LKG). `None` for any other path.
pub fn lkg_profile_of(
    config: &crate::config::SupervisorConfig,
    path: &std::path::Path,
) -> Option<RunnerBuildProfile> {
    RunnerBuildProfile::ALL.into_iter().find(|profile| {
        crate::state::lkg_location_candidates(config, *profile)
            .iter()
            .any(|(_, exe)| exe == path)
    })
}

/// Filename of the sidecar that records the provenance of a slot's exe — the
/// git SHA of the tree it was actually built from, whether that tree was the
/// live runner working tree or a `build_dir_override` (spawn-test) tree, the
/// absolute dir built, and the build timestamp. Written by
/// `build_monitor::run_cargo_build_with_dir` after a successful build; read by
/// [`resolve_source_exe`] and `GET /builds` to detect cross-slot drift.
///
/// This replaces the legacy plain-SHA sidecar (`qontinui-runner.exe.git_sha`),
/// which only ever recorded the live tree's HEAD and therefore lied when an
/// override tree was built. Legacy files are ignored (read as absent) and
/// self-heal on the next build.
#[cfg(windows)]
pub const SLOT_PROVENANCE_SIDECAR_FILENAME: &str = "qontinui-runner.exe.provenance.json";
#[cfg(not(windows))]
pub const SLOT_PROVENANCE_SIDECAR_FILENAME: &str = "qontinui-runner.provenance.json";

/// Which source tree a slot's exe was built from.
///
/// Three-way by design:
/// - `live_tree` — cargo's `current_dir` was the live runner working tree
///   (`build_dir_override == None`); the contested working checkout.
/// - `origin_main` — cargo's `current_dir` was a supervisor-materialized
///   `origin/main` worktree (the default primary rebuild path, Phase B). This
///   is canonical merged truth: it is LKG-eligible and may start a non-temp
///   runner, exactly like a live-tree build.
/// - `override` — a foreign `build_dir_override` tree the supervisor does NOT
///   vouch for (a spawn-test `git_ref` / `worktree_path` tree). It is excluded
///   from LKG promotion and refused for non-temp starts.
///
/// The forensic detail of *which* tree is carried by
/// [`BuildProvenance::built_from`]. This is deliberately NOT the response
/// layer's three-way `source` split (`live_tree` / `worktree` / `worktree_path`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BuildSource {
    /// Built from the live runner working tree (`state.config.project_dir`).
    LiveTree,
    /// Built from a supervisor-materialized `origin/main` worktree (the default
    /// primary rebuild path). Canonical merged truth — LKG-eligible and
    /// startable as a non-temp runner.
    OriginMain,
    /// Built from a `build_dir_override` tree (spawn-test override path).
    #[serde(rename = "override")]
    Override,
}

impl BuildSource {
    /// Is a build from this source eligible for LKG promotion and to start a
    /// non-temp (primary/named) runner?
    ///
    /// `LiveTree` and `OriginMain` are both vouched-for trees the supervisor
    /// produced from a known checkout; `Override` is a foreign tree the
    /// supervisor does not vouch for (spawn-test `git_ref` / `worktree_path`)
    /// and is excluded. This is the single predicate behind both the LKG
    /// promotion gate ([`crate::build_monitor::update_lkg_after_success`]) and
    /// the non-temp start gate ([`start_provenance_gate`]).
    pub fn is_vouched(self) -> bool {
        match self {
            BuildSource::LiveTree | BuildSource::OriginMain => true,
            BuildSource::Override => false,
        }
    }
}

/// Provenance of a slot's freshly-built runner exe — computed once in the
/// success block of `run_cargo_build_with_dir` and written to the slot's
/// provenance sidecar. Records the tree that was *actually* built, so a
/// later reader (drift check, LKG gate, `GET /builds`) can tell whether a
/// slot's exe came from the live tree or a foreign override tree.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct BuildProvenance {
    /// 40-hex git SHA of the tree that was built, or `None` when the git probe
    /// failed (git missing, not a repo, detached HEAD, etc.). Best-effort —
    /// probe failure does not fail the build.
    pub sha: Option<String>,
    /// Whether the built tree was the live runner tree or an override tree.
    pub source: BuildSource,
    /// Absolute path of the tree root that was probed/built (the live tree
    /// root, or the override worktree root). Forensic detail for the binary
    /// `source`.
    pub built_from: String,
    /// RFC3339 timestamp of when the build completed.
    pub built_at: String,
}

/// Read the provenance sidecar recording how the slot's exe was built.
/// Returns `None` if the sidecar is missing, unreadable, or unparseable
/// (including a legacy plain-SHA file, which is not valid provenance JSON).
///
/// Absence is "unknown provenance" — never an error. Slots self-heal on the
/// next successful build, which rewrites the sidecar.
pub fn read_slot_provenance(slot_target_dir: &std::path::Path) -> Option<BuildProvenance> {
    // Pool slots only ever hold the dev profile.
    let p = RunnerBuildProfile::Dev
        .artifact_dir(slot_target_dir)
        .join(SLOT_PROVENANCE_SIDECAR_FILENAME);
    let content = std::fs::read_to_string(&p).ok()?;
    serde_json::from_str::<BuildProvenance>(&content).ok()
}

/// Convenience: the slot's recorded build SHA (`None` when no provenance
/// sidecar or its `sha` field is null). Test-only — production code reads the
/// full [`read_slot_provenance`] so it can compare `(sha, source)`.
#[cfg(test)]
pub fn read_slot_sha(slot_target_dir: &std::path::Path) -> Option<String> {
    read_slot_provenance(slot_target_dir).and_then(|p| p.sha)
}

/// A slot's provenance identity for drift comparison: its recorded build SHA
/// (`None` when unknown) and the source tree it was built from (`None` when no
/// provenance sidecar at all). Two slots "drift" when these pairs differ.
pub type SlotProvenanceKey = (Option<String>, Option<BuildSource>);

/// Structured warning produced when [`resolve_source_exe`] picks a slot whose
/// `(sha, source)` provenance differs from at least one other slot's. Pure
/// data — emitted to logs and `/builds`; never alters resolution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlotShaDrift {
    pub picked_slot_id: usize,
    pub picked_sha: String,
    pub picked_source: BuildSource,
    /// Other slots whose `(sha, source)` differs from the picked slot's. Sorted
    /// by slot id for deterministic output. The string is the conflicting SHA
    /// ("(none)" when that slot has no SHA) for the human-readable warning.
    pub conflicting: Vec<(usize, String, Option<BuildSource>)>,
}

/// Compute provenance drift across the build pool. Returns `Some` only when
/// both:
/// - the picked slot has a provenance sidecar (a `source`), AND
/// - at least one other slot has a provenance sidecar whose `(sha, source)`
///   pair differs from the picked one.
///
/// Slots without a provenance sidecar are treated as unknown — they don't
/// trigger drift. A slot built from an *override* tree at the same SHA as a
/// live-tree slot still drifts, because the bytes came from a different tree.
pub fn detect_slot_sha_drift(
    picked_slot_id: usize,
    picked: &SlotProvenanceKey,
    all_slots: &[(usize, SlotProvenanceKey)],
) -> Option<SlotShaDrift> {
    let picked_source = picked.1?;
    let picked_sha = picked.0.clone();
    let mut conflicting: Vec<(usize, String, Option<BuildSource>)> = all_slots
        .iter()
        .filter_map(|(id, key)| {
            if *id == picked_slot_id {
                return None;
            }
            // Only slots that have provenance participate.
            key.1?;
            if *key == (picked_sha.clone(), Some(picked_source)) {
                return None;
            }
            let sha_str = key.0.clone().unwrap_or_else(|| "(none)".to_string());
            Some((*id, sha_str, key.1))
        })
        .collect();
    if conflicting.is_empty() {
        return None;
    }
    conflicting.sort_by_key(|(id, _, _)| *id);
    Some(SlotShaDrift {
        picked_slot_id,
        picked_sha: picked_sha.unwrap_or_else(|| "(none)".to_string()),
        picked_source,
        conflicting,
    })
}

fn sha_short(s: &str) -> &str {
    let cut = s.char_indices().nth(12).map(|(i, _)| i).unwrap_or(s.len());
    &s[..cut]
}

/// Stable machine-readable label for a [`BuildSource`], mirrored in logs, in
/// refusal messages, and in the `GET /builds` / `GET /runners` JSON. `pub` so
/// the route layer renders the same strings instead of keeping its own copies —
/// two spellings of one vocabulary is how a consumer's match arm silently stops
/// matching.
pub fn source_label(src: BuildSource) -> &'static str {
    match src {
        BuildSource::LiveTree => "live_tree",
        BuildSource::OriginMain => "origin_main",
        BuildSource::Override => "override",
    }
}

/// Format a [`SlotShaDrift`] as a human-readable warning line.
pub fn format_drift_warning(d: &SlotShaDrift) -> String {
    let others: Vec<String> = d
        .conflicting
        .iter()
        .map(|(id, sha, src)| {
            let src_label = src.map(source_label).unwrap_or("unknown");
            format!("slot {} (sha {}, source {})", id, sha_short(sha), src_label)
        })
        .collect();
    let plural = if d.conflicting.len() > 1 { "s" } else { "" };
    format!(
        "resolve_source_exe: picked slot {} (sha {}, source {}) but {} carries distinct \
         provenance{}. If newer, spawn-test {{rebuild:false}} will return a stale or \
         foreign binary. Stage fresh exe into slot {} or set last_successful_slot. See \
         proj_supervisor_slot_resolution_order.",
        d.picked_slot_id,
        sha_short(&d.picked_sha),
        source_label(d.picked_source),
        others.join(", "),
        plural,
        d.picked_slot_id,
    )
}

/// Outcome of [`start_provenance_gate`] when the start is allowed but the
/// supervisor has no positive evidence the slot exe is honest (pre-upgrade
/// sidecar, write failure, legacy file). Carries a human-readable warning to
/// log; the start proceeds. Refusal keys on POSITIVE evidence of wrongness
/// only — an unknown provenance must never brick a start (e.g. the first
/// watchdog auto-start after a deploy, when every pre-upgrade slot is unknown).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartProvenanceWarning(pub String);

// NOTE: `legacy_exe_provenance_warning` used to live here — the warn-and-proceed
// text for a non-temp start off the non-pool `target/debug/` exe. It is deleted,
// not deprecated: that path no longer warns and proceeds, it refuses
// ([`unverified_exe_gate`]). Warning about a binary of unknown provenance and
// launching it anyway is exactly how a 54-day-old artifact served a healthy UI
// Bridge through a whole verification iteration.

/// Pure decision gate for a runner start, over `(temp-ness, slot provenance)`.
///
/// This is the last line of defense against the 2026-06-05 incident: a slot
/// whose exe was built from a foreign override tree (`source == override`) must
/// never be deployed to a NON-temp runner (the operator's primary, a named
/// runner, or the watchdog boot auto-start). Phase 1 gave slots an honest
/// provenance sidecar; this gate refuses to start a non-temp runner from a slot
/// that positively says `override`.
///
/// Decision matrix (`is_temp`, `slot_provenance`):
/// - **temp** → always `Ok(None)`. Temp runners (`test-*`) exist to run foreign
///   refs; their spawn responses already carry full provenance, so the operator
///   sees exactly what they asked for. Never gated.
/// - **non-temp + `Some(source == Override)`** → `Err` naming the slot, the
///   provenance (`built_from` + `sha`), and the recovery
///   (`POST /runner/fix-and-rebuild`, then start). Positive evidence of a
///   foreign exe — refuse. `Override` is the ONLY refused source.
/// - **non-temp + `None`** (no sidecar / unreadable — pre-upgrade slot, write
///   failure, legacy file) → `Ok(Some(warning))`. Warn-and-proceed: absence is
///   "unknown", not "wrong". Degrades to pre-Phase-3 behavior.
/// - **non-temp + `Some(source == LiveTree | OriginMain)`** → `Ok(None)`,
///   regardless of whether `sha == HEAD`. Both are vouched-for trees the
///   supervisor produced (`BuildSource::is_vouched`). `OriginMain` is the
///   default primary rebuild path (Phase B) — canonical merged truth, so it
///   MUST be allowed to start as a non-temp runner; folding it into the
///   `Override` refusal would brick every primary start. Main advancing between
///   build and start is staleness, NOT a provenance lie; existing slot-drift /
///   `target/debug` staleness warnings already cover it. We deliberately do NOT
///   gate on sha.
///
/// Pure (no I/O / no state) so it is unit-testable without a live `SharedState`,
/// mirroring [`provenance_rebuild_guard`].
pub fn start_provenance_gate(
    is_temp: bool,
    slot_id: usize,
    slot_provenance: Option<&BuildProvenance>,
) -> Result<Option<StartProvenanceWarning>, SupervisorError> {
    // Temp runners are always permissive — they are the sanctioned vehicle for
    // running foreign refs, and their spawn responses surface full provenance.
    if is_temp {
        return Ok(None);
    }

    match slot_provenance {
        Some(prov) if prov.source == BuildSource::Override => {
            let sha = prov.sha.as_deref().unwrap_or("(unknown)");
            Err(SupervisorError::Process(format!(
                "Refusing to start non-temp runner from slot {slot_id}: its exe was built \
                 from a foreign override tree (source=override, built_from={}, sha={sha}), \
                 not the live runner tree. Deploying it would put unverified branch code on \
                 a managed runner. Recovery: POST /runner/restart {{\"rebuild\": true}} to \
                 rebuild the primary from origin/main (or POST /runner/fix-and-rebuild to rebuild the \
                 live tree into the slots), then start. (Temp runners via spawn-test may run \
                 foreign refs; non-temp runners may not.)",
                prov.built_from,
            )))
        }
        // Positive vouched-tree evidence (LiveTree or OriginMain) — allow.
        // sha-vs-HEAD staleness is covered by the existing drift warnings, not
        // this gate. Only `Override` (handled above) is refused.
        Some(_) => Ok(None),
        // No positive evidence either way — warn and proceed (pre-upgrade
        // sidecar, write failure, legacy file). Never brick a start on unknown.
        None => Ok(Some(StartProvenanceWarning(format!(
            "Starting non-temp runner from slot {slot_id} with UNKNOWN provenance \
             (no readable provenance sidecar — likely a pre-upgrade build, a sidecar \
             write failure, or a legacy file). Proceeding: refusal keys on positive \
             evidence of a foreign exe only. The slot self-heals on the next successful \
             build, which rewrites the sidecar."
        )))),
    }
}

/// Pure decision: which slot would [`resolve_source_exe`] pick, given the
/// recorded `last_successful_slot` and a list of `(slot_id, exe_path)` pairs?
///
/// Preference order (unchanged from before sidecar instrumentation):
/// 1. `last_successful_slot` if its exe exists.
/// 2. First slot in iteration order whose exe exists.
/// 3. `None` (caller's legacy fallback applies).
///
/// `exists` is injected so tests can drive the decision without touching the
/// filesystem.
pub fn pick_slot_decision<F: Fn(&std::path::Path) -> bool>(
    last_successful_slot: Option<usize>,
    slots: &[(usize, std::path::PathBuf)],
    exists: F,
) -> Option<usize> {
    if let Some(id) = last_successful_slot {
        if let Some((_, p)) = slots.iter().find(|(sid, _)| *sid == id) {
            if exists(p) {
                return Some(id);
            }
        }
    }
    for (id, p) in slots {
        if exists(p) {
            return Some(*id);
        }
    }
    None
}

/// Determine which slot id [`resolve_source_exe`] would pick right now,
/// applying the same preference order without the legacy fallback.
///
/// Returns `None` when no slot has an exe on disk (legacy fallback applies).
pub async fn pick_slot_for_resolution(state: &SharedState) -> Option<usize> {
    let last = *state.build_pool.last_successful_slot.read().await;
    let slots: Vec<(usize, std::path::PathBuf)> = state
        .build_pool
        .slots
        .iter()
        .map(|s| (s.id, s.exe_path()))
        .collect();
    pick_slot_decision(last, &slots, |p| p.exists())
}

/// Snapshot of cross-slot SHA state — what resolve_source_exe would pick now,
/// each slot's sidecar SHA (`None` when absent), and the drift warning (if any).
pub struct SlotFreshness {
    pub picked_slot_id: Option<usize>,
    /// Per-slot provenance: `(slot_id, (sha, source))`. `source` is `None` when
    /// the slot has no provenance sidecar; `sha` is `None` when the build's
    /// git probe failed. Used by `GET /builds` to surface `git_sha` + `source`.
    pub slot_provenance: Vec<(usize, SlotProvenanceKey)>,
    pub drift: Option<SlotShaDrift>,
    /// Sibling warning: a stale exe at the legacy `target/debug/` location
    /// that operators sometimes produce by running `cargo build` from the
    /// workspace root instead of into a slot. See
    /// [`detect_target_debug_staleness`] for the comparison rule;
    /// operator-facing recovery is documented in the `feedback_runner_manual_build`
    /// memory.
    pub target_debug_staleness: Option<TargetDebugStaleness>,
    /// The OPPOSITE direction, and the consequential one: the picked slot exe
    /// is older than a local `target/debug` build, i.e. the operator compiled
    /// code the supervisor may be about to ignore. Carries `adopted` — whether
    /// resolution will run the local build or the slot — so a reader can answer
    /// "is my build what runs?" without starting a runner and reading the log.
    ///
    /// The two fields are mutually exclusive by construction: `target_debug_staleness`
    /// needs the legacy exe OLDER than every slot, this one needs it NEWER than
    /// the picked slot.
    pub local_build_adoption: Option<LocalBuildAdoption>,
}

/// Compute the cross-slot SHA snapshot. Used by both `resolve_source_exe`
/// (which emits the warning) and `GET /builds` (which surfaces it as JSON).
pub async fn compute_slot_freshness(state: &SharedState) -> SlotFreshness {
    let slot_provenance: Vec<(usize, SlotProvenanceKey)> = state
        .build_pool
        .slots
        .iter()
        .map(|s| {
            let prov = read_slot_provenance(&s.target_dir);
            let key: SlotProvenanceKey = match prov {
                Some(p) => (p.sha, Some(p.source)),
                None => (None, None),
            };
            (s.id, key)
        })
        .collect();
    let picked_slot_id = pick_slot_for_resolution(state).await;
    let drift = picked_slot_id.and_then(|pid| {
        let picked = slot_provenance
            .iter()
            .find(|(id, _)| *id == pid)
            .map(|(_, k)| k.clone())
            .unwrap_or((None, None));
        detect_slot_sha_drift(pid, &picked, &slot_provenance)
    });
    let target_debug_staleness = compute_target_debug_staleness_for_state(state);
    // Same evaluator the start path runs, so `GET /builds` reports the decision
    // resolution will actually make rather than a second derivation of it.
    let local_build_adoption = picked_slot_id.and_then(|pid| {
        evaluate_local_build_adoption(
            &state.config,
            RunnerBuildProfile::Dev,
            pid,
            &state.config.runner_exe_path_for_slot(pid),
        )
    });
    SlotFreshness {
        picked_slot_id,
        slot_provenance,
        drift,
        target_debug_staleness,
        local_build_adoption,
    }
}

// =============================================================================
// Legacy target/debug/ staleness detection (feedback_runner_manual_build)
// =============================================================================
//
// The supervisor's build pool writes exes into `target-pool/slot-N/debug/`.
// An operator running `cargo build` from the runner workspace root produces
// an exe at `<workspace>/target/debug/qontinui-runner.exe` — NOT in any slot.
// `resolve_source_exe` never picks from that path, so the workspace-root exe
// can sit stale indefinitely while slot exes move forward. Anyone scripting
// against `target/debug/qontinui-runner.exe` (or the operator expecting
// `spawn-test {rebuild:false}` to use it) hits silent staleness.
//
// This module surfaces the staleness as observability — same shape as the
// cross-slot SHA drift check, on the adjacent surface. It does NOT promote
// the legacy path to a resolution source.
//
// Scope note (since local-build adoption landed): the legacy path CAN now beat
// a slot, but only through `evaluate_local_build_adoption`, which requires the
// legacy exe to be NEWER than the picked slot. That is the exact negation of
// this module's precondition, so the two can never both fire and nothing here
// promotes anything. The promoting direction lives in `PoolBehindLocalBuild` /
// `local_build_is_adoptable`.

/// Structured warning produced when the legacy `target/debug/qontinui-runner.exe`
/// is older than every build-pool slot exe. Pure data — emitted to logs and
/// `/builds`; never alters resolution.
///
/// "Never alters resolution" is a claim about THIS finding, not about the
/// legacy path in general: a legacy exe NEWER than the picked slot can be
/// adopted over it ([`local_build_is_adoptable`]), and that condition is the
/// negation of this one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetDebugStaleness {
    /// Absolute path to the legacy exe (`<workspace>/target/debug/qontinui-runner.exe`).
    pub legacy_path: std::path::PathBuf,
    /// mtime of the legacy exe.
    pub legacy_mtime: std::time::SystemTime,
    /// The oldest mtime across slots that have an exe on disk. Surface this
    /// (not the newest) so the operator knows the staleness gap reaches even
    /// the laggard slot — "legacy is older than every slot".
    pub oldest_slot_mtime: std::time::SystemTime,
}

/// Pure mtime-comparison core of [`detect_target_debug_staleness`]. Separated
/// so the staleness rule can be exercised with synthetic timestamps in tests
/// without depending on filesystem mtime resolution.
///
/// Returns `Some` only when:
/// - `legacy_mtime` is `Some`, AND
/// - at least one entry in `slot_mtimes` is `Some`, AND
/// - `legacy_mtime` is strictly less than every `Some` slot mtime.
///
/// `None` entries in `slot_mtimes` (failed reads, missing exes) are silently
/// skipped — matches the per-slot scan pattern in [`newest_slot_binary_mtime`].
pub fn compute_target_debug_staleness(
    legacy_path: &std::path::Path,
    legacy_mtime: Option<std::time::SystemTime>,
    slot_mtimes: &[Option<std::time::SystemTime>],
) -> Option<TargetDebugStaleness> {
    let legacy = legacy_mtime?;
    let oldest_slot = slot_mtimes.iter().filter_map(|m| *m).min()?;
    // Strict `<` — equal mtimes are NOT stale (same build wave; jitter possible).
    if legacy < oldest_slot {
        Some(TargetDebugStaleness {
            legacy_path: legacy_path.to_path_buf(),
            legacy_mtime: legacy,
            oldest_slot_mtime: oldest_slot,
        })
    } else {
        None
    }
}

/// Detect whether a legacy `target/debug/qontinui-runner.exe` is older than
/// every slot exe in the build pool. Returns `Some` only when:
/// - the legacy file exists AND its mtime is readable, AND
/// - at least one slot exe exists with a readable mtime, AND
/// - the legacy mtime is strictly older than every readable slot mtime.
///
/// Slot paths that can't be stat'd are silently skipped (matches the pattern
/// in [`newest_slot_binary_mtime`]). If all slot reads fail, treat that as
/// "no baseline" and return `None`.
///
/// **Observability only** — this finding never alters which artifact wins.
/// The non-pool exe reaches resolution two ways and NEITHER is available while
/// this warning can fire: as preference 3, only when no slot has an exe at all
/// (and then [`unverified_exe_gate`] refuses it rather than launching it
/// silently); or by ADOPTION over a staler slot, which requires the legacy exe
/// to be NEWER than the picked slot — the negation of the condition here. So
/// whenever this fires, a slot still wins.
pub fn detect_target_debug_staleness(
    legacy_exe_path: &std::path::Path,
    slot_exe_paths: &[(usize, &std::path::Path)],
) -> Option<TargetDebugStaleness> {
    let legacy_mtime = match std::fs::metadata(legacy_exe_path).and_then(|m| m.modified()) {
        Ok(t) => Some(t),
        Err(e) => {
            debug!(
                "detect_target_debug_staleness: legacy mtime unreadable at {:?}: {} \
                 — skipping staleness check",
                legacy_exe_path, e
            );
            None
        }
    };
    let slot_mtimes: Vec<Option<std::time::SystemTime>> = slot_exe_paths
        .iter()
        .map(|(_, p)| std::fs::metadata(p).and_then(|m| m.modified()).ok())
        .collect();
    compute_target_debug_staleness(legacy_exe_path, legacy_mtime, &slot_mtimes)
}

/// The picked build-pool slot exe is OLDER than a local `target/debug` build —
/// i.e. the operator compiled fresh code that the supervisor is about to ignore.
///
/// This is the INVERSE of [`TargetDebugStaleness`], and it is the direction that
/// actually costs the operator a rebuild. `dev-start.ps1` runs
/// `cargo build --bin qontinui-runner --features custom-protocol` with no
/// `CARGO_TARGET_DIR`, so its artifact lands at `target/debug/` — which
/// [`resolve_source_exe_detailed`] uses only as preference 3, "when NO slot has
/// an exe at all". While any slot exe exists the local build is discarded *by
/// construction*, and the console still prints "Runner binary rebuilt".
///
/// Measured live 2026-08-29: the operator's build landed at 15:59Z; the
/// supervisor then resolved slot 0 (`61be4b001cee`, built the previous day at
/// 22:31Z) and ran that. Two operator "rebuilds" in a row silently ran
/// 17.5-hour-old code, and nothing in any log said so — only the opposite
/// direction was ever checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PoolBehindLocalBuild {
    pub legacy_path: std::path::PathBuf,
    pub legacy_mtime: std::time::SystemTime,
    pub picked_slot_id: usize,
    pub picked_slot_mtime: std::time::SystemTime,
}

/// Detect that the picked slot exe is strictly older than the local
/// `target/debug` exe.
///
/// Strict `>` on the legacy side — equal mtimes are the same build wave and are
/// NOT a finding (mirrors [`compute_target_debug_staleness`]). Unreadable
/// mtimes yield `None`: an unknown timestamp is never reported as a finding.
pub fn compute_pool_behind_local_build(
    legacy_path: &std::path::Path,
    legacy_mtime: Option<std::time::SystemTime>,
    picked_slot_id: usize,
    picked_slot_mtime: Option<std::time::SystemTime>,
) -> Option<PoolBehindLocalBuild> {
    let legacy = legacy_mtime?;
    let picked = picked_slot_mtime?;
    if legacy > picked {
        Some(PoolBehindLocalBuild {
            legacy_path: legacy_path.to_path_buf(),
            legacy_mtime: legacy,
            picked_slot_id,
            picked_slot_mtime: picked,
        })
    } else {
        None
    }
}

/// Is a local build ADOPTABLE — may the supervisor run it in place of the
/// staler slot exe?
///
/// Only when it carries a provenance sidecar that demonstrably describes THIS
/// file. Two independent conditions, both required:
///
/// 1. **A vouched source.** [`BuildSource::is_vouched`] — a `live_tree` or
///    `origin_main` build. An `override` tree is foreign by definition.
/// 2. **The sidecar is not stale relative to the exe.** `npm run tauri dev`
///    writes the SAME path with `--no-default-features` (no `custom-protocol`),
///    producing a binary that loads its frontend from the Vite dev server and
///    shows "refused to connect" when the supervisor launches it standalone
///    (observed 2026-08-05). Such a build writes no sidecar — but it can
///    OVERWRITE an exe whose sidecar is still lying around. Requiring the
///    sidecar to be at least as new as the exe rejects that case, so a dev-mode
///    binary can never be adopted on the strength of an earlier stamp.
///
/// Everything else is refused and merely warned about. An unidentified artifact
/// is never promoted over a slot on the strength of its mtime alone — mtime says
/// when a file was written, not what is in it.
pub fn local_build_is_adoptable(
    provenance: Option<&BuildProvenance>,
    sidecar_mtime: Option<std::time::SystemTime>,
    legacy_mtime: std::time::SystemTime,
) -> bool {
    let Some(p) = provenance else { return false };
    if !p.source.is_vouched() {
        return false;
    }
    match sidecar_mtime {
        Some(t) => t >= legacy_mtime,
        None => false,
    }
}

/// Format a [`PoolBehindLocalBuild`] for the operator, saying what will happen.
pub fn format_pool_behind_local_build_warning(s: &PoolBehindLocalBuild, adopted: bool) -> String {
    let legacy_iso: chrono::DateTime<chrono::Utc> = s.legacy_mtime.into();
    let slot_iso: chrono::DateTime<chrono::Utc> = s.picked_slot_mtime.into();
    if adopted {
        format!(
            "pool_behind_local_build: local build {} (mtime {}) is NEWER than \
             picked slot {} (mtime {}) — running the local build, because a \
             rebuild must take the latest code. It carries a vouched provenance \
             sidecar describing this exact file. Pass use_lkg:true to pin the \
             last-known-good binary instead.",
            s.legacy_path.display(),
            legacy_iso.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            s.picked_slot_id,
            slot_iso.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        )
    } else {
        format!(
            "pool_behind_local_build: local build {} (mtime {}) is NEWER than \
             picked slot {} (mtime {}), but carries no vouched provenance sidecar \
             describing this file — running the SLOT exe, so your local build is \
             NOT what is running. Rebuild through the supervisor (POST \
             /runner/restart {{\"rebuild\": true}}) to put the latest code \
             in a slot.",
            s.legacy_path.display(),
            legacy_iso.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            s.picked_slot_id,
            slot_iso.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        )
    }
}

/// The `pool_behind_local_build` finding together with the decision resolution
/// will act on.
///
/// Computed in exactly ONE place ([`evaluate_local_build_adoption`]) so the
/// observability surface (`GET /builds`) can never disagree with what the start
/// path is about to do. Two independent copies of this decision would be a worse
/// failure than the one they report: an operator told "your build IS running" by
/// a route that re-derived it differently has no way to notice.
#[derive(Debug, Clone)]
pub struct LocalBuildAdoption {
    /// The mtime comparison: the local build is newer than the picked slot.
    pub finding: PoolBehindLocalBuild,
    /// Will resolution actually RUN the local build instead of the picked slot?
    /// `false` = the slot still wins and the operator's build is NOT running.
    pub adopted: bool,
    /// Which cargo target-dir precedence level produced the local build.
    pub target_dir_source: TargetDirSource,
    /// The provenance sidecar beside the local build. `None` is an honest
    /// UNKNOWN — and is also exactly why `adopted` is then `false`.
    pub provenance: Option<BuildProvenance>,
}

impl LocalBuildAdoption {
    /// The operator-facing line, which states WHICH binary actually runs.
    pub fn message(&self) -> String {
        format_pool_behind_local_build_warning(&self.finding, self.adopted)
    }
}

/// Is the local `target/debug` build newer than the slot resolution picked, and
/// if so may it be adopted over that slot?
///
/// `None` when there is nothing to say: no readable local build, no readable
/// slot mtime, or the slot is at least as new (the healthy steady state).
///
/// `profile` is the profile being resolved: the local build compared is the
/// one in THAT profile's dir (`target/debug/` for the pool, `target/release-checked/`
/// against the primary's own build dir).
pub fn evaluate_local_build_adoption(
    config: &crate::config::SupervisorConfig,
    profile: RunnerBuildProfile,
    picked_slot_id: usize,
    picked_slot_path: &std::path::Path,
) -> Option<LocalBuildAdoption> {
    let (target_dir_source, legacy_exe) = config.runner_exe_path_resolved(profile);
    evaluate_local_build_adoption_at(
        &legacy_exe,
        target_dir_source,
        picked_slot_id,
        picked_slot_path,
    )
}

/// Filesystem core of [`evaluate_local_build_adoption`], taking explicit paths
/// instead of reading them off `SupervisorConfig`.
///
/// Separated so the composition — finding, sidecar read, freshness rule,
/// adoption verdict — is testable against a `tempfile` tree without mutating
/// `CARGO_TARGET_DIR`, which no test may set without breaking its neighbours.
/// (`runner_exe_path_resolved` reads it at level-1 precedence in production;
/// a unit-test build's config does not read it at all, see
/// [`crate::config::AmbientTargetDir`].)
pub fn evaluate_local_build_adoption_at(
    legacy_exe: &std::path::Path,
    target_dir_source: TargetDirSource,
    picked_slot_id: usize,
    picked_slot_path: &std::path::Path,
) -> Option<LocalBuildAdoption> {
    let finding = compute_pool_behind_local_build(
        legacy_exe,
        file_mtime(legacy_exe),
        picked_slot_id,
        file_mtime(picked_slot_path),
    )?;
    let provenance = read_provenance_beside_exe(legacy_exe);
    // Derive the sidecar path from the same parent the provenance read uses.
    // No `unwrap_or_else(exe)` fallback: statting the exe AS its own sidecar is
    // meaningless, and a parentless exe path has no sidecar to find — `None`
    // says exactly that.
    let sidecar_mtime = legacy_exe
        .parent()
        .map(|d| d.join(SLOT_PROVENANCE_SIDECAR_FILENAME))
        .and_then(|p| file_mtime(&p));
    let adopted =
        local_build_is_adoptable(provenance.as_ref(), sidecar_mtime, finding.legacy_mtime);
    Some(LocalBuildAdoption {
        finding,
        adopted,
        target_dir_source,
        provenance,
    })
}

/// Format a [`TargetDebugStaleness`] as a human-readable warning line.
pub fn format_target_debug_warning(s: &TargetDebugStaleness) -> String {
    let legacy_iso: chrono::DateTime<chrono::Utc> = s.legacy_mtime.into();
    let oldest_iso: chrono::DateTime<chrono::Utc> = s.oldest_slot_mtime.into();
    format!(
        "target_debug_staleness: non-pool exe {} (mtime {}) is older than every \
         slot exe (oldest slot mtime {}). Being OLDER is what makes it unused: \
         a non-pool exe NEWER than the picked slot can be adopted over that \
         slot, but this one loses to every slot. If every slot is emptied, \
         spawn-test {{rebuild:false}} falls through to it (preference 3) and it \
         is then refused unless allow_stale_fallback is set. Either rebuild via \
         supervisor (build into a slot) or delete the stale exe. See \
         feedback_runner_manual_build.",
        s.legacy_path.display(),
        legacy_iso.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        oldest_iso.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
    )
}

/// Read the legacy + slot exe paths from `SharedState` and run the staleness
/// check. Returns `None` when the legacy exe is absent, no slot exes exist,
/// or the legacy exe is not strictly older than every slot exe.
fn compute_target_debug_staleness_for_state(state: &SharedState) -> Option<TargetDebugStaleness> {
    let legacy = state.config.runner_exe_path(RunnerBuildProfile::Dev);
    let slot_paths: Vec<(usize, std::path::PathBuf)> = state
        .build_pool
        .slots
        .iter()
        .map(|s| (s.id, s.exe_path()))
        .collect();
    let slot_refs: Vec<(usize, &std::path::Path)> = slot_paths
        .iter()
        .map(|(id, p)| (*id, p.as_path()))
        .collect();
    detect_target_debug_staleness(&legacy, &slot_refs)
}

// =============================================================================
// Source-exe resolution + identity
// =============================================================================

/// Where the resolved source exe came from. Reported in logs and on the spawn
/// response so a caller can always see which path won — the reason the
/// 54-day-old-binary spawn went unnoticed is that nothing reported the path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExeOrigin {
    /// A build-pool slot (`target-pool/slot-N/debug/`) — preference 1/2.
    Slot(usize),
    /// The non-pool cargo target dir — preference 3 — resolved through cargo's
    /// own target-dir precedence. The variant carries WHICH precedence level
    /// won (`CARGO_TARGET_DIR`, `build.target-dir`, workspace default).
    ///
    /// **Last-resort fallthrough only.** Reaching it means every build-pool
    /// slot was empty, so resolution landed on the artifact nobody maintains.
    /// This is the origin the `LEGACY_EXE_FALLBACK` dev-state names.
    CargoTargetDir(TargetDirSource),
    /// The SAME path as [`ExeOrigin::CargoTargetDir`], reached deliberately: a
    /// local build NEWER than the picked slot that carried a vouched provenance
    /// sidecar describing itself, so resolution ADOPTED it over the slot (see
    /// [`local_build_is_adoptable`]).
    ///
    /// **Why a distinct variant and not a flag on `CargoTargetDir`.** The two
    /// are the same *path* under opposite *conditions*: the fallthrough means
    /// "nothing better existed and this artifact has no identity", adoption
    /// means "something better DID exist and it proved what it is". Adoption
    /// landed reporting itself as `CargoTargetDir`, and `slot_id() == None` is
    /// precisely what `LEGACY_EXE_FALLBACK` keys on — so every healthy
    /// `dev-start.ps1` adoption raised the 2026-06-07 white-screen incident
    /// state, feeding a risk model that can route a start to the LKG binary.
    /// That re-creates the exact defect adoption exists to fix, through the
    /// dev-action door instead of the resolution one.
    AdoptedLocalBuild(TargetDirSource),
    /// A per-runner `source_exe_override` (today: the LKG pin).
    PinnedOverride,
    /// The primary's dedicated build dir (`target-pool/primary/<profile-dir>/`),
    /// built by the supervisor in an optimized profile. The primary's analogue
    /// of [`ExeOrigin::Slot`]: a supervisor build, gated the same way.
    PrimaryBuildDir(RunnerBuildProfile),
    /// The primary's optimized profile had nothing startable and its build
    /// failed, so an UNATTENDED start fell back to an LKG — the profile is the
    /// LKG's. `Dev` is the debug fallback that `/health` shows as configured ≠
    /// observed. Never produced for an operator start (which refuses instead).
    LkgFallback(RunnerBuildProfile),
}

impl ExeOrigin {
    /// Stable machine-readable label for logs and API responses.
    pub fn label(self) -> String {
        match self {
            ExeOrigin::Slot(id) => format!("slot-{id}"),
            ExeOrigin::CargoTargetDir(src) => format!("cargo_target_dir:{}", src.label()),
            ExeOrigin::AdoptedLocalBuild(src) => {
                format!("adopted_local_build:{}", src.label())
            }
            ExeOrigin::PinnedOverride => "pinned_override".to_string(),
            ExeOrigin::PrimaryBuildDir(profile) => format!("primary_build_dir:{profile}"),
            ExeOrigin::LkgFallback(profile) => format!("lkg_fallback:{profile}"),
        }
    }

    /// The build-pool slot id, when the exe came from one.
    pub fn slot_id(self) -> Option<usize> {
        match self {
            ExeOrigin::Slot(id) => Some(id),
            _ => None,
        }
    }

    /// The cargo target-dir precedence level, for the two origins that resolve
    /// to the non-pool path. `None` for a slot or a pinned override.
    pub fn target_dir_source(self) -> Option<TargetDirSource> {
        match self {
            ExeOrigin::CargoTargetDir(src) | ExeOrigin::AdoptedLocalBuild(src) => Some(src),
            ExeOrigin::Slot(_)
            | ExeOrigin::PinnedOverride
            | ExeOrigin::PrimaryBuildDir(_)
            | ExeOrigin::LkgFallback(_) => None,
        }
    }

    /// Did resolution fall THROUGH to the unmaintained non-pool artifact
    /// because no build-pool slot had an exe at all?
    ///
    /// The `LEGACY_EXE_FALLBACK` dev-state predicate — and deliberately NOT
    /// `slot_id().is_none()`. Since local-build adoption landed there are two
    /// slot-less origins with opposite meanings, and conflating them reports
    /// the 2026-06-07 white-screen incident state on the healthy path. See
    /// [`ExeOrigin::AdoptedLocalBuild`].
    pub fn is_legacy_fallback(self) -> bool {
        matches!(self, ExeOrigin::CargoTargetDir(_))
    }
}

/// A resolved runner exe plus everything needed to judge and report it: where
/// it came from, when it was written, and what build identity it carries.
///
/// `provenance == None` is an honest UNKNOWN — never "fine". The identity gate
/// ([`unverified_exe_gate`]) treats it as a refusal condition on the non-pool
/// path, because an artifact with no identity cannot be shown to match what the
/// caller asked for.
#[derive(Debug, Clone)]
pub struct ResolvedRunnerExe {
    pub path: std::path::PathBuf,
    pub origin: ExeOrigin,
    /// mtime of the resolved exe, `None` when unreadable.
    pub mtime: Option<std::time::SystemTime>,
    /// Build identity recorded next to the artifact, when there is one.
    pub provenance: Option<BuildProvenance>,
    /// Set when the identity gate ALLOWED an unverified artifact through an
    /// explicit opt-in. Callers MUST surface it — an opted-in stale spawn
    /// states its staleness, it does not go quiet.
    pub unverified_warning: Option<String>,
    /// The cargo profile of the resolved artifact — what the runner will
    /// actually be (the configured profile, except on an LKG fallback).
    pub profile: RunnerBuildProfile,
    /// Why the resolved profile differs from the configured one, when it does
    /// (the unattended dev-LKG fallback). Surfaced on `/health`.
    pub profile_fallback: Option<String>,
}

impl ResolvedRunnerExe {
    pub fn slot_id(&self) -> Option<usize> {
        self.origin.slot_id()
    }

    /// mtime as RFC3339, for messages and API responses.
    pub fn mtime_rfc3339(&self) -> Option<String> {
        self.mtime.map(|m| {
            let dt: chrono::DateTime<chrono::Utc> = m.into();
            dt.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
        })
    }

    /// Human-readable build identity: `sha (source)`, or an explicit "absent"
    /// so a reader can never mistake unknown for current.
    pub fn identity_label(&self) -> String {
        match &self.provenance {
            Some(p) => format!(
                "sha {} (source {}, built_from {}, built_at {})",
                p.sha.as_deref().unwrap_or("(unknown)"),
                source_label(p.source),
                p.built_from,
                p.built_at,
            ),
            None => "ABSENT (no provenance sidecar next to the artifact)".to_string(),
        }
    }
}

/// Read the provenance sidecar sitting NEXT TO an exe (as opposed to
/// [`read_slot_provenance`], which takes a slot's target dir and joins
/// `debug/`). Used for the non-pool artifact, which has no slot.
pub fn read_provenance_beside_exe(exe_path: &std::path::Path) -> Option<BuildProvenance> {
    let sidecar = exe_path.parent()?.join(SLOT_PROVENANCE_SIDECAR_FILENAME);
    let content = std::fs::read_to_string(&sidecar).ok()?;
    serde_json::from_str::<BuildProvenance>(&content).ok()
}

/// Env kill-switch: treat every start as if the caller had opted into an
/// unverified exe. Exists so a box whose build pool is empty and whose only
/// artifact is a sidecar-less manual build can still start a runner without a
/// supervisor rebuild — the same shape as
/// `QONTINUI_SUPERVISOR_NO_CRASH_RESTART`. The staleness is still logged and
/// still reported on the response; only the refusal is waived.
pub const ALLOW_UNVERIFIED_EXE_ENV: &str = "QONTINUI_SUPERVISOR_ALLOW_UNVERIFIED_EXE";

/// Is the fleet-level unverified-exe opt-in set?
pub(crate) fn allow_unverified_exe_env() -> bool {
    std::env::var(ALLOW_UNVERIFIED_EXE_ENV)
        .ok()
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false)
}

/// Verdict of [`unverified_exe_gate`] on the allow side.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExeIdentityVerdict {
    /// Positive evidence the artifact is a vouched supervisor build (or it came
    /// from a build-pool slot, which has its own [`start_provenance_gate`]).
    Verified,
    /// Identity is unknown or foreign, and an explicit opt-in allowed it. The
    /// string states the staleness and MUST be surfaced to the caller.
    AllowedByOptIn(String),
}

/// Refuse to start a runner from an artifact that cannot be shown to be what
/// was asked for.
///
/// **Scope: the two non-pool origins only** (`ExeOrigin::CargoTargetDir` and
/// `ExeOrigin::AdoptedLocalBuild` — the same path, reached by fallthrough and
/// by adoption respectively; both run this gate). Slot
/// artifacts keep their existing posture ([`start_provenance_gate`]: refuse only
/// on POSITIVE evidence of a foreign tree, warn-and-proceed on absence), because
/// a slot exe at least came from a supervisor build and a refusal there would
/// brick the normal path.
///
/// **Why absence refuses HERE and warns THERE.** Absence can only arise on the
/// FALLTHROUGH arm — an adopted local build carries a vouched sidecar by
/// construction, which is this gate's own allow condition — and fallthrough
/// happens only when NO slot has an exe at all, an already-degenerate state.
/// It is then the artifact nobody maintains: on the fleet box it was a 54-day-old
/// binary that started healthy, served the UI Bridge, and made a
/// `spawn-test {rebuild:false}` measure code from June while the caller believed
/// it was testing a branch. Warning about that and launching it anyway is
/// exactly the false green this gate exists to remove, so unknown reads as
/// *refuse*, not as *fine*. The escape hatches are explicit:
/// `allow_stale_fallback: true` per request, or the
/// `QONTINUI_SUPERVISOR_ALLOW_UNVERIFIED_EXE=1` env kill-switch — both of which
/// still report the staleness rather than hiding it.
///
/// Pure (no I/O, no state) so the decision is unit-testable.
pub fn unverified_exe_gate(
    allow_unverified: bool,
    resolved: &ResolvedRunnerExe,
) -> Result<ExeIdentityVerdict, SupervisorError> {
    let target_dir_source = match resolved.origin {
        // Slots, the primary build dir, LKGs and explicit pins are governed
        // elsewhere — each is a supervisor-produced artifact.
        ExeOrigin::Slot(_)
        | ExeOrigin::PinnedOverride
        | ExeOrigin::PrimaryBuildDir(_)
        | ExeOrigin::LkgFallback(_) => return Ok(ExeIdentityVerdict::Verified),
        // Both non-pool origins run the SAME gate. An adopted local build is
        // vouched by construction, so it takes the allow arm below — but it is
        // routed through the identical predicate rather than short-circuited,
        // so a future tightening of the gate cannot be bypassed by having been
        // adopted. `an_adopted_local_build_passes_the_unverified_exe_gate`
        // pins the agreement between the two.
        ExeOrigin::CargoTargetDir(src) | ExeOrigin::AdoptedLocalBuild(src) => src,
    };

    // Positive evidence of a vouched supervisor build — allow.
    if let Some(p) = &resolved.provenance {
        if p.source.is_vouched() {
            return Ok(ExeIdentityVerdict::Verified);
        }
    }

    let mtime = resolved.mtime_rfc3339();
    let detail = format!(
        "Refusing to start a runner from {path}: the supervisor cannot show this binary is the \
         code you asked for. Resolved outside the build pool via cargo's target-dir precedence \
         ({target_dir_source}); mtime {mtime}; build identity {identity}. No build-pool slot has \
         an exe, so resolution fell through to this artifact — the one nobody maintains (on \
         2026-08-06 it was a 54-day-old binary that started healthy and served the UI Bridge \
         while a spawn-test believed it was measuring a branch). Recovery: \
         POST /runners/spawn-test {{\"rebuild\": true}} (for the primary, POST /runner/restart \
         {{\"rebuild\": true}}) so the \
         binary carries a provenance record. To deliberately run whatever exists, re-send with \
         {{\"allow_stale_fallback\": true}} — the response will state the staleness — or set \
         {env}=1 on the supervisor.",
        path = resolved.path.display(),
        target_dir_source = target_dir_source.label(),
        mtime = mtime.as_deref().unwrap_or("(unreadable)"),
        identity = resolved.identity_label(),
        env = ALLOW_UNVERIFIED_EXE_ENV,
    );

    if allow_unverified {
        return Ok(ExeIdentityVerdict::AllowedByOptIn(format!(
            "Starting from UNVERIFIED runner exe {path} by explicit opt-in. Resolved via \
             {target_dir_source}; mtime {mtime}; build identity {identity}. This binary's \
             contents are not attributable to any commit — do NOT read a test result from it \
             as evidence about a branch.",
            path = resolved.path.display(),
            target_dir_source = target_dir_source.label(),
            mtime = mtime.as_deref().unwrap_or("(unreadable)"),
            identity = resolved.identity_label(),
        )));
    }

    Err(SupervisorError::UnverifiedExe(Box::new(
        crate::error::UnverifiedExeInfo {
            path: resolved.path.display().to_string(),
            mtime,
            build_sha: resolved.provenance.as_ref().and_then(|p| p.sha.clone()),
            build_source: resolved
                .provenance
                .as_ref()
                .map(|p| source_label(p.source).to_string()),
            target_dir_source: target_dir_source.label().to_string(),
            detail,
        },
    )))
}

/// Locate the most recent successfully-built runner exe across the build pool.
///
/// Preference order:
/// 1. The exe in the slot recorded as `last_successful_slot` (fresh build).
/// 2. Any slot whose exe exists on disk (e.g. after a supervisor restart).
/// 3. The non-pool cargo target dir — resolved through cargo's OWN target-dir
///    precedence ([`crate::config::TargetDirSource`]), not a hardcoded
///    `<workspace>/target/debug` — for builds that predate the build pool or
///    were run by hand.
///
/// After picking a slot (preference 1 or 2), this function emits a `WARN`
/// log line when the picked slot's `.git_sha` sidecar differs from any other
/// slot's sidecar. The warning is observability only — resolution proceeds
/// with the picked slot regardless. See `proj_supervisor_slot_resolution_order`.
///
/// Resolves in the `dev` profile — the profile of every temp and named runner,
/// which is what every caller of this thin wrapper starts.
pub async fn resolve_source_exe(
    state: &SharedState,
) -> Result<std::path::PathBuf, SupervisorError> {
    resolve_source_exe_detailed(state, RunnerBuildProfile::Dev)
        .await
        .map(|r| r.path)
}

/// [`resolve_source_exe`] variant that ALSO returns the [`ExeOrigin`] the exe
/// came from.
///
/// It returns the ORIGIN rather than a bare `Option<usize>` slot id because
/// there are now two slot-less origins with opposite meanings — the
/// preference-3 fallthrough and an adopted local build — and a caller handed
/// only `None` cannot tell the incident from the healthy outcome. Callers that
/// want the slot id call [`ExeOrigin::slot_id`]; callers asking "did we fall
/// through to the unmaintained artifact?" call [`ExeOrigin::is_legacy_fallback`].
///
/// Exists so the start-path provenance gate can be evaluated on the SAME pick
/// the resolution deploys: the previous shape (gate runs its own
/// `pick_slot_for_resolution`, then `resolve_source_exe` re-picks) had a
/// race — a build succeeding between the two picks moves
/// `last_successful_slot`, so resolution could deploy a slot the gate never
/// evaluated. A freshly-succeeded OVERRIDE build is exactly what moves
/// `last_successful_slot`, i.e. the race window reintroduced the incident
/// class the gate exists to kill. One pick, gate and path from the same id.
pub async fn resolve_source_exe_with_origin(
    state: &SharedState,
    profile: RunnerBuildProfile,
) -> Result<(ExeOrigin, std::path::PathBuf), SupervisorError> {
    resolve_source_exe_detailed(state, profile)
        .await
        .map(|r| (r.origin, r.path))
}

/// Full resolution in `profile`: the winning path, WHICH source produced it,
/// its mtime and its build identity. The thinner wrappers above delegate here
/// so there is exactly one resolution implementation.
///
/// `profile` selects the artifact store: `Dev` resolves the build pool (every
/// temp and named runner, and a primary configured as `dev` — behaviour
/// unchanged); an optimized profile resolves the primary's own build dir
/// ([`resolve_primary_dir_exe`]). An optimized resolution NEVER yields a `dev`
/// artifact — that substitution is a decision only the primary start path
/// makes, and only for an unattended start ([`crate::process::primary_start`]).
pub async fn resolve_source_exe_detailed(
    state: &SharedState,
    profile: RunnerBuildProfile,
) -> Result<ResolvedRunnerExe, SupervisorError> {
    if profile != RunnerBuildProfile::Dev {
        return resolve_primary_dir_exe(state, profile)
            .await
            .ok_or_else(|| {
                let tried = std::iter::once(state.config.primary_exe_path(profile))
                    .chain(
                        state
                            .config
                            .runner_exe_candidates(profile)
                            .into_iter()
                            .map(|(_, p)| p),
                    )
                    .map(|p| p.display().to_string())
                    .collect::<Vec<_>>()
                    .join("; ");
                SupervisorError::Process(format!(
                    "No {profile} runner exe found (tried: {tried}). Build one with \
                 POST /runner/restart {{\"rebuild\": true}}."
                ))
            });
    }
    resolve_pool_exe(state).await
}

/// Resolution for an optimized primary profile. `None` when no artifact of
/// `profile` exists anywhere.
///
/// 1. The supervisor's own build, `target-pool/primary/<profile-dir>/` —
///    unless a NEWER, vouched local build of the same profile
///    (`<target>/<profile-dir>/`, what dev-start builds) can be adopted over it,
///    by the same rule a slot uses ([`evaluate_local_build_adoption_at`]).
/// 2. Otherwise the local build of that profile through cargo's target-dir
///    precedence — `CargoTargetDir` when it proves nothing, so the caller's
///    [`unverified_exe_gate`] decides; `AdoptedLocalBuild` when it carries a
///    vouched sidecar.
pub async fn resolve_primary_dir_exe(
    state: &SharedState,
    profile: RunnerBuildProfile,
) -> Option<ResolvedRunnerExe> {
    let built = state.config.primary_exe_path(profile);
    if built.exists() {
        if let Some(adoption) = evaluate_local_build_adoption(
            &state.config,
            profile,
            crate::build_profile::PRIMARY_BUILD_SLOT_ID,
            &built,
        ) {
            let msg = adoption.message();
            if adoption.adopted {
                info!("{}", msg);
                state
                    .logs
                    .emit(LogSource::Supervisor, LogLevel::Info, msg)
                    .await;
                return Some(ResolvedRunnerExe {
                    mtime: Some(adoption.finding.legacy_mtime),
                    path: adoption.finding.legacy_path,
                    origin: ExeOrigin::AdoptedLocalBuild(adoption.target_dir_source),
                    provenance: adoption.provenance,
                    unverified_warning: None,
                    profile,
                    profile_fallback: None,
                });
            }
            warn!("{}", msg);
            state
                .logs
                .emit(LogSource::Supervisor, LogLevel::Warn, msg)
                .await;
        }
        return Some(ResolvedRunnerExe {
            mtime: file_mtime(&built),
            provenance: read_provenance_beside_exe(&built),
            path: built,
            origin: ExeOrigin::PrimaryBuildDir(profile),
            unverified_warning: None,
            profile,
            profile_fallback: None,
        });
    }
    let candidates = state.config.runner_exe_candidates(profile);
    let (src, path) = candidates.into_iter().find(|(_, p)| p.exists())?;
    let provenance = read_provenance_beside_exe(&path);
    let sidecar_mtime = path
        .parent()
        .map(|d| d.join(SLOT_PROVENANCE_SIDECAR_FILENAME))
        .and_then(|p| file_mtime(&p));
    let mtime = file_mtime(&path);
    let adoptable =
        mtime.is_some_and(|m| local_build_is_adoptable(provenance.as_ref(), sidecar_mtime, m));
    Some(ResolvedRunnerExe {
        mtime,
        provenance,
        path,
        origin: if adoptable {
            ExeOrigin::AdoptedLocalBuild(src)
        } else {
            ExeOrigin::CargoTargetDir(src)
        },
        unverified_warning: None,
        profile,
        profile_fallback: None,
    })
}

/// Pool resolution (the `dev` profile): the existing slot ladder.
async fn resolve_pool_exe(state: &SharedState) -> Result<ResolvedRunnerExe, SupervisorError> {
    if let Some(picked_id) = pick_slot_for_resolution(state).await {
        let picked_path = state.config.runner_exe_path_for_slot(picked_id);

        // Drift check after pick — observability only, does NOT change which slot wins.
        let slot_provenance: Vec<(usize, SlotProvenanceKey)> = state
            .build_pool
            .slots
            .iter()
            .map(|s| {
                let key: SlotProvenanceKey = match read_slot_provenance(&s.target_dir) {
                    Some(p) => (p.sha, Some(p.source)),
                    None => (None, None),
                };
                (s.id, key)
            })
            .collect();
        let picked = slot_provenance
            .iter()
            .find(|(id, _)| *id == picked_id)
            .map(|(_, k)| k.clone())
            .unwrap_or((None, None));
        if let Some(drift) = detect_slot_sha_drift(picked_id, &picked, &slot_provenance) {
            let msg = format_drift_warning(&drift);
            warn!("{}", msg);
            state
                .logs
                .emit(LogSource::Supervisor, LogLevel::Warn, msg)
                .await;
        }

        // Adjacent observability: a stale exe at `target/debug/` (operator ran
        // `cargo build` from the workspace root instead of into a slot). Same
        // shape as the cross-slot drift check — log + SSE; resolution unchanged.
        if let Some(staleness) = compute_target_debug_staleness_for_state(state) {
            let msg = format_target_debug_warning(&staleness);
            warn!("{}", msg);
            state
                .logs
                .emit(LogSource::Supervisor, LogLevel::Warn, msg)
                .await;
        }

        // ── "A rebuild must take the latest code." ──────────────────────
        //
        // The slot pool is the supervisor's own artifact store, but it is NOT
        // the only place a runner exe gets built: `dev-start.ps1` compiles the
        // runner straight into `target/debug/` on every start. Preference 3
        // means that artifact is used only when NO slot exists, so a fresh
        // local build was silently discarded in favour of an arbitrarily old
        // slot — the operator rebuilt, was told "Runner binary rebuilt", and
        // ran day-old code anyway.
        //
        // When the local build is NEWER than the slot we picked, prefer it —
        // but only when it can prove what it is (see
        // [`local_build_is_adoptable`]). An unidentifiable artifact is warned
        // about and NOT run: serving a stale-but-known slot beats launching an
        // unknown binary, and the operator is told plainly that their build is
        // not the one running.
        //
        // An explicit LKG request never reaches here — `source_exe_override`
        // short-circuits resolution upstream — so "unless the operator asks for
        // the LKG binary" holds by construction.
        if let Some(adoption) = evaluate_local_build_adoption(
            &state.config,
            RunnerBuildProfile::Dev,
            picked_id,
            &picked_path,
        ) {
            let adopt = adoption.adopted;
            let msg = adoption.message();
            // Adoption is the HEALTHY outcome this fix exists to produce — the
            // operator built, and the operator's build is running. Logging that
            // at WARN on every resolution would train the reader to skim past
            // the line that matters: the REFUSED case, where their build is
            // silently not running.
            if adopt {
                info!("{}", msg);
                state
                    .logs
                    .emit(LogSource::Supervisor, LogLevel::Info, msg)
                    .await;
            } else {
                warn!("{}", msg);
                state
                    .logs
                    .emit(LogSource::Supervisor, LogLevel::Warn, msg)
                    .await;
            }
            if adopt {
                // `AdoptedLocalBuild`, NOT `CargoTargetDir`: same path, opposite
                // condition. `CargoTargetDir` means resolution fell THROUGH to
                // the artifact nobody maintains, and that is what the
                // `LEGACY_EXE_FALLBACK` dev-state names — reporting it here
                // flags every healthy adoption as the 2026-06-07 white-screen
                // incident state.
                return Ok(ResolvedRunnerExe {
                    mtime: Some(adoption.finding.legacy_mtime),
                    path: adoption.finding.legacy_path,
                    origin: ExeOrigin::AdoptedLocalBuild(adoption.target_dir_source),
                    provenance: adoption.provenance,
                    unverified_warning: None,
                    profile: RunnerBuildProfile::Dev,
                    profile_fallback: None,
                });
            }
        }

        let provenance = state
            .build_pool
            .slots
            .iter()
            .find(|s| s.id == picked_id)
            .and_then(|s| read_slot_provenance(&s.target_dir));
        return Ok(ResolvedRunnerExe {
            mtime: file_mtime(&picked_path),
            path: picked_path,
            origin: ExeOrigin::Slot(picked_id),
            provenance,
            unverified_warning: None,
            profile: RunnerBuildProfile::Dev,
            profile_fallback: None,
        });
    }

    // Preference 3: the non-pool cargo target dir, resolved through cargo's own
    // precedence ladder. No slot id — callers that gate on provenance treat
    // this as the most-unknown artifact there is.
    let candidates = state.config.runner_exe_candidates(RunnerBuildProfile::Dev);
    if let Some((src, path)) = candidates.iter().find(|(_, p)| p.exists()) {
        return Ok(ResolvedRunnerExe {
            mtime: file_mtime(path),
            provenance: read_provenance_beside_exe(path),
            path: path.clone(),
            origin: ExeOrigin::CargoTargetDir(*src),
            unverified_warning: None,
            profile: RunnerBuildProfile::Dev,
            profile_fallback: None,
        });
    }

    // Name every candidate that was tried, with the precedence level that
    // produced it: "not found at <one path>" was actively misleading once the
    // ladder had more than one rung.
    let tried = candidates
        .iter()
        .map(|(src, p)| format!("{} ({})", p.display(), src.label()))
        .collect::<Vec<_>>()
        .join("; ");
    Err(SupervisorError::Process(format!(
        "Runner exe not found in any build slot, nor at any cargo target-dir candidate: {tried}. \
         Run a build first."
    )))
}

/// mtime of a path, `None` when it can't be stat'd. Best-effort by design —
/// an unreadable mtime is reported as unknown, never as fresh.
pub(crate) fn file_mtime(p: &std::path::Path) -> Option<std::time::SystemTime> {
    std::fs::metadata(p).and_then(|m| m.modified()).ok()
}

// =============================================================================
// Startup Cleanup
// =============================================================================

/// Kill any orphaned temp runner processes AND remove stale registry entries
/// from previous supervisor sessions.
/// Only cleans up temp runner ports — user runners are never touched.
pub async fn cleanup_orphaned_runners(state: &SharedState) {
    let runners = state.get_all_runners().await;

    // Collect temp runner ports (to kill processes) and stale IDs (to remove from registry).
    let mut ports: Vec<u16> = Vec::new();
    let mut stale_ids: Vec<String> = Vec::new();
    for r in &runners {
        if is_temp_runner(&r.config.id) {
            ports.push(r.config.port);
            // On startup, ALL pre-existing test runners are stale — they're
            // leftovers from a previous supervisor session.  Remove them from
            // the registry after killing their processes.
            stale_ids.push(r.config.id.clone());
        } else {
            // Mark non-temp runners as running if the HTTP /health endpoint
            // responds, so the supervisor tracks their health without managing
            // them. We probe HTTP rather than just TCP here because a stale
            // socket left behind by a just-killed runner can make the TCP
            // check return true for several seconds — that false positive
            // used to leave the primary stuck as `running=true, pid=null`
            // and prevented manual restart from being triggered on boot.
            if crate::process::port::is_runner_responding(r.config.port).await {
                info!(
                    "Runner '{}' (port {}) already running — tracking health only",
                    r.config.name, r.config.port
                );
                let mut runner = r.runner.write().await;
                runner.running = true;
            } else if crate::process::port::is_port_listening(r.config.port) {
                warn!(
                    "Runner '{}' port {} has a live socket but /health is not responding — \
                     treating as offline (process may be wedged mid-startup or mid-teardown)",
                    r.config.name, r.config.port
                );
            }
        }
    }

    let mut killed_any = false;
    for &port in &ports {
        if let Ok(true) = crate::process::proc_kill::kill_by_port(port).await {
            info!("Killed orphaned temp runner on port {}", port);
            killed_any = true;
        }
    }

    // Remove stale test runner entries from the in-memory registry.
    if !stale_ids.is_empty() {
        let mut runners_map = state.runners.write().await;
        for id in &stale_ids {
            runners_map.remove(id);
        }
        info!(
            "Purged {} stale test runner entries from registry on startup",
            stale_ids.len()
        );
    }

    if killed_any {
        tokio::time::sleep(Duration::from_secs(1)).await;
        state
            .logs
            .emit(
                LogSource::Supervisor,
                LogLevel::Info,
                "Cleaned up orphaned temp runner processes",
            )
            .await;
    }
}

// =============================================================================
// Periodic Stale Test Runner Reaper
// =============================================================================

/// The early-log paths of every registered runner's live spawns, the snapshot
/// the early-log prune skips: each spawn in a runner's ring whose exit the
/// exit monitor has not stamped, and the runner's current early log while its
/// process reads as running. Read under each runner's short-lived ring and
/// state read locks, one at a time, never under its lifecycle lock.
///
/// A spawn whose exit the exit monitor never stamps reads as live for as long
/// as its entry stays in the ring, so its early log is kept until the ring
/// evicts that entry ([`crate::state::SPAWN_RING_CAPACITY`] spawns later) or
/// the runner is removed from the registry.
pub(crate) async fn live_early_log_paths(
    state: &SharedState,
) -> std::collections::HashSet<std::path::PathBuf> {
    let mut live = std::collections::HashSet::new();
    for managed in state.get_all_runners().await {
        live.extend(
            managed
                .recent_spawns
                .read()
                .await
                .spawned_between(
                    chrono::DateTime::<chrono::Utc>::MIN_UTC,
                    chrono::DateTime::<chrono::Utc>::MAX_UTC,
                )
                .into_iter()
                .filter(|spawn| spawn.exited_at.is_none())
                .filter_map(|spawn| spawn.early_log_path),
        );
        let running = managed.runner.read().await.running;
        if running {
            if let Some(path) = managed.early_log_path.read().await.clone() {
                live.insert(path);
            }
        }
    }
    live
}

/// One pass of the sweep's early-log prune over `dir`: each file not written
/// for `early_log::EARLY_LOG_RETENTION` is removed, except a live spawn's (a
/// runner alive but silent that long). The live paths are snapshotted first;
/// the prune itself is an age prune of the directory listing, off the async
/// worker, under no lifecycle lock. Returns how many files it removed.
async fn prune_early_logs(state: &SharedState, dir: std::path::PathBuf) -> usize {
    let live = live_early_log_paths(state).await;
    tokio::task::spawn_blocking(move || {
        crate::process::early_log::prune_stale_early_logs(&dir, std::time::SystemTime::now(), &live)
    })
    .await
    .unwrap_or_else(|e| {
        warn!("reaper: the early-log prune task did not finish: {e}");
        0
    })
}

/// Background task that periodically detects and removes stopped/crashed test
/// runners from the in-memory registry. Runs every 5 minutes.
///
/// A test runner is considered stale if:
///   - Its `running` flag is false, OR
///   - Its `running` flag is true but nothing is listening on its port (crash),
///     OR
///   - It is a `RunnerKind::Temp` that has outlived
///     [`crate::config::temp_runner_max_age`] — the only rule here that reaps a
///     **healthy** runner.
///
/// **This is the sweeper that owns the max-age bound, and it owns it alone.**
/// There are two independent stale-temp sweeps, both spawned from `main.rs`:
/// this one, and `main::reap_stale_test_runners` →
/// `routes::runners::purge_stale_test_runners_core`. The bound lives here for
/// two reasons.
/// (1) **It is the only one that can act on it** — this loop is the sole holder
/// of `ManagedRunner::created_at` (the core has no time input at all), and it
/// is the one with the full kill ladder (tree-kill by pid → kill by port →
/// confirm the port freed) that terminating a live process needs; the core's
/// Windows-only best-effort `kill_by_port` runs only after it has already
/// decided the process is dead. (2) **The core must stay liveness-only**,
/// because it also backs the operator-facing `POST /runners/purge-stale`, whose
/// contract is "remove runners whose processes are no longer alive" — reaping a
/// healthy runner from under an operator who asked to tidy up dead records
/// would be a surprise. So the two loops do not disagree: the core's
/// `port_alive => continue` remains the whole truth for the core, and the
/// max-age exception exists in exactly one place.
///
/// **Active-build grace:** a placeholder with `running=false` is the normal
/// pre-spawn state while `spawn-test --rebuild` runs `npm run build` +
/// `cargo build`. Cold cargo builds can exceed 10-15 min on a fresh checkout,
/// far longer than the prior 2-minute grace period. Reaping a placeholder
/// mid-build leaves the build orphaned (cancelled when its associated
/// placeholder vanishes) and the user with no runner. We now additionally
/// skip reaping when any build slot is currently busy — the assumption being
/// that an active build is overwhelmingly likely to be feeding a recent
/// placeholder.
pub async fn reap_stale_test_runners(state: SharedState) {
    const INTERVAL: Duration = Duration::from_secs(5 * 60);
    // Wait a bit on startup to let normal init complete
    tokio::time::sleep(Duration::from_secs(30)).await;

    // One reconcile pass NOW, before the first 5-minute wait: temp runners a
    // crashed predecessor left behind (a SIGKILL, or a fallback launch with no
    // systemd unit to reap them) are then freed ~30 s after startup instead of
    // ~5.5 min. Fail-closed exactly like every later pass — it kills only a
    // listener the durable ledger proves this supervisor lineage spawned.
    // Plan 2026-11-04-linux-dev-supervisor-dies-with-its-launcher-and-orphans-
    // its-temp-runners, Phase 1.
    reconcile_orphaned_temp_runners(&state).await;

    // Resolved once — the accessor memoizes anyway, and reading it here means
    // the setting is reported at startup rather than only when it first bites.
    let max_age_bound = crate::config::temp_runner_max_age();
    match max_age_bound {
        Some(max) => info!(
            "Stale-temp-runner sweep armed with a {}s max-age bound (RunnerKind::Temp only; \
             primary/named/external are exempt). Override with \
             QONTINUI_SUPERVISOR_TEMP_RUNNER_MAX_AGE_SECS, 0 to disable.",
            max.as_secs()
        ),
        None => info!(
            "Stale-temp-runner sweep running with the max-age bound DISABLED \
             (QONTINUI_SUPERVISOR_TEMP_RUNNER_MAX_AGE_SECS=0) — a healthy temp runner will \
             never be reaped for age."
        ),
    }

    loop {
        tokio::time::sleep(INTERVAL).await;

        // Sample build-pool state once per sweep. Cheap (per-slot RwLock try_read).
        let any_build_active = state
            .build_pool
            .slots
            .iter()
            .any(|s| s.busy.try_read().map(|g| g.is_some()).unwrap_or(true));

        // Early logs outlive their runner's stop (the stop route keeps them, so
        // an attribution window still open over that spawn can read them), and
        // this sweep is what bounds them.
        let pruned =
            prune_early_logs(&state, crate::process::early_log::early_log_dir_path()).await;
        if pruned > 0 {
            debug!("reaper: pruned {pruned} early-log file(s) past their retention");
        }

        let runners = state.get_all_runners().await;
        let mut reaped = 0u32;

        for managed in &runners {
            if !is_temp_runner(&managed.config.id) {
                continue;
            }
            // Skip runners created less than 2 minutes ago — they may still
            // be in the build+start pipeline (spawn_test inserts a placeholder
            // with running=false before the build completes).
            if managed.created_at.elapsed() < Duration::from_secs(120) {
                continue;
            }
            // One runner's starts, stops and this sweep are ordered by its
            // lifecycle lock, held from here through the removal below. The
            // sweep never waits for it: a runner a start or a stop holds is
            // left for the next sweep.
            let Some(_lifecycle) = try_lock_registered(&state, managed).await else {
                debug!(
                    "reaper: skipping temp runner '{}' — a start or a stop holds it, or it \
                     is gone",
                    managed.config.id
                );
                continue;
            };
            // Max-age bound. Measured from when the runner actually STARTED,
            // not from when `spawn-test` reserved its placeholder — see
            // `resolve_temp_runner_age`. A cold `spawn-test {rebuild:true}`
            // spends 40-50 min building before the child ever runs, and
            // charging that to the runner's lifetime would reap it moments
            // after it finally came up.
            let (age, age_basis) = {
                let started_at = managed.runner.read().await.started_at;
                resolve_temp_runner_age(
                    started_at,
                    chrono::Utc::now(),
                    managed.created_at.elapsed(),
                )
            };
            // Second gate is DEFENSIVE, not a different predicate: the loop
            // already filtered on `is_temp_runner(&config.id)` (the id prefix)
            // above, and this re-asks the same question of the typed
            // `RunnerKind`. Two independent spellings must both say "temp"
            // before anything healthy is killed.
            let over_max_age =
                exceeds_temp_runner_max_age(&managed.config.kind(), age, max_age_bound);

            let is_running = {
                let runner = managed.runner.read().await;
                runner.running
            };
            // Active-build grace: a pre-running placeholder (`running=false`)
            // while ANY build slot is busy is almost certainly the spawn-test
            // request that triggered that build. Don't reap it — wait for the
            // build to finish so the handler can promote it to running=true.
            // Runners that say `running=true` get the post-crash sweep below
            // regardless of pool state.
            if !is_running && any_build_active {
                continue;
            }
            // Startup-window grace — the ONE place this sweep decides it, read
            // once per runner. A runner a spawn handler still owns, or one
            // started moments ago, whose port is not listening YET is starting,
            // not crashed; and a `running=false` placeholder carrying the
            // spawn-in-flight marker is in the post-build / pre-start window
            // (build slot released, exe still being copied). A runner that IS
            // listening falls through to the max-age logic unchanged.
            if skip_for_startup_window(managed, is_running).await {
                debug!(
                    "reaper: skipping temp runner '{}' (port {}) — inside its startup window \
                     (running={}: a not-yet-started placeholder, or started with its port not \
                     listening yet)",
                    managed.config.id, managed.config.port, is_running
                );
                continue;
            }
            // True only on the max-age arm — i.e. the one path that reaches the
            // kill ladder with a runner we just observed LISTENING. It makes the
            // ladder's terminal "port still busy → drop the record anyway" rule
            // conditional; see there.
            let mut age_kill = false;

            if is_running {
                let port_alive = crate::process::port::is_port_listening(managed.config.port);
                if port_alive && !over_max_age {
                    continue; // genuinely alive, and inside its lifetime bound
                }
                if port_alive {
                    // A HEALTHY temp runner is about to be killed for age. This
                    // is the only place the sweep does that, so say so loudly
                    // and completely BEFORE acting — with the runner's identity,
                    // its measured age (and which clock measured it), the bound
                    // it broke, and the knob that changes or disables the bound.
                    // An operator who finds a temp runner gone must be able to
                    // learn why from the log alone.
                    age_kill = true;
                    let owner = managed.requester_id.read().await.clone();
                    let msg = format!(
                        "Reaping temp runner '{}' (id {}, port {}, requester {:?}) — it has \
                         been alive {}s ({}), past the {}s max-age bound. Raise or disable the \
                         bound with QONTINUI_SUPERVISOR_TEMP_RUNNER_MAX_AGE_SECS \
                         (0 = never reap for age). Only RunnerKind::Temp is ever age-bounded; \
                         primary/named/external runners are exempt, and `protected: true` does \
                         NOT exempt a temp runner (every temp is created protected, so honouring \
                         it here would make the bound inert).",
                        managed.config.name,
                        managed.config.id,
                        managed.config.port,
                        owner,
                        age.as_secs(),
                        age_basis,
                        max_age_bound.map(|d| d.as_secs()).unwrap_or(0),
                    );
                    warn!("{}", msg);
                    state
                        .logs
                        .emit(LogSource::Supervisor, LogLevel::Warn, msg)
                        .await;

                    // Latch the stop INTENT before the kill ladder, exactly as
                    // `stop_runner_by_id` does. This is a supervisor-spawned
                    // child with a live `Child` handle, so `start_managed_runner`
                    // has a `monitor_runner_process_exit` watching it; without
                    // the flag the age-kill exit reaches `decide_crash_restart`
                    // as `stop_requested = false, clean_exit = false` — a
                    // textbook crash — and a runner
                    // armed via `POST /runners/{id}/watchdog {"enabled": true}`
                    // gets auto-restarted for a death the supervisor itself
                    // caused.
                    //
                    // The dangerous case is not the noisy one: on the
                    // `age_kill => continue` path below we deliberately KEEP the
                    // record, so a process that dies just after the 5s
                    // `wait_for_port_free` window would be restarted into that
                    // surviving record — and `start_managed_runner` sets
                    // `started_at = Some(now)`, resetting the measured age to
                    // zero. The over-age temp would become unreapable in
                    // perpetuity: kill → resurrect → age resets → the next sweep
                    // measures a young runner.
                    //
                    // No unwind is needed on the `continue` path: the flag's
                    // lifecycle is "latched on stop request, cleared on the next
                    // start", so a retry simply re-latches (keeping the first
                    // request's time) and a legitimate operator restart clears
                    // it. The flag makes the exit monitor stamp this spawn's
                    // exit as requested.
                    managed
                        .runner
                        .write()
                        .await
                        .latch_stop_request(chrono::Utc::now());
                } else {
                    // Port free but state says running — crashed
                    let mut runner = managed.runner.write().await;
                    runner.running = false;
                    runner.pid = None;
                }
            }

            let id = managed.config.id.clone();
            let name = managed.config.name.clone();
            let port = managed.config.port;
            let pid = {
                let runner = managed.runner.read().await;
                runner.pid
            };

            // ── Terminate the owned process ATOMICALLY with record removal. ──
            // This used to be a Windows-only `kill_by_port`, so on macOS/Linux
            // the reaper dropped the registry record while the OS process
            // stayed alive — the orphan leak (D7): `POST /stop` then 404'd
            // while the runner kept serving its port. We now (1) tree-kill the
            // tracked PID (reaps the runner's child panes/helpers too),
            // (2) backstop with kill-by-port for a re-parented orphan whose PID
            // we lost, and (3) confirm the port is free before we forget the
            // record. All three go through the cross-platform `proc_kill`
            // facade, so every platform gets a real kill.
            if let Some(pid) = pid {
                let _ = crate::process::proc_kill::kill_by_pid_tree(pid).await;
            }
            // `Err` is UNKNOWN, not "port idle" — say so rather than
            // swallowing it (contract on `proc_kill::find_pid_on_port`).
            if let Err(e) = crate::process::proc_kill::kill_by_port(port).await {
                warn!(
                    "Stale-test-runner reap: listener probe on port {} could not answer \
                     ({}) — nothing was killed by port",
                    port, e
                );
            }
            // Confirm the process actually released the port.
            if !crate::process::port::wait_for_port_free(port, 5).await {
                if age_kill {
                    // The max-age arm is the ONLY path that reaches here with a
                    // runner we just watched LISTENING. Forgetting it now would
                    // delete its WebView2 profile, `instance-<name>` tree and
                    // instance config dir out from under a live process, and
                    // leave that process serving the port untracked. The port
                    // allocator in `routes::runners::spawn_test` is
                    // registry-only (it derives `used_ports` from
                    // `runners.values()` and never probes the socket), so the
                    // next spawn would reuse this port and `wait_for_healthy`
                    // would poll the ZOMBIE's `/health` — handing the caller a
                    // "healthy" runner id served by an untracked,
                    // config-dir-less process.
                    //
                    // We know it was alive, so retrying on the next sweep is
                    // both safe and correct: the runner is still registered,
                    // still owns its dirs, and is still over the bound.
                    warn!(
                        "reaper: temp runner '{}' (id {}, pid {:?}) survived the max-age kill — \
                         port {} is still in use after 5s. KEEPING the registry record and its \
                         on-disk dirs; retrying on the next sweep. Dropping it here would orphan \
                         a LIVE process onto a port the allocator would then hand to a new spawn.",
                        name, id, pid, port
                    );
                    continue;
                }
                // Dead-runner arms (running=false, or running=true with a dead
                // port): the process was already concluded dead, so log loudly
                // but still drop the record — leaving it would re-trip the same
                // reap next cycle; the reconcile sweep will re-kill any survivor
                // by port. Bounded so a wedged process never stalls the loop.
                warn!(
                    "reaper: port {} still in use after killing stale test runner '{}' \
                     (pid {:?}); dropping record anyway — reconcile sweep will re-kill by port",
                    port, name, pid
                );
            }

            // Preserve the runner's logs in the stopped-runners cache before
            // dropping its ManagedRunner so post-mortem debugging still works
            // via `GET /runners/{id}/logs?include_stopped=true`.
            let snapshot = crate::process::stopped_cache::snapshot_from_managed(
                &state.config.ambient_user_dirs,
                managed,
                None,
                crate::process::stopped_cache::StopReason::Reaped,
            )
            .await;
            {
                let mut cache = state.stopped_runners.write().await;
                crate::process::stopped_cache::insert_and_evict(&mut cache, snapshot);
            }

            {
                let mut runners_map = state.runners.write().await;
                runners_map.remove(&id);
            }

            // WebView2 profile, app-data trees, instance config dir.
            reap_runner_instance_state(&state.config.ambient_user_dirs, &id, &name).await;
            // The per-runner exe-copy directory (S-2): the other three
            // removal sites already call this; the periodic max-age sweep
            // did not, so a temp runner reaped for age (rather than stopped
            // or purged) leaked its whole `runners/<pool-name>/` directory
            // (runner exe + shim + git-credential) forever.
            remove_runner_exe_copy(&state.config, &managed.config);

            info!(
                "reaper: removed stale test runner '{}' (port {})",
                name, port
            );
            reaped += 1;
        }

        if reaped > 0 {
            state
                .logs
                .emit(
                    LogSource::Supervisor,
                    LogLevel::Info,
                    format!("Reaper: purged {} stale test runner(s)", reaped),
                )
                .await;
        }

        // Reconcile sweep: catch ALREADY-orphaned temp-runner processes whose
        // registry record is gone (e.g. reaped by an older binary that didn't
        // kill the process, or a stop that 404'd while the process survived).
        // This is the safety net for the D7 orphan leak — even if a record was
        // dropped without a kill, the next sweep frees the port.
        reconcile_orphaned_temp_runners(&state).await;
    }
}

/// Temp-runner port range (mirrors the `9877..=9899` allocation in
/// `routes::runners`). Kept here so the reconcile sweep scans exactly the
/// ports the spawner hands out — never the primary (9876) or supervisor
/// (9875) ports.
const TEMP_RUNNER_PORT_RANGE: std::ops::RangeInclusive<u16> = 9877..=9899;

/// Reconcile sweep: kill orphaned `qontinui-runner` processes that are
/// LISTENING on a temp-runner port (9877-9899) but have NO matching record in
/// the registry. Frees ports leaked by a record-removed-but-process-alive
/// event (the D7 bug, or a record dropped by a prior supervisor binary).
///
/// Safety: only kills a PID that (a) is listening on a temp-range port, (b) is
/// NOT claimed by any registered runner, (c) is confirmed to be a
/// `qontinui-runner` image via [`proc_kill::is_qontinui_runner_pid`], AND
/// (d) **this supervisor lineage actually spawned it**, per the durable
/// [`crate::process::temp_runner_ledger`]. The primary (9876) is outside the
/// swept range and can never be hit.
///
/// Condition (d) is the one plan
/// `2026-08-19-session-info-dropdown-mount-gaps-remediation` D3 added, and it
/// is not a refinement of (b) — it replaces the question. (a)+(b)+(c) are all
/// satisfied **by construction** by a hand-launched runner, so for as long as
/// they were the whole test this sweep silently reaped runners it had never
/// owned, on a five-minute timer, logging only a count. The ledger is on disk
/// precisely so (d) survives the supervisor restart that (b) exists to
/// tolerate: a temp runner this supervisor spawned is still recognised as ours
/// after its registry record is gone, which is the D7 case the net is for.
async fn reconcile_orphaned_temp_runners(state: &SharedState) {
    // Ports currently claimed by a registered runner — never sweep these.
    let claimed_ports: std::collections::HashSet<u16> = state
        .get_all_runners()
        .await
        .iter()
        .map(|r| r.config.port)
        .collect();

    // Read the spawn ledger ONCE per sweep, not once per port: it is the same
    // answer for all 23 ports and re-reading it 23 times would let it change
    // mid-sweep, so two ports could be judged against two different ledgers.
    let spawned = crate::process::temp_runner_ledger::load(&state.config.ambient_user_dirs);

    let mut freed = 0u32;
    // Defect 2 of the same plan: the operator-visible log used to carry the
    // COUNT and nothing else, while the victim's PID and port went only to
    // `tracing::warn!`. An operator watching a runner vanish saw
    // "killed 1 orphaned temp-runner process(es)" and had no way to learn
    // whether it was theirs. That is the single line whose absence cost a day.
    let mut victims: Vec<String> = Vec::new();
    let mut spared: Vec<String> = Vec::new();
    for port in TEMP_RUNNER_PORT_RANGE {
        if claimed_ports.contains(&port) {
            continue;
        }
        if !crate::process::port::is_port_listening(port) {
            continue;
        }
        // Something is on an unclaimed temp port. Confirm it's a runner of
        // ours before killing. A probe that could not RUN is UNKNOWN — skip,
        // never kill blind (the sweep re-runs next cycle).
        let pid = match crate::process::proc_kill::find_pid_on_port(port).await {
            Ok(Some(pid)) => pid,
            Ok(None) => continue,
            Err(e) => {
                debug!(
                    "reconcile sweep: listener probe on port {} could not answer ({}); \
                     leaving it alone this pass",
                    port, e
                );
                continue;
            }
        };
        if !crate::process::proc_kill::is_qontinui_runner_pid(pid) {
            debug!(
                "reconcile sweep: port {} held by non-runner PID {}; leaving alone",
                port, pid
            );
            continue;
        }

        // (d) — did WE spawn it? Everything unproven resolves to "leave it".
        let verdict = crate::process::temp_runner_ledger::classify_listener(
            pid,
            port,
            crate::process::temp_runner_ledger::process_start_time_secs(pid),
            &spawned,
        );
        if !verdict.is_kill() {
            warn!(
                "reconcile sweep: NOT killing qontinui-runner PID {} on temp port {} — {}",
                pid,
                port,
                verdict.reason()
            );
            spared.push(format!("pid {pid} on port {port} ({})", verdict.reason()));
            continue;
        }

        // Re-check the registry immediately before the kill. `claimed_ports`
        // was snapshotted at the top of a walk over 23 ports with slow probes;
        // a spawn that registered this port after the snapshot and has since
        // bound it is NOT an orphan.
        if state
            .get_all_runners()
            .await
            .iter()
            .any(|r| r.config.port == port)
        {
            warn!(
                "reconcile sweep: NOT killing qontinui-runner PID {} on temp port {} — a \
                 runner registered this port after the sweep's snapshot",
                pid, port
            );
            spared.push(format!(
                "pid {pid} on port {port} (registered after the sweep snapshot)"
            ));
            continue;
        }

        warn!(
            "reconcile sweep: killing orphaned qontinui-runner PID {} on unclaimed \
             temp port {} — {}",
            pid,
            port,
            verdict.reason()
        );
        let _ = crate::process::proc_kill::kill_by_pid_tree(pid).await;
        let _ = crate::process::proc_kill::kill_by_port(port).await;
        crate::process::temp_runner_ledger::forget_port(&state.config.ambient_user_dirs, port);
        if crate::process::port::wait_for_port_free(port, 5).await {
            freed += 1;
            victims.push(format!("pid {pid} on port {port}"));
        } else {
            warn!(
                "reconcile sweep: port {} still in use after killing orphan PID {}",
                port, pid
            );
            victims.push(format!(
                "pid {pid} on port {port} (port still in use after the kill)"
            ));
        }
    }

    if !victims.is_empty() {
        state
            .logs
            .emit(
                LogSource::Supervisor,
                LogLevel::Info,
                format!(
                    "Reconcile sweep: killed {} orphaned temp-runner process(es), freeing {} \
                     port(s) — {}",
                    victims.len(),
                    freed,
                    victims.join("; ")
                ),
            )
            .await;
    }

    // A spared listener is reported too. Silence here would recreate the
    // original defect in mirror image: a runner that keeps its port for
    // reasons the operator cannot see.
    if !spared.is_empty() {
        state
            .logs
            .emit(
                LogSource::Supervisor,
                LogLevel::Info,
                format!(
                    "Reconcile sweep: left {} temp-port listener(s) alone — not a proven \
                     orphan of this supervisor (reason per listener) — {}",
                    spared.len(),
                    spared.join("; ")
                ),
            )
            .await;
    }
}

// =============================================================================
// Per-Runner Process Management (multi-runner)
// =============================================================================

// Per-runner env forwarders moved to `process::env_forwarders`. See
// [`crate::process::env_forwarders::EnvForwarder`] and
// [`crate::process::env_forwarders::default_env_forwarders`]. Every spawned
// runner runs the same registered list once in `start_exe_mode_for_runner`,
// replacing the previous five hand-written `forward_*_env` functions and
// the duplicated cfg(windows) / cfg(not(windows)) call-site chains.

/// The requester the `--auto-start` boot start's trial is minted under.
pub const BOOT_START_INITIATOR: &str = "boot_start";

/// The `--auto-start` / `--watchdog` boot start of `runner_id`: a `spawn`
/// dev-action trial with requester [`BOOT_START_INITIATOR`], through
/// [`start_as_spawn_trial`].
///
/// An id naming no registered runner fails before anything is minted: there is
/// no lifecycle act to measure, as on `POST /runners/{id}/start`.
pub async fn boot_start_runner(
    state: &SharedState,
    runner_id: &str,
) -> Result<(), SupervisorError> {
    let managed = state
        .get_runner(runner_id)
        .await
        .ok_or_else(|| SupervisorError::RunnerNotFound(runner_id.to_string()))?;
    start_as_spawn_trial(
        state,
        &managed,
        format!("boot_start;runner={runner_id}"),
        BOOT_START_INITIATOR,
        "the boot auto-start task",
        StartAs::Boot,
    )
    .await
}

/// Whether the registry still holds this very entry under its id. A caller
/// that waited for the entry's lifecycle lock asks before acting on it: the
/// holder may have been a `test-*` stop, which removes the entry and whose port
/// a later spawn may have taken.
pub(crate) async fn is_registered(state: &SharedState, managed: &Arc<ManagedRunner>) -> bool {
    state
        .get_runner(&managed.config.id)
        .await
        .is_some_and(|current| Arc::ptr_eq(&current, managed))
}

/// The lifecycle lock for a caller that removes a runner and must not wait for
/// it, as the sweeps and `DELETE /runners/{id}` must not. `None` when a start or
/// a stop holds it, or when the registry no longer holds this entry: such a
/// caller often works from a snapshot, so a later spawn may hold its port by now.
pub(crate) async fn try_lock_registered<'a>(
    state: &SharedState,
    managed: &'a Arc<ManagedRunner>,
) -> Option<tokio::sync::MutexGuard<'a, ()>> {
    let guard = managed.lifecycle.try_lock().ok()?;
    is_registered(state, managed).await.then_some(guard)
}

/// What a start must still find once it holds the runner's lifecycle lock. It
/// may have waited there behind a stop or a teardown, so what its caller decided
/// before the wait can be out of date, and only the caller knows what it asked.
#[derive(Clone, Copy, Debug)]
pub enum StartAs {
    /// Proceed only while the registry still holds this entry. A start queued
    /// behind a `test-*` teardown must not spawn into the root it reaped.
    Registered,
    /// As [`Self::Registered`], for the `--auto-start` boot start: nobody is
    /// present, so an optimized primary with no artifact of its own may fall
    /// back to a dev one ([`StartIntent::Unattended`]).
    Boot,
    /// The start half of a restart. `removed_by_its_stop` is whether that
    /// restart's own stop took the entry out of the registry, as a `test-*`
    /// runner's does: this start puts such an entry back. Otherwise it proceeds
    /// only while the registry still holds the entry, since anything else that
    /// removed it, a `DELETE` during a long rebuild, meant the runner to be gone.
    Restart { removed_by_its_stop: bool },
    /// The crash watchdog answering the exit of the spawn recorded at
    /// `exited_spawned_at`. Proceed only while the registry still holds this
    /// entry, that is still the runner's spawn and no stop has latched.
    AfterCrash {
        exited_spawned_at: chrono::DateTime<chrono::Utc>,
    },
}

/// Which exe a start launches, decided before it takes the runner's lifecycle
/// lock.
#[derive(Clone, Debug)]
enum StartExe {
    /// Nothing decided: the runner's `source_exe_override`, else resolution.
    Resolve,
    /// Exactly this exe (a restart's LKG pin). A missing file fails the start.
    Pinned(std::path::PathBuf),
    /// What [`crate::process::primary_start::prepare_primary_start`] chose for
    /// an optimized primary, its profile and any fallback reason included.
    Prepared(ResolvedRunnerExe),
}

/// Decide what an optimized primary starts from, BEFORE its lifecycle lock is
/// taken (and, for a restart, before anything is stopped): this can run a whole
/// cold build, which must not hold up a stop. `None` when there is nothing to
/// prepare: any other runner, a `dev` primary, or one pinned by
/// `source_exe_override`.
///
/// Every `Err` comes after a build was attempted
/// ([`crate::process::primary_start::prepare_optimized_primary`]).
async fn prepare_start_of(
    state: &SharedState,
    managed: &ManagedRunner,
    intent: StartIntent,
) -> Result<Option<crate::process::primary_start::PreparedPrimary>, SupervisorError> {
    let profile = state.config.runner_profile(&managed.config);
    if profile == RunnerBuildProfile::Dev || managed.source_exe_override.read().await.is_some() {
        return Ok(None);
    }
    crate::process::primary_start::prepare_primary_start(state, profile, intent)
        .await
        .map(Some)
}

/// The [`StartExe`] of a start that is not a restart's. A start that will be
/// refused anyway (the runner is up, a live runner holds its port, a stop
/// outranks a crash restart, or the supervisor is shutting down) prepares
/// nothing, so it never builds first; the locked start makes the refusal. One whose build ran yields to a stop
/// asked meanwhile, as a primary rebuild does ([`StopsSince`]).
async fn exe_for_start(
    state: &SharedState,
    managed: &ManagedRunner,
    start_as: StartAs,
) -> Result<StartExe, SupervisorError> {
    let intent = match start_as {
        StartAs::Registered => StartIntent::Operator,
        StartAs::Boot | StartAs::AfterCrash { .. } => StartIntent::Unattended,
        // `restart_after_gate` prepared before its stop.
        StartAs::Restart { .. } => return Ok(StartExe::Resolve),
    };
    if state.config.runner_profile(&managed.config) == RunnerBuildProfile::Dev {
        return Ok(StartExe::Resolve);
    }
    let since = {
        let runner = managed.runner.read().await;
        let spawns = managed.recent_spawns.read().await;
        let crash_restart = matches!(start_as, StartAs::AfterCrash { .. });
        if runner.running
            || newest_spawn_is_up(runner.started_at, &spawns)
            || (crash_restart && runner.stop_requested)
            || refuses_start_at_shutdown(state, &managed.config.kind(), crash_restart)
        {
            return Ok(StartExe::Resolve);
        }
        StopsSince::of(&runner)
    };
    refuse_if_port_held_by_live_runner(managed.config.port).await?;
    let Some(prepared) = prepare_start_of(state, managed, intent).await? else {
        return Ok(StartExe::Resolve);
    };
    if prepared.built && since.abandons(&*managed.runner.read().await).is_err() {
        return Err(SupervisorError::after_act(
            SupervisorError::StartSuperseded(format!(
                "runner '{}' was asked to stop while its {} artifact was being built",
                managed.config.id, prepared.resolved.profile
            )),
        ));
    }
    Ok(StartExe::Prepared(prepared.resolved))
}

/// Start a runner given a direct `Arc<ManagedRunner>` reference.
///
/// Used by `spawn_test` / `spawn_named` to avoid a re-lookup race: the
/// registry insertion and the start must use the same ManagedRunner. What
/// happens when the id has gone from the registry by the time this start holds
/// the lifecycle lock is `start_as`'s to say.
///
/// `initiated_by` is the dev action this start belongs to, recorded on the
/// spawn's ring entry (`SpawnMarker::initiated_by`). Every production start
/// names one, which `no_production_start_goes_unminted` pins; `None` is for a
/// test driving a start with no trial.
///
/// Dropping this future while it waits for the lifecycle lock abandons the start,
/// and nothing has happened yet. Once it holds the lock the start runs to its end
/// on its own task. An HTTP handler's future is dropped when its client hangs up,
/// and a start dropped between its process's spawn and its exit monitor's would
/// leave a live process that nothing observes, on a registry entry nothing resets.
/// The task reads the shutdown latch under the lock exactly as an inline start
/// did, and again just before the spawn.
pub async fn start_managed_runner(
    state: &SharedState,
    managed: &Arc<ManagedRunner>,
    initiated_by: Option<uuid::Uuid>,
    start_as: StartAs,
) -> Result<(), SupervisorError> {
    let exe = exe_for_start(state, managed, start_as).await?;
    start_runner_from(state, managed, initiated_by, start_as, exe).await
}

/// [`start_managed_runner`] from an exe already decided. A restart calls it
/// directly, because it decides before its stop.
async fn start_runner_from(
    state: &SharedState,
    managed: &Arc<ManagedRunner>,
    initiated_by: Option<uuid::Uuid>,
    start_as: StartAs,
    exe: StartExe,
) -> Result<(), SupervisorError> {
    // Ordered against this runner's stops, the max-age sweep and the shutdown
    // sweep, from before the checks in `start_holding_the_lifecycle_lock` through
    // recording the spawn and spawning its exit monitor. A stop that arrives
    // mid-start latches after the spawn is recorded and targets it; a second
    // start finds that spawn. Before a restart's re-insert, because a restart that
    // re-inserted first could then wait behind a `test-*` stop that removes the
    // entry and reaps its dirs, and spawn a process absent from the registry. See
    // `ManagedRunner::lifecycle`.
    let lifecycle = managed.lifecycle.clone().lock_owned().await;

    let (state, managed) = (state.clone(), managed.clone());
    run_detached(async move {
        let _lifecycle = lifecycle;
        start_holding_the_lifecycle_lock(&state, &managed, initiated_by, start_as, exe).await
    })
    .await
}

/// Run `work` on its own task and wait for it, so that dropping the caller's future
/// (an HTTP client hanging up) cannot stop it partway. A panic in `work` is raised
/// again for a caller still waiting.
pub(crate) async fn run_detached<F, T>(work: F) -> Result<T, SupervisorError>
where
    F: std::future::Future<Output = Result<T, SupervisorError>> + Send + 'static,
    T: Send + 'static,
{
    match tokio::spawn(work).await {
        Ok(outcome) => outcome,
        Err(failure) if failure.is_panic() => std::panic::resume_unwind(failure.into_panic()),
        Err(failure) => Err(SupervisorError::Process(format!(
            "a detached lifecycle task was cancelled: {failure}"
        ))),
    }
}

/// Cleanup that must happen on every exit from a stretch an HTTP client can cancel.
/// Call [`Self::run_now`] on the normal path, which waits for it. If this is dropped
/// instead, by a cancelled future or a panic, the cleanup runs on its own task.
///
/// The dropped path can run a different future ([`Self::if_dropped_run`]), for a
/// cleanup that must wait out work the normal path knows has already ended.
pub(crate) struct CleanupIfDropped {
    cleanup: Option<futures::future::BoxFuture<'static, ()>>,
    /// Run instead of `cleanup` when this is dropped before [`Self::run_now`] began.
    if_dropped: Option<futures::future::BoxFuture<'static, ()>>,
}

impl CleanupIfDropped {
    pub(crate) fn new<F>(cleanup: F) -> Self
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        Self {
            cleanup: Some(Box::pin(cleanup)),
            if_dropped: None,
        }
    }

    /// Run `cleanup` instead when this is dropped before [`Self::run_now`] began. Once
    /// `run_now` has begun, a drop finishes `run_now`'s own cleanup instead.
    pub(crate) fn if_dropped_run<F>(mut self, cleanup: F) -> Self
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        self.if_dropped = Some(Box::pin(cleanup));
        self
    }

    /// Polled in place, so a caller cancelled during this await leaves the partly-run
    /// cleanup to `Drop`, which runs the rest of it.
    pub(crate) async fn run_now(mut self) {
        self.if_dropped = None;
        if let Some(cleanup) = self.cleanup.as_mut() {
            cleanup.await;
            self.cleanup = None;
        }
    }
}

impl Drop for CleanupIfDropped {
    fn drop(&mut self) {
        if let Some(cleanup) = self.if_dropped.take().or_else(|| self.cleanup.take()) {
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                runtime.spawn(cleanup);
            }
        }
    }
}

/// The body of [`start_managed_runner`], on the task that outlives its caller and
/// owns the lifecycle guard.
async fn start_holding_the_lifecycle_lock(
    state: &SharedState,
    managed: &Arc<ManagedRunner>,
    initiated_by: Option<uuid::Uuid>,
    start_as: StartAs,
    exe: StartExe,
) -> Result<(), SupervisorError> {
    // With the parallel build pool, a concurrent build on one slot does not
    // prevent us from starting a runner from a previously-built exe in
    // another slot (or the legacy target path). `resolve_source_exe` inside
    // `start_exe_mode_for_runner` returns an explicit error if no binary is
    // available anywhere. No coarse `build_in_progress` check here.

    let runner_id = managed.config.id.clone();

    // A supervisor that is shutting down starts no TEMP runner. Off Windows
    // nothing in the OS reaps a temp runner when this process exits, and the
    // shutdown sweep reads the registry once: a temp start that slipped in
    // after it (a `spawn-test` build finishing during the drain, or a
    // crash-watchdog restart of a swept runner) would be orphaned. Read under
    // the lifecycle lock, which the sweep waits for, and read AGAIN just
    // before the spawn (`start_exe_mode_for_runner`), so the slow steps in
    // between (the exe copy, the env forwarders) cannot carry a start past the
    // sweep. A user-owned runner survives the supervisor's exit on every
    // platform, so an operator's restart of one that straddles the shutdown
    // still starts. Off Windows a crash-watchdog restart of ANY kind does not:
    // nobody asked for it, a Linux start (probe, spawn, scope landing) can
    // outlast the drain deadline, and no later supervisor adopts what it would
    // leave behind. On Windows the next supervisor's orphan scan adopts a named
    // runner, so the watchdog's restart is left as it was. Both refusals are
    // read again just before the spawn.
    // Plan 2026-11-04-linux-dev-supervisor-dies-with-its-launcher-and-orphans-its-temp-runners.
    let crash_restart = matches!(start_as, StartAs::AfterCrash { .. });
    if refuses_start_at_shutdown(state, &managed.config.kind(), crash_restart) {
        return Err(SupervisorError::ShuttingDown(runner_id));
    }

    match start_as {
        StartAs::Registered | StartAs::Boot => {
            if !is_registered(state, managed).await {
                return Err(SupervisorError::RunnerNotFound(runner_id));
            }
        }
        // `entry` + `or_insert` rather than an unconditional insert preserves
        // any other Arc that replaced ours, which would itself indicate a bug.
        StartAs::Restart {
            removed_by_its_stop: true,
        } => {
            let mut runners = state.runners.write().await;
            runners
                .entry(runner_id.clone())
                .or_insert_with(|| managed.clone());
        }
        StartAs::Restart {
            removed_by_its_stop: false,
        } => {
            if !is_registered(state, managed).await {
                return Err(SupervisorError::RunnerNotFound(runner_id));
            }
        }
        StartAs::AfterCrash { exited_spawned_at } => {
            // A removal writes none of the fields below, and this start holds its
            // own Arc rather than looking the id up.
            let registered = is_registered(state, managed).await;
            let runner = managed.runner.read().await;
            if !registered
                || crash_restart_backoff_skips(
                    runner.running,
                    runner.stop_requested,
                    runner.started_at,
                    exited_spawned_at,
                )
            {
                return Err(SupervisorError::StartSuperseded(format!(
                    "runner '{runner_id}' changed since the exit (registered={registered}, \
                     running={}, stop_requested={}, started_at={:?}, exited \
                     spawn={exited_spawned_at})",
                    runner.running, runner.stop_requested, runner.started_at
                )));
            }
        }
    }

    // `running` alone misses a primary still booting: the health cache lowers it
    // until the primary answers `/health`, and before the primary binds its port
    // the port guard below passes too.
    {
        let runner = managed.runner.read().await;
        let spawns = managed.recent_spawns.read().await;
        if runner.running || newest_spawn_is_up(runner.started_at, &spawns) {
            return Err(SupervisorError::RunnerAlreadyRunning);
        }
    }

    let is_primary = managed.config.kind().is_primary();
    let port = managed.config.port;
    let runner_name = managed.config.name.clone();

    // S2 guard: `running == false` is NOT "the port is free". A wedged,
    // adopted primary reads `running: false` while its process holds the
    // port, and this function used to spawn a second runner against it.
    // Refuse on positive evidence of a live runner image on the port; every
    // start path funnels through here, so one check covers them all.
    refuse_if_port_held_by_live_runner(port).await?;

    state
        .logs
        .emit(
            LogSource::Supervisor,
            LogLevel::Info,
            format!("Starting runner '{}' (port {})", runner_name, port),
        )
        .await;

    // The previous spawn's verdict (and its long-collected unit) must not
    // outlive a failed start of this one.
    *managed.isolation.write().await = None;
    let SpawnResult {
        mut child,
        panic_log_dir,
        isolation,
    } = start_exe_mode_for_runner(state, managed, crash_restart, exe).await?;
    *managed.isolation.write().await = Some(isolation.clone());

    let pid = child.id();
    info!(
        "Runner '{}' started with PID {:?} on port {}",
        runner_name, pid, port
    );

    // Plan `2026-08-19-session-info-dropdown-mount-gaps-remediation`, D3. This
    // is the ONE spawn site, so it is where "I spawned it" becomes a durable
    // fact the reconcile sweep can consult after the in-memory registry record
    // is gone. Temp runners only: named and primary runners are outside the
    // swept port range, and writing them here would put PIDs in a file nothing
    // ever reads.
    if let Some(pid_val) = pid {
        if managed.config.kind().is_temp() {
            crate::process::temp_runner_ledger::record_spawn(
                &state.config.ambient_user_dirs,
                pid_val,
                port,
            );
        }
    }

    // Route the spawned process to the supervisor's kill-on-exit JobObject —
    // but ONLY if it is a supervisor-owned ephemeral. When the supervisor
    // process dies (graceful exit, panic, force-kill, or BSOD), the kernel
    // closes the last handle to the job and terminates every assigned process
    // per `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`. WebView2 children of the
    // runner are transitively in the job too — Windows assigns child
    // processes of a job-tracked process to the same job by default.
    //
    // A process cannot be removed from a Windows job once assigned, so the
    // temp-vs-user-owned split has to happen HERE. This is the single
    // assignment site; there are at least three supervisor exit paths, which
    // is why the fix lives here rather than at any of them.
    //
    // We assign AFTER `cmd.spawn()` because the runner is not started with
    // `CREATE_SUSPENDED`, so it's already executing. That's fine for
    // KILL_ON_JOB_CLOSE — the only correctness trap with post-spawn
    // assignment is BREAKAWAY_OK interactions where a child could escape
    // before assignment, which we don't rely on here.
    //
    // Assignment failure is loud but non-fatal — the runner is functional;
    // it just won't be auto-killed if the supervisor dies abruptly.
    //
    // OFF WINDOWS the job is a no-op stub, so every line below is derived from
    // the platform fact `RunnerJob::REAPS_ON_SUPERVISOR_EXIT` rather than
    // claiming a kernel reaper that does not run; the user-owned line carries
    // the Linux spawn-isolation verdict (`systemd_scope`) beside it, because
    // off Windows that — not "never assigned" — is what keeps the runner alive
    // across the supervisor's exit.
    let reaps_on_exit = crate::process::job::RunnerJob::REAPS_ON_SUPERVISOR_EXIT;
    if let Some(pid_val) = pid {
        if !crate::process::job::should_assign_to_ephemeral_job(&managed.config.kind()) {
            // Log the skip too. A durable runner that is silently never
            // assigned would make the next incident's forensics as hard as
            // the 2026-07-27 one, where the reap produced NO log line at all.
            let msg = crate::process::job::user_owned_spawn_message(
                reaps_on_exit,
                &runner_name,
                pid_val,
                &isolation,
            );
            info!("{}", msg);
            state
                .logs
                .emit(LogSource::Supervisor, LogLevel::Info, msg)
                .await;
        } else if let Some(job) = state.ephemeral_job.as_ref() {
            match job.assign(pid_val) {
                Ok(()) => {
                    let msg = crate::process::job::temp_assigned_message(
                        reaps_on_exit,
                        &runner_name,
                        pid_val,
                    );
                    info!("{}", msg);
                    state
                        .logs
                        .emit(LogSource::Supervisor, LogLevel::Info, msg)
                        .await;
                }
                Err(e) => {
                    warn!(
                        "Failed to assign temp runner '{}' (PID {}) to kill-on-exit JobObject: {}. \
                         Supervisor exit will not terminate this runner.",
                        runner_name, pid_val, e
                    );
                    state
                        .logs
                        .emit(
                            LogSource::Supervisor,
                            LogLevel::Warn,
                            format!(
                                "Temp runner '{}' (PID {}) NOT assigned to kill-on-exit \
                                 JobObject: {}. If the supervisor crashes, this runner may \
                                 linger as an orphan.",
                                runner_name, pid_val, e
                            ),
                        )
                        .await;
                }
            }
        }
    }

    // Remember the panic log dir so `monitor_runner_process_exit` can find
    // the file after a non-zero exit. Also clear any stale `recent_panic`
    // left over from a previous boot of this runner id — a clean start
    // should not continue surfacing an old panic in the runner list.
    {
        let mut slot = managed.panic_log_dir.write().await;
        *slot = panic_log_dir.clone();
    }
    {
        let mut slot = managed.recent_panic.write().await;
        *slot = None;
    }

    // Open the per-spawn early-death log file BEFORE attaching readers.
    // `spawn_stdout_reader` / `spawn_stderr_reader` snapshot the writer at
    // spawn time, so this must precede them. If the file can't be opened
    // (out of disk space, perms, etc.) the runner still starts — early-log
    // capture is strictly best-effort. Drops any path stored from a prior
    // start of this runner id. `early_log_path` ends as the file this spawn
    // opened, `None` when it opened none; its spawn-ring entry carries it.
    let early_log_path = crate::process::early_log::early_log_dir()
        .map(|dir| crate::process::early_log::early_log_path_for(&dir, &runner_id));
    let early_log_path = match early_log_path {
        Some(path) => match crate::process::early_log::EarlyLogWriter::open(&path) {
            Some(writer) => {
                managed.logs.set_early_log_writer(Some(writer));
                debug!(
                    "Early-log capture enabled for runner '{}' at {:?}",
                    runner_name, path
                );
                Some(path)
            }
            // Couldn't open the file — clear any prior path below so we
            // don't surface a stale value via the API.
            None => {
                managed.logs.set_early_log_writer(None);
                None
            }
        },
        None => {
            managed.logs.set_early_log_writer(None);
            None
        }
    };
    {
        let mut slot = managed.early_log_path.write().await;
        *slot = early_log_path.clone();
    }

    // Capture stdout/stderr to the managed runner's logs. Pass the managed
    // Arc so the readers can populate `last_auth_result` on auth-failure
    // patterns (Item B of the supervisor cleanup plan).
    if let Some(stdout) = child.stdout.take() {
        crate::log_capture::spawn_stdout_reader_for_runner(
            stdout,
            &managed.logs,
            Some(managed.clone()),
        );
    }
    if let Some(stderr) = child.stderr.take() {
        crate::log_capture::spawn_stderr_reader_for_runner(
            stderr,
            &managed.logs,
            Some(managed.clone()),
        );
    }

    // Record the spawn on the registry entry, and its entry in the spawn ring
    // the dev-action attribution watcher reads at window close. After this
    // spawn re-pointed the panic-log dir, the stored panic and the early log
    // above; before the exit monitor is spawned below, so the entry exists
    // before that monitor can attempt a stamp for it.
    let spawned_at = record_spawn_in_registry(managed, pid, early_log_path, initiated_by).await;

    // If this is the primary runner, also update legacy state for backward compat
    if is_primary {
        let mut runner = state.runner.write().await;
        runner.running = true;
        runner.started_at = Some(chrono::Utc::now());
        runner.pid = pid;
        runner.clear_stop_request();
    }

    // Spawn a task to monitor the process exit. It owns the child, so nothing
    // that happens to the registry can drop it unobserved. After the legacy
    // update above, whose write would otherwise overwrite the reset of a child
    // that has already exited.
    let state_clone = state.clone();
    let managed_clone = managed.clone();
    tokio::spawn(async move {
        monitor_runner_process_exit(state_clone, managed_clone, child, spawned_at).await;
    });

    state
        .logs
        .emit(
            LogSource::Supervisor,
            LogLevel::Info,
            format!(
                "Runner '{}' process started (PID: {:?}, port: {})",
                runner_name, pid, port
            ),
        )
        .await;

    state.notify_health_change();
    managed.health_cache_notify.notify_one();

    // Spawn the first-healthy watchdog so a child that spawns but never
    // binds its HTTP API is killed instead of lingering as a zombie. It stands
    // down for a primary: see `watch_first_healthy`.
    if let Some(pid_val) = pid {
        let state_clone = state.clone();
        let managed_clone = managed.clone();
        tokio::spawn(async move {
            watch_first_healthy(state_clone, managed_clone, pid_val, spawned_at).await;
        });
    }

    Ok(())
}

/// Whether the runner's newest spawn is still its current one and still up:
/// no stop has reset it (`started_at` is still its `spawned_at`), its exit
/// monitor has stamped no exit, and its pid is alive.
pub(crate) fn newest_spawn_is_up(
    started_at: Option<chrono::DateTime<chrono::Utc>>,
    spawns: &crate::state::SpawnRing,
) -> bool {
    pid_of_newest_spawn_if_up(started_at, spawns).is_some()
}

/// Whether the spawn a dev action started is alive, has exited, or cannot be
/// told apart, read off the runner's spawn ring rather than its registry
/// `pid`. The registry pid is cleared on weak evidence too (a health-cache
/// tick, the stale-runner sweep), so its absence is not proof of death; the
/// ring entry's `exited_at` is stamped only by the exit monitor that watched
/// the process. [`newest_spawn_is_up`] collapses "exited" and "unknown" into
/// one `false`; spawn-test's verdict needs them apart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SpawnLiveness {
    /// The spawn's own pid is alive.
    Alive {
        pid: u32,
        spawned_at: chrono::DateTime<chrono::Utc>,
    },
    /// The exit monitor stamped this spawn's exit, or its pid is no longer
    /// alive (an exit inside the monitor's stamping lag).
    Exited {
        pid: Option<u32>,
        spawned_at: chrono::DateTime<chrono::Utc>,
        exited_at: Option<chrono::DateTime<chrono::Utc>>,
        evidence: &'static str,
    },
    /// No positive evidence either way.
    Unknown { reason: &'static str },
}

impl SpawnLiveness {
    /// The wire label: `alive` | `exited` | `unknown`.
    pub(crate) fn label(&self) -> &'static str {
        match self {
            Self::Alive { .. } => "alive",
            Self::Exited { .. } => "exited",
            Self::Unknown { .. } => "unknown",
        }
    }

    /// The spawn's pid, when the ring recorded one for it.
    pub(crate) fn pid(&self) -> Option<u32> {
        match self {
            Self::Alive { pid, .. } => Some(*pid),
            Self::Exited { pid, .. } => *pid,
            Self::Unknown { .. } => None,
        }
    }

    /// The evidence behind the label, for a failure body.
    pub(crate) fn evidence_json(&self) -> serde_json::Value {
        match self {
            Self::Alive { pid, spawned_at } => serde_json::json!({
                "source": "spawn_ring",
                "evidence": "spawn_pid_alive",
                "pid": pid,
                "spawned_at": spawned_at,
            }),
            Self::Exited {
                pid,
                spawned_at,
                exited_at,
                evidence,
            } => serde_json::json!({
                "source": "spawn_ring",
                "evidence": evidence,
                "pid": pid,
                "spawned_at": spawned_at,
                "exited_at": exited_at,
            }),
            Self::Unknown { reason } => serde_json::json!({
                "source": "spawn_ring",
                "evidence": reason,
            }),
        }
    }
}

/// [`SpawnLiveness`] of the spawn `action_id` started: the ring entry that names
/// `action_id` as its initiator, wherever it sits, so a later spawn (a crash
/// restart, another start) does not hide this spawn's recorded exit. No entry
/// naming the action, or no action given, reads `Unknown`, never another
/// spawn's state. `pid_alive` is injected so a test can decide it; production
/// passes [`crate::process::proc_kill::pid_alive`].
pub(crate) fn spawn_liveness(
    spawns: &crate::state::SpawnRing,
    action_id: Option<uuid::Uuid>,
    pid_alive: impl Fn(u32) -> bool,
) -> SpawnLiveness {
    let Some(action_id) = action_id else {
        return SpawnLiveness::Unknown {
            reason: "spawn_identity_not_given",
        };
    };
    let Some(spawn) = spawns.spawn_of_action(action_id) else {
        return SpawnLiveness::Unknown {
            reason: "no_spawn_of_this_action_recorded",
        };
    };
    if spawn.exited_at.is_some() {
        return SpawnLiveness::Exited {
            pid: spawn.pid,
            spawned_at: spawn.spawned_at,
            exited_at: spawn.exited_at,
            evidence: "exit_stamped_by_exit_monitor",
        };
    }
    match spawn.pid {
        None => SpawnLiveness::Unknown {
            reason: "spawn_pid_not_recorded",
        },
        Some(pid) if pid_alive(pid) => SpawnLiveness::Alive {
            pid,
            spawned_at: spawn.spawned_at,
        },
        Some(pid) => SpawnLiveness::Exited {
            pid: Some(pid),
            spawned_at: spawn.spawned_at,
            exited_at: None,
            evidence: "spawn_pid_not_alive",
        },
    }
}

/// The pid behind [`newest_spawn_is_up`].
fn pid_of_newest_spawn_if_up(
    started_at: Option<chrono::DateTime<chrono::Utc>>,
    spawns: &crate::state::SpawnRing,
) -> Option<u32> {
    let spawn = spawns.newest()?;
    (started_at == Some(spawn.spawned_at) && spawn.exited_at.is_none())
        .then_some(spawn.pid)
        .flatten()
        .filter(|pid| crate::process::proc_kill::pid_alive(*pid))
}

/// Record a spawn on the runner's registry entry: its pid and start time,
/// `running`, the previous process's stop request cleared, and this spawn's
/// entry in the spawn ring (`ManagedRunner::recent_spawns`), dated at the same
/// instant as `started_at`, naming this spawn's own early log and the action
/// that initiated it. Returns that instant, the spawn's identity, which
/// `start_managed_runner` hands to the exit monitor with the child.
///
/// The stop request is cleared HERE, at the next start, rather than when a
/// stop completes, so a completing stop cannot unset it before the exit
/// monitor reads it: the flag and its time go back to unset only through a
/// later start, and the monitor reads the flag as it stands when the monitor
/// reads it (a failed stop's flag included), with the time of the earliest
/// request. Under the lifecycle lock this call clears only requests latched
/// before the start began: a stop arriving mid-start waits, and latches after
/// it. The monitor of an EARLIER spawn that wakes after this call reads the
/// cleared flag, so this call first carries the request onto that spawn's entry
/// if its exit is not stamped yet ([`crate::state::SpawnRing::carry_stop_request`]).
///
/// A stop clears `started_at` and `pid` again, and an exit clears `pid`;
/// neither removes the ring entry. `start_managed_runner` calls this once its
/// spawn has re-pointed the panic-log dir, the stored panic and the early log,
/// and before it spawns the exit monitor that stamps the entry.
async fn record_spawn_in_registry(
    managed: &ManagedRunner,
    pid: Option<u32>,
    early_log_path: Option<std::path::PathBuf>,
    initiated_by: Option<uuid::Uuid>,
) -> chrono::DateTime<chrono::Utc> {
    let spawned_at = chrono::Utc::now();
    // The ring lock is taken under the runner lock, so an earlier spawn's monitor
    // cannot read the cleared flag and stamp its exit before the request is carried.
    let mut runner = managed.runner.write().await;
    let mut ring = managed.recent_spawns.write().await;
    if let Some(requested_at) = runner
        .stop_requested
        .then_some(runner.stop_requested_at)
        .flatten()
    {
        ring.carry_stop_request(requested_at);
    }
    runner.running = true;
    runner.started_at = Some(spawned_at);
    runner.pid = pid;
    runner.clear_stop_request();
    ring.push(crate::state::SpawnMarker::new(
        spawned_at,
        pid,
        early_log_path,
        initiated_by,
    ));
    spawned_at
}

/// Outcome of a fail-open sidecar deploy step in
/// [`start_exe_mode_for_runner`]. Pure enough to unit-test with tempdirs —
/// the caller only maps variants to log lines ([`report_sidecar_deploy`]).
///
/// The runner resolves its helper binaries from the directory of ITS OWN
/// EXE (`current_exe().parent()`): the `qontinui-shim` identity stub
/// (`locate_stub_exe` in the runner's `shim_materializer.rs`), the
/// `qontinui-pr` session CLI (`materialize_session_cli`, same file) and the
/// `qontinui-git-credential` helper (`credential_helper_binary_path`). So
/// each must ride along with every runner-exe deploy. Skipping the shim
/// re-materializes whatever stale stub already sits next to the copy (the
/// 2026-07-03 incident). See [`crate::build_monitor::SHIM_EXE_FILENAME`] for
/// the full placement contract.
///
/// Every arm that did not put a real sidecar at the destination carries
/// `removed_empty_dest`: the ZERO-LENGTH file [`deploy_sidecar`] found at the
/// destination and removed, if there was one. So after any deploy, whatever
/// its outcome, no zero-length copy of the sidecar is left beside the runner
/// exe — at that moment. The primary's copy directory is the runner's own
/// cargo `target/debug/`, which a later non-pool build refills (see
/// [`crate::build_monitor::remove_if_zero_length`]).
#[derive(Debug)]
pub(crate) enum SidecarDeploy {
    /// Sidecar copied next to the runner exe copy.
    Copied { to: std::path::PathBuf },
    /// Source and destination exes share a directory (the flat `Primary`
    /// copy beside a `target/debug/` source) — nothing to copy; whatever
    /// non-empty sidecar sits there is already "next to" the deployed exe.
    SameDir,
    /// No sidecar next to the source exe (a slot/LKG predating the sidecar
    /// build, or the fail-open sidecar build failed).
    SourceMissing {
        expected: std::path::PathBuf,
        removed_empty_dest: Option<std::path::PathBuf>,
    },
    /// The sidecar next to the source exe is ZERO-LENGTH — a build
    /// placeholder (the runner's `build.rs` writes 0-byte
    /// `binaries/<name>-<triple>` files, which tauri-build copies over
    /// `<target>/<profile>/<name>`), not a binary. It was NOT deployed: the
    /// runner would put it on every terminal's PATH, where Git Bash runs an
    /// empty file as a script that exits 0 having done nothing. In the
    /// [`SidecarDeploy::SameDir`] layout the source IS the destination, and it
    /// is the file removed.
    SourceEmpty {
        path: std::path::PathBuf,
        removed_empty_dest: Option<std::path::PathBuf>,
    },
    /// The copy/replace itself failed.
    CopyFailed {
        from: std::path::PathBuf,
        to: std::path::PathBuf,
        error: String,
        removed_empty_dest: Option<std::path::PathBuf>,
    },
}

/// File name of the runner's git credential helper, which the runner looks up
/// beside its own exe (`credential_helper_binary_path`).
#[cfg(windows)]
pub(crate) const GIT_CREDENTIAL_EXE_FILENAME: &str = "qontinui-git-credential.exe";
#[cfg(not(windows))]
pub(crate) const GIT_CREDENTIAL_EXE_FILENAME: &str = "qontinui-git-credential";

/// Remove `path` when it is a zero-length file, naming it when it was.
fn remove_empty_dest(path: &std::path::Path) -> Option<std::path::PathBuf> {
    crate::build_monitor::remove_if_zero_length(path).then(|| path.to_path_buf())
}

/// Copy the sidecar `sidecar_name` from next to `source_exe` to next to
/// `dest_exe` (the per-runner exe copy). Fail-open by contract: this returns
/// an outcome for the caller to log — it must never fail the runner start.
///
/// `Temp`/`Named` copies each live in their own directory
/// ([`crate::config::SupervisorConfig::runner_exe_copy_dir`]), so the
/// destination is never the shared `target/debug/` of the live tree — a temp
/// spawn cannot overwrite the primary's sidecars. The copy still goes through
/// a tmp file + atomic rename (keyed by the dest exe's file stem) because a
/// runner restarting in place can race its own previous materializer reading
/// the stub.
///
/// A ZERO-LENGTH source is refused ([`SidecarDeploy::SourceEmpty`]). The check
/// is the byte count of the copy itself rather than a stat taken beforehand,
/// so a source truncated between a stat and the copy (a concurrent rebuild of
/// the same slot runs tauri-build's placeholder copy over it) is still caught.
/// And on EVERY arm that does not put a real sidecar in place — source empty,
/// source missing, copy or rename failed — a zero-length file already at the
/// destination is removed, so a stale 0-byte copy never survives a deploy.
///
/// This refusal is load-bearing on its own. The runner's materializer, on
/// runner `origin/main` today, publishes any `is_file()` it finds beside its
/// exe, with no size or format check; that check is the runner half of the
/// same plan (Phase 1b) and has not landed. Only zero length is refused here,
/// deliberately: it is the failure this plan measured, and a format check
/// would have to track three executable formats that the runner will own.
pub(crate) fn deploy_sidecar(
    source_exe: &std::path::Path,
    dest_exe: &std::path::Path,
    sidecar_name: &str,
) -> SidecarDeploy {
    let (src_dir, dst_dir) = match (source_exe.parent(), dest_exe.parent()) {
        (Some(s), Some(d)) => (s, d),
        // Pathological (no parent dir) — treat as nothing-to-do rather than
        // inventing a failure for a case the exe copy itself already handled.
        _ => return SidecarDeploy::SameDir,
    };
    let sidecar_src = src_dir.join(sidecar_name);
    if src_dir == dst_dir {
        // Nothing to copy, but the file sitting there IS what the runner will
        // publish — so a zero-length one is removed rather than left in place.
        if let Some(removed) = remove_empty_dest(&sidecar_src) {
            return SidecarDeploy::SourceEmpty {
                path: sidecar_src,
                removed_empty_dest: Some(removed),
            };
        }
        return SidecarDeploy::SameDir;
    }
    let sidecar_dst = dst_dir.join(sidecar_name);

    if !sidecar_src.exists() {
        return SidecarDeploy::SourceMissing {
            expected: sidecar_src,
            removed_empty_dest: remove_empty_dest(&sidecar_dst),
        };
    }

    let stem = dest_exe
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "runner".to_string());
    let sidecar_tmp = dst_dir.join(format!("{}.tmp-{}", sidecar_name, stem));
    let _ = std::fs::remove_file(&sidecar_tmp);

    // Through `copy_executable`, as the runner exe is: the runner execs a
    // sidecar (the `qontinui-pr` shim), so on Unix no fork of this process may
    // hold a write descriptor on it.
    let copied = match copy_executable(&sidecar_src, &sidecar_tmp) {
        Ok(bytes) => bytes,
        Err(e) => {
            let _ = std::fs::remove_file(&sidecar_tmp);
            return SidecarDeploy::CopyFailed {
                removed_empty_dest: remove_empty_dest(&sidecar_dst),
                from: sidecar_src,
                to: sidecar_dst,
                error: format!("copy to tmp: {}", e),
            };
        }
    };
    if copied == 0 {
        let _ = std::fs::remove_file(&sidecar_tmp);
        return SidecarDeploy::SourceEmpty {
            path: sidecar_src,
            removed_empty_dest: remove_empty_dest(&sidecar_dst),
        };
    }

    let result = std::fs::rename(&sidecar_tmp, &sidecar_dst).or_else(|first_err| {
        // Windows can refuse the replace while another process holds
        // the dest open; drop the dest and retry once (mirrors the
        // exe-copy retry above).
        let _ = std::fs::remove_file(&sidecar_dst);
        std::fs::rename(&sidecar_tmp, &sidecar_dst).map_err(|retry_err| {
            format!(
                "rename into place: {}; retry after remove: {}",
                first_err, retry_err
            )
        })
    });

    match result {
        Ok(()) => SidecarDeploy::Copied { to: sidecar_dst },
        Err(error) => {
            let _ = std::fs::remove_file(&sidecar_tmp);
            SidecarDeploy::CopyFailed {
                removed_empty_dest: remove_empty_dest(&sidecar_dst),
                from: sidecar_src,
                to: sidecar_dst,
                error,
            }
        }
    }
}

/// How loudly a start reports that a sidecar was not there to deploy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SidecarAbsence {
    /// The supervisor builds this sidecar, so its absence is a defect with a
    /// remedy (a rebuild) — WARN.
    Warn,
    /// Optional in the runner and not built by a slot — INFO.
    Info,
}

/// Log one sidecar deploy outcome for runner `runner_name`. Every variant is
/// logged: a refusal ([`SidecarDeploy::SourceEmpty`]) or a copy failure is a
/// WARN into both `tracing` and the supervisor log buffer; an absence is a
/// WARN or an INFO per `absence` — always a WARN when a zero-length copy had
/// to be removed from beside the runner, since something put it there.
pub(crate) async fn report_sidecar_deploy(
    state: &SharedState,
    runner_name: &str,
    sidecar: &str,
    consequence: &str,
    absence: SidecarAbsence,
    outcome: SidecarDeploy,
) {
    let removal = |removed: Option<std::path::PathBuf>| {
        removed
            .map(|d| format!("; removed the zero-length copy at {:?}", d))
            .unwrap_or_default()
    };
    let warning = match outcome {
        SidecarDeploy::Copied { to } => {
            info!(
                "Copied {} sidecar for '{}' to {:?}",
                sidecar, runner_name, to
            );
            return;
        }
        SidecarDeploy::SameDir => return,
        SidecarDeploy::SourceMissing {
            expected,
            removed_empty_dest,
        } => match (absence, removed_empty_dest) {
            (SidecarAbsence::Info, None) => {
                info!(
                    "No {} beside the source exe for '{}' (looked for {:?}) — {}",
                    sidecar, runner_name, expected, consequence
                );
                return;
            }
            (_, removed) => format!(
                "No {} next to the source exe for '{}' (expected {:?}){} — {}; rebuild \
                 (POST /runner/restart {{rebuild:true}} or spawn-test {{rebuild:true}}) to \
                 produce the sidecar",
                sidecar,
                runner_name,
                expected,
                removal(removed),
                consequence
            ),
        },
        SidecarDeploy::SourceEmpty {
            path,
            removed_empty_dest,
        } => format!(
            "{} beside the source exe for '{}' is ZERO-LENGTH ({:?}) — a build placeholder, \
             not a binary; refused to deploy it{} — {} until a rebuild produces a real one \
             (POST /runner/restart {{rebuild:true}} or spawn-test {{rebuild:true}})",
            sidecar,
            runner_name,
            path,
            removal(removed_empty_dest),
            consequence
        ),
        SidecarDeploy::CopyFailed {
            from,
            to,
            error,
            removed_empty_dest,
        } => format!(
            "Failed to copy {} sidecar for '{}' from {:?} to {:?} ({}){} — {} until a later \
             runner start succeeds in copying it",
            sidecar,
            runner_name,
            from,
            to,
            error,
            removal(removed_empty_dest),
            consequence
        ),
    };
    warn!("{}", warning);
    state
        .logs
        .emit(LogSource::Supervisor, LogLevel::Warn, warning)
        .await;
}

/// Whether a temp runner's stop should delete its per-instance state (see
/// [`reap_runner_instance_state`] for what that covers).
///
/// Not when the stop is the first half of a restart (`restart_requested` is
/// latched by `restart_runner_by_id` for exactly that window): the same id is
/// started again at once, under the same `QONTINUI_INSTANCE_NAME`, and must
/// come back with the pairing spawn-test copied in (plan
/// `2026-09-23-conductor-e2e-phase1-defects`, S-4), its own config, and the
/// dev logs / Restate journal / macros / prompts of the run being restarted.
/// Nothing re-applies the pairing snapshot on a restart, so deleting it would
/// bring the runner back unpaired and first-run; deleting the app data would
/// destroy the very logs that explain why it was restarted.
pub(crate) fn reap_instance_state_on_stop(restart_requested: bool) -> bool {
    !restart_requested
}

/// Delete everything a non-primary runner keeps on disk under its identity,
/// other than its exe copy ([`remove_runner_exe_copy`], which a restart
/// redeploys): the `instance-<name>` app-data trees ([`remove_runner_app_data_dirs`]), and the
/// [`crate::process::instance_config_dir`] holding its copy of the pairing. Best-effort; each
/// failure is logged. `runner_name` is `config.name` — what the runner
/// received as `QONTINUI_INSTANCE_NAME` — not the id.
///
/// The one place that set is spelled out, so the five teardown paths (a plain
/// stop and the failed-restart path here, the max-age sweep, `DELETE
/// /runners/{id}` and `purge-stale`) cannot drift apart. They did: the
/// app-data reap became cross-platform (qontinui-supervisor #198) outside the
/// restart gate that already protected the config dir, so every temp restart
/// on Linux wiped the runner's dev logs and Restate journal.
///
/// Every location is `dirs`' — the state's `config.ambient_user_dirs` — so a
/// unit test's teardown removes what its start wrote under its tempdir and
/// touches nothing of the operator's.
pub(crate) async fn reap_runner_instance_state(
    dirs: &crate::config::AmbientUserDirs,
    runner_id: &str,
    runner_name: &str,
) {
    // Keyed off the config name, because that is what the runner received as
    // QONTINUI_INSTANCE_NAME.
    if let Err(e) = remove_runner_app_data_dirs(dirs, runner_name, false).await {
        warn!(
            "Failed to remove per-instance app data for runner '{}': {}",
            runner_name, e
        );
    }
    reap_runner_id_keyed_state(dirs, runner_id).await;
}

/// The teardown of a spawn refused after its start: the id-keyed half, plus
/// only the `instance-<name>` app-data trees this spawn created — those not in
/// `preexisting`, which the spawn read with
/// [`crate::process::existing_runner_app_data_dirs`] before it started. A tree
/// that was already there may belong to a runner outside this supervisor's
/// registry, so it is kept
/// ([`crate::process::remove_runner_app_data_dirs_created_since`]).
pub(crate) async fn reap_refused_spawn_instance_state(
    dirs: &crate::config::AmbientUserDirs,
    runner_id: &str,
    runner_name: &str,
    preexisting: &[std::path::PathBuf],
) {
    if let Err(e) =
        crate::process::remove_runner_app_data_dirs_created_since(dirs, runner_name, preexisting)
            .await
    {
        warn!(
            "Failed to remove per-instance app data for refused runner '{}': {}",
            runner_name, e
        );
    }
    reap_runner_id_keyed_state(dirs, runner_id).await;
}

/// The id-keyed half of [`reap_runner_instance_state`]: remove the isolated
/// WebView2 profile (Windows), stop the orphaned embedded-PG cluster in the
/// runner's instance root, then remove that root (which holds its copy of the
/// pairing). Touches nothing keyed by the runner's
/// NAME — the `instance-<name>` app-data trees are shared by any runner whose
/// sanitized name collides, so a teardown that cannot prove the name is its
/// own (a refused spawn-named) reaps only this.
pub(crate) async fn reap_runner_id_keyed_state(
    dirs: &crate::config::AmbientUserDirs,
    runner_id: &str,
) {
    #[cfg(windows)]
    {
        // The legacy per-runner WebView2 folder is keyed by the runner ID, so
        // it belongs to this half: a refused spawn-named that reaps only its
        // id-keyed state must not strand it. It is resolved by qontinui-types
        // from `%LOCALAPPDATA%`, not through `dirs`, so only a supervisor on
        // the platform's per-user dirs removes it.
        if *dirs == crate::config::AmbientUserDirs::Read {
            if let Err(e) = remove_webview2_user_data_folder(runner_id, false).await {
                warn!(
                    "Failed to remove WebView2 data folder for runner '{}': {}",
                    runner_id, e
                );
            }
        }
    }
    if let Some(root) = InstanceRoot::for_runner(dirs, runner_id) {
        let _ = stop_orphaned_embedded_pg(runner_id, &root).await;
    }
    if let Err(e) = remove_instance_config_dir(dirs, runner_id, false).await {
        warn!(
            "Failed to remove instance config dir (the instance root, which holds a copy of \
             the pairing: paired_user.json, auth_tokens.enc) for runner '{}': {}",
            runner_id, e
        );
    }
}

/// Stop the private embedded-PG cluster a non-primary runner left running in
/// its instance root, before the root is removed.
///
/// A runner stops its own cluster only on a graceful exit; one the stop ladder
/// had to kill leaves its postmaster alive (it is a child, and the first kill is
/// not a tree kill), holding files under `<root>/embedded-pg` — on Windows that
/// makes the root's removal fail and leaks it, pairing copy included.
///
/// Identity is checked before any kill: the PID from `postmaster.pid` is killed
/// only when that live process runs an executable INSIDE this root (the
/// bundled install lives at `<root>/embedded-pg/pg-install`), so a recycled PID
/// can never take down an unrelated process. Best-effort; every outcome is
/// logged and none is propagated.
pub(crate) async fn stop_orphaned_embedded_pg(
    runner_id: &str,
    root: &InstanceRoot,
) -> OrphanPgStop {
    let Some(pid) = root.embedded_pg_postmaster_pid() else {
        return OrphanPgStop::NoPidFile;
    };
    let Some(exe) = crate::process::proc_kill::pid_exe_path(pid).await else {
        debug!(
            "Runner '{}': postmaster.pid names PID {} but no such live process — nothing to stop",
            runner_id, pid
        );
        return OrphanPgStop::NotRunning;
    };
    if !exe_is_inside_root(&exe, root.path()) {
        warn!(
            "Runner '{}': postmaster.pid names PID {} but that process runs {:?}, outside the \
             instance root {:?} — NOT killing it (a recycled PID)",
            runner_id,
            pid,
            exe,
            root.path()
        );
        return OrphanPgStop::RefusedOutsideRoot;
    }
    match crate::process::proc_kill::kill_by_pid_tree(pid).await {
        Ok(true) => {
            info!(
                "Runner '{}': stopped its orphaned embedded-PG postmaster (PID {}) before \
                 removing the instance root",
                runner_id, pid
            );
            OrphanPgStop::Stopped
        }
        Ok(false) | Err(_) => {
            warn!(
                "Runner '{}': could not stop its orphaned embedded-PG postmaster (PID {}); the \
                 instance root may fail to be removed",
                runner_id, pid
            );
            OrphanPgStop::KillFailed
        }
    }
}

/// What [`stop_orphaned_embedded_pg`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OrphanPgStop {
    /// No `postmaster.pid` in the root: the runner stopped its cluster itself.
    NoPidFile,
    /// The recorded PID is not a live process.
    NotRunning,
    /// The recorded PID runs an executable outside the root — not ours.
    RefusedOutsideRoot,
    Stopped,
    KillFailed,
}

/// Whether a process image lies inside `root`. sysinfo reports a resolved
/// image path (symlinks followed on Linux, real casing on Windows), while
/// `root` is built from `dirs::config_dir()`, so the lexical answer is retried
/// against the canonicalized root, and case-folded on Windows. A false answer
/// only ever SKIPS a kill.
fn exe_is_inside_root(exe: &std::path::Path, root: &std::path::Path) -> bool {
    if instance_root::is_inside_root(exe, root) {
        return true;
    }
    let Ok(canonical_root) = std::fs::canonicalize(root) else {
        return false;
    };
    let exe = std::fs::canonicalize(exe).unwrap_or_else(|_| exe.to_path_buf());
    if exe.starts_with(&canonical_root) {
        return true;
    }
    cfg!(windows) && starts_with_folded(&exe, &canonical_root)
}

/// Component-wise, case-folded `starts_with` — never a string prefix, which
/// would take `…\instances\test-10` for a child of `…\instances\test-1`.
fn starts_with_folded(path: &std::path::Path, base: &std::path::Path) -> bool {
    let fold = |c: std::path::Component<'_>| c.as_os_str().to_string_lossy().to_lowercase();
    let mut path = path.components();
    base.components()
        .all(|b| path.next().is_some_and(|p| fold(p) == fold(b)))
}

/// Remove a runner's exe copy and everything deployed beside it.
///
/// For `Temp`/`Named` runners the copy owns a whole directory
/// ([`crate::config::SupervisorConfig::runner_exe_copy_dir`]) — exe, sidecars,
/// any tmp litter — so the directory goes. For the flat kinds only the exe
/// and its `.pdb` go; their directory is the shared `target/debug/`.
/// Best-effort: failures are logged, never propagated (the caller is a stop or
/// purge path that must not fail on disk cleanup).
pub(crate) fn remove_runner_exe_copy(
    supervisor_config: &crate::config::SupervisorConfig,
    runner_config: &crate::config::RunnerConfig,
) {
    if let Some(dir) = supervisor_config.runner_exe_copy_dir(runner_config) {
        if dir.exists() {
            match std::fs::remove_dir_all(&dir) {
                Ok(()) => info!("Removed runner exe copy dir {:?}", dir),
                Err(e) => warn!("Failed to remove runner exe copy dir {:?}: {}", dir, e),
            }
        }
        return;
    }
    let exe_copy = supervisor_config.runner_exe_copy_path(runner_config);
    if exe_copy.exists() {
        match std::fs::remove_file(&exe_copy) {
            Ok(()) => info!("Removed runner exe copy {:?}", exe_copy),
            Err(e) => warn!("Failed to remove runner exe copy {:?}: {}", exe_copy, e),
        }
    }
    let pdb_copy = exe_copy.with_extension("pdb");
    if pdb_copy.exists() {
        let _ = std::fs::remove_file(&pdb_copy);
    }
}

/// Result of spawning a runner in exe mode.
struct SpawnResult {
    child: tokio::process::Child,
    /// Directory the supervisor told the runner to write its panic log to
    /// via `QONTINUI_RUNNER_LOG_DIR`. `None` when the supervisor deferred
    /// to the runner's default path (no `--log-dir` configured).
    panic_log_dir: Option<std::path::PathBuf>,
    /// The spawn-isolation verdict (Linux: a user-owned runner's own systemd
    /// scope). A `Scoped` verdict is only ever returned after the landing check
    /// confirmed it — see [`crate::process::systemd_scope::await_scope_landing`].
    isolation: crate::process::systemd_scope::Isolation,
}

/// Applies a non-primary runner's **instance root** to a spawn command.
///
/// Resolves [`InstanceRoot::for_runner`] (the per-instance dir
/// [`crate::process::instance_config_dir`]), creates the root and every location under it, and
/// exports:
///
/// - `QONTINUI_INSTANCE_ROOT` = the root — a runner that honours it is a
///   SUBJECT: everything it owns resolves under the root, and it refuses to
///   start (exit 78) when a root-confined override points outside it;
/// - every directory in [`InstanceRoot::confined_exports`] — `QONTINUI_CONFIG_DIR`
///   and `QONTINUI_SECURE_STORAGE_DIR` (both the root itself), `QONTINUI_HOME`,
///   the log dirs, `QONTINUI_EMBEDDED_PG_DIR` and `WEBVIEW2_USER_DATA_FOLDER`,
///   each inside the root, so an older binary that ignores the root is still
///   isolated the same way;
/// - `QONTINUI_DISABLE_KEYCHAIN=1` — the OS keychain entry is keyed on a fixed
///   service name shared by every runner on the box (D2 of the plan); a
///   root-honouring runner implies it, an older one needs it said.
///
/// It then provisions the harness's `machine.json` / `profiles.json` into
/// `<root>/home` ([`instance_root::provision_instance_home`]) — only
/// `profiles.json` for a [`instance_root::DeviceIdentity::Fresh`] subject,
/// which also has `QONTINUI_MACHINE_ID` removed. A provisioning
/// failure is a WARN, not a refusal: the subject then runs as a box with no
/// device identity, which is a degraded subject, not a leak.
///
/// **This is the load-bearing site**: whatever this function writes onto the
/// command is where the child keeps its state and loads its pairing from. It is
/// a standalone function precisely so a test can drive it against a real
/// [`Command`] and read the vars back — re-inlining a divergent path at the
/// call site is then a test failure rather than a silently unpaired runner.
///
/// Both resolution failures are hard errors, never a skip. Leaving the vars
/// unset makes the child fall back to the shared
/// `dirs::data_local_dir()/com.qontinui.runner`, which is the exact forbidden
/// fallback documented on [`crate::process::instance_config_dir`]: the spawn-test paired-profile
/// writer would have copied the snapshot into the instance dir while the child
/// read somewhere else.
fn apply_instance_root_env(
    cmd: &mut Command,
    dirs: &crate::config::AmbientUserDirs,
    runner_id: &str,
    home_source: Option<&std::path::Path>,
    identity: instance_root::DeviceIdentity,
) -> Result<InstanceRoot, SupervisorError> {
    let root = InstanceRoot::for_runner(dirs, runner_id).ok_or_else(|| {
        SupervisorError::Process(format!(
            "Could not resolve the instance root \
             <config_dir>/com.qontinui.runner/instances/{runner_id} for runner '{runner_id}': \
             no per-user config dir resolved ({dirs:?}). Refusing to spawn — without \
             QONTINUI_INSTANCE_ROOT and its per-instance dirs the child falls back to the \
             shared data_local_dir(), which is where paired-profile snapshots are NOT written."
        ))
    })?;
    let copied = root.apply_env(cmd, home_source, identity).map_err(|e| {
        SupervisorError::Process(format!(
            "{e} (instance root of runner '{runner_id}'). Refusing to spawn — the child would be \
             told to use a directory that does not exist, or fall back to the shared \
             data_local_dir()."
        ))
    })?;
    debug!(
        "Runner '{}' instance home provisioned from {:?} ({:?} device identity): {:?}",
        runner_id, home_source, identity, copied
    );
    Ok(root)
}

/// For a PRIMARY spawn: when this supervisor inherited a subject's instance
/// root (`inherited_root`), remove that root, `QONTINUI_DISABLE_KEYCHAIN`, and
/// every root-confined location lying inside it, so the primary resolves its
/// own stores. Locations outside the inherited root are an operator's own
/// configuration and are kept. No inherited root: nothing is touched.
pub(crate) fn drop_inherited_subject_env(
    cmd: &mut Command,
    inherited_root: Option<std::ffi::OsString>,
) {
    let Some(root) = inherited_root.filter(|r| !r.to_string_lossy().trim().is_empty()) else {
        return;
    };
    let root = std::path::PathBuf::from(root);
    cmd.env_remove(instance_root::INSTANCE_ROOT_ENV);
    cmd.env_remove("QONTINUI_DISABLE_KEYCHAIN");
    for key in instance_root::ROOT_CONFINED_ENV_KEYS {
        let inherited = std::env::var_os(key);
        if inherited
            .as_deref()
            .is_some_and(|v| instance_root::is_inside_root(std::path::Path::new(v), &root))
        {
            cmd.env_remove(key);
        }
    }
}

/// Apply the whole **non-primary** per-instance env block to a spawn command.
///
/// Everything a secondary (temp / named) runner needs in order to keep its
/// state off the primary's, in one place:
///
/// | Var | Keyed on | Why |
/// |---|---|---|
/// | `QONTINUI_INSTANCE_NAME` | `config.name` | Roots the runner's `instance-<sanitized>` app-data tree (`instance::scope_path`) — the terminal-session registry, dev logs, macros, prompts, contexts. |
/// | `QONTINUI_PRIMARY_PORT` | caller-resolved | The runner requires BOTH this and the instance name to classify itself as a secondary; unset makes it silently behave as a primary. |
/// | `QONTINUI_INSTANCE_ROOT` + every root location | `config.id` | The subject's instance root, via [`apply_instance_root_env`]: config, pairing store, `~/.qontinui`, logs, embedded PG, WebView data. |
///
/// The port the child binds (`QONTINUI_PORT`, set by the caller from
/// `config.port`) must be a fixed port other than the primary's: a runner under
/// an instance root refuses `0` and `9876`, and this refuses them first — plus
/// the registered primary's own port — so the failure names the runner config
/// instead of surfacing as a child that exited 78.
///
/// **`QONTINUI_INSTANCE_NAME` must be unique per SPAWN, not per port.** Temp
/// ports are recycled inside 9877-9899, so a port-derived name made two
/// sequential temps resolve to the same instance dir and the second inherited
/// the first's live `terminal-sessions.json`. `routes::runners::spawn_test`
/// mints it via `process::temp_runner_instance_name(&id)`; the assertion lives in
/// `tests::non_primary_env_block_keys_instance_name_per_spawn_not_per_port`.
///
/// Extracted as a standalone function for the same reason
/// [`apply_instance_root_env`] is: so a test can drive it against a REAL
/// [`Command`] and read the vars back, rather than re-deriving the body.
/// The primary-port lookup stays in the caller because it is async.
///
/// `dirs` is the state's `config.ambient_user_dirs`: the root is resolved under
/// it, and so is the harness `~/.qontinui` the subject's home is provisioned
/// from.
pub(crate) fn apply_non_primary_instance_env(
    cmd: &mut Command,
    dirs: &crate::config::AmbientUserDirs,
    config: &crate::config::RunnerConfig,
    primary_port: u16,
) -> Result<InstanceRoot, SupervisorError> {
    let home_source = dirs.harness_qontinui_dir();
    apply_non_primary_instance_env_with(cmd, dirs, config, primary_port, home_source.as_deref())
}

/// [`apply_non_primary_instance_env`] with the provisioning source (the
/// harness's `~/.qontinui`) injected, so a test chooses what is copied.
pub(crate) fn apply_non_primary_instance_env_with(
    cmd: &mut Command,
    dirs: &crate::config::AmbientUserDirs,
    config: &crate::config::RunnerConfig,
    primary_port: u16,
    home_source: Option<&std::path::Path>,
) -> Result<InstanceRoot, SupervisorError> {
    if config.port == 0
        || config.port == crate::config::DEFAULT_RUNNER_API_PORT
        || config.port == primary_port
    {
        return Err(SupervisorError::Validation(format!(
            "Runner '{}' is configured on port {}, which a non-primary runner may not use \
             (0, the primary's {} and the default {} are refused): it runs under an instance \
             root, and a runner under a root refuses to start on any of them. Give it another \
             port.",
            config.name,
            config.port,
            primary_port,
            crate::config::DEFAULT_RUNNER_API_PORT
        )));
    }
    cmd.env("QONTINUI_INSTANCE_NAME", &config.name);
    cmd.env("QONTINUI_PRIMARY_PORT", primary_port.to_string());

    // The instance root and every location under it. `instance_config_dir` is
    // the single source of truth for the root — the spawn-test paired-profile
    // writer, the pair route and the instance-dir reaper resolve it through the
    // same helper, so a snapshot can never be copied somewhere the child does
    // not read and the reaper removes everything the child wrote. Failures here
    // abort the spawn rather than letting the child fall back to the shared
    // data dir.
    // `fresh_device_identity` (Phase 8b): no harness `machine.json`, no
    // inherited `QONTINUI_MACHINE_ID` — the subject mints its own device id.
    let root = apply_instance_root_env(
        cmd,
        dirs,
        &config.id,
        home_source,
        instance_root::DeviceIdentity::from_fresh_flag(config.fresh_device_identity),
    )?;
    info!(
        "Runner '{}' using instance root {:?}",
        config.name,
        root.path()
    );

    Ok(root)
}

/// The primary runner a secondary is told about (`QONTINUI_PRIMARY_PORT`): the
/// registered primary's port, else the conventional default. (The window
/// placement GET, `env_forwarders::WindowPositionEnv`, asks
/// `SupervisorState::runner_api_port` instead, which a unit-test state starts
/// on a refused port.)
///
/// A running supervisor always has a registered primary, whoever started the
/// runner itself: `SupervisorConfig::from_args` seeds
/// `RunnerConfig::default_primary` (9876), `main` puts it back when saved
/// settings carry runners but no primary, and `DELETE /runners/{id}` refuses
/// the primary. So the default answers only a state built with no primary,
/// which `main`, the one production builder of a state, never makes. A test
/// state registers its primary on a port of its choosing, so a test's spawn
/// names that port and never a live primary on 9876.
pub(crate) async fn primary_runner_port(state: &SharedState) -> u16 {
    state
        .get_primary()
        .await
        .map(|p| p.config.port)
        .unwrap_or(crate::config::DEFAULT_RUNNER_API_PORT)
}

/// Start exe mode for a specific runner with port/name env vars.
async fn start_exe_mode_for_runner(
    state: &SharedState,
    managed: &ManagedRunner,
    crash_restart: bool,
    exe: StartExe,
) -> Result<SpawnResult, SupervisorError> {
    // Locate the source exe. The per-runner `source_exe_override` takes
    // precedence — set by `spawn_test` when the caller passes `use_lkg: true`
    // so the runner is pinned to the last-known-good binary regardless of
    // current slot state. With no override, fall back to the parallel build
    // pool: each slot builds into its own `target-pool/slot-{k}/debug/`.
    // Prefer the slot that produced the most recent successful build; then
    // any slot with an exe on disk; then the legacy single-target path for
    // cases where no parallel build has run yet (e.g. pre-pool-era builds
    // or manual `cargo build` invocations).
    // Provenance of the artifact we end up resolving, recorded on the runner so
    // `GET /runners` can answer "which COMMIT is this runner running?" exactly,
    // rather than the mtime approximation `stale_binary` gives. Set in each
    // resolution branch below; left `None` (honest unknown) when the artifact
    // carries no provenance record.
    let mut resolved_provenance: Option<BuildProvenance> = None;
    // Full record of what resolution picked and why — published on the runner
    // so every caller (spawn response, `GET /runners`) can see WHICH path won.
    // Nothing reported the path before, which is precisely why a months-stale
    // binary served a healthy UI Bridge for a whole test iteration unnoticed.
    // Assigned exactly once, in whichever resolution arm wins (the remaining
    // arm returns early), so it is deliberately left uninitialized here rather
    // than seeded with a `None` nothing ever reads.
    let resolved_record: Option<ResolvedRunnerExe>;
    let source_exe = {
        let override_path = match &exe {
            StartExe::Pinned(pin) => Some(pin.clone()),
            StartExe::Prepared(_) => None,
            StartExe::Resolve => managed.source_exe_override.read().await.clone(),
        };
        match override_path {
            Some(p) if p.exists() => {
                info!(
                    "Runner '{}' pinned to source exe override {:?}",
                    managed.config.name, p
                );
                // The pins are a `use_lkg: true` spawn's `source_exe_override`
                // and a primary restart's [`StartExe::Pinned`], both pointing
                // at an LKG exe, so the LKG record IS this exe's provenance —
                // but only claim that when the path actually points at the LKG
                // exe. A future pin aiming elsewhere must not silently inherit
                // the LKG's sha.
                let lkg_profile = lkg_profile_of(&state.config, &p);
                if let Some(profile) = lkg_profile {
                    if let Some(info) = state.build_pool.lkg_for(profile).read().await.as_ref() {
                        resolved_provenance = Some(BuildProvenance {
                            sha: info.sha.clone(),
                            source: info.source,
                            built_from: p.to_string_lossy().to_string(),
                            built_at: info.built_at.to_rfc3339(),
                        });
                    }
                }
                resolved_record = Some(ResolvedRunnerExe {
                    mtime: file_mtime(&p),
                    path: p.clone(),
                    origin: ExeOrigin::PinnedOverride,
                    provenance: resolved_provenance.clone(),
                    unverified_warning: None,
                    // A pin names its profile only when it is an LKG; any
                    // other pin is taken to be the runner's own profile.
                    profile: lkg_profile
                        .unwrap_or_else(|| state.config.runner_profile(&managed.config)),
                    profile_fallback: None,
                });
                p
            }
            Some(p) => {
                // Hard-fail: the caller explicitly pinned this runner to a
                // specific binary (typically the LKG via spawn-test
                // {use_lkg: true}). Silently falling back to slot resolution
                // would launch a different binary while the response keeps
                // claiming `used_lkg: true`, which is exactly the kind of
                // staleness the LKG path is meant to *prevent*.
                return Err(SupervisorError::Process(format!(
                    "Runner '{}' was pinned to source exe override {:?} but the file is missing. The LKG dir may have been wiped between the spawn-time check and process start; rebuild to repopulate.",
                    managed.config.name, p
                )));
            }
            None => {
                // Provenance gate (Phase 3): refuse to deploy a slot exe whose
                // provenance positively says it was built from a foreign
                // override tree, for any NON-temp runner. This is the single
                // funnel for manual start, restart, and the `--watchdog`
                // boot auto-start — one wire-in covers every path. Temp
                // runners are permissive (they exist to run foreign refs).
                //
                // SINGLE PICK: resolution and the gate share one
                // `resolve_source_exe_with_slot` call, so the slot the gate
                // evaluates IS the slot whose exe gets deployed. (The previous
                // shape ran `pick_slot_for_resolution` for the gate and then
                // re-picked inside `resolve_source_exe`; a build succeeding
                // between the two picks — and a fresh OVERRIDE build is
                // exactly what moves `last_successful_slot` — could deploy a
                // slot the gate never saw.)
                let is_temp = is_temp_runner(&managed.config.id);
                // The profile threads from the config: `dev` for temp/named
                // runners (unchanged), the configured profile for the primary.
                let profile = state.config.runner_profile(&managed.config);
                // An optimized primary arrives with its artifact prepared
                // (`primary_start`), built if it had to be. With none prepared,
                // or one that has gone since, this resolves the same profile
                // and never builds: the lifecycle lock is held here.
                let mut resolved = match exe {
                    StartExe::Prepared(prepared) if prepared.path.exists() => prepared,
                    _ => resolve_source_exe_detailed(state, profile).await?,
                };
                match resolved.origin {
                    ExeOrigin::Slot(picked_id) => {
                        // Same single pick the gate evaluates, so the recorded
                        // provenance always describes the exe actually deployed.
                        resolved_provenance = resolved.provenance.clone();
                        if let Some(StartProvenanceWarning(msg)) =
                            start_provenance_gate(is_temp, picked_id, resolved.provenance.as_ref())?
                        {
                            warn!("{}", msg);
                            state
                                .logs
                                .emit(LogSource::Supervisor, LogLevel::Warn, msg)
                                .await;
                        }
                    }
                    // Non-pool artifact (preference 3) — no slot, and in
                    // practice no provenance sidecar either: the most-unknown
                    // binary in the system. Unknown here reads as REFUSE, not
                    // as "fine": this is the artifact that spawned a 54-day-old
                    // runner which came up healthy and made a whole
                    // `spawn-test {rebuild:false}` iteration measure the wrong
                    // code. Two explicit opt-ins keep the "whatever exists"
                    // case available, and both state the staleness.
                    ExeOrigin::CargoTargetDir(_) | ExeOrigin::AdoptedLocalBuild(_) => {
                        let allow = *managed.allow_unverified_exe.read().await
                            || allow_unverified_exe_env();
                        match unverified_exe_gate(allow, &resolved)? {
                            ExeIdentityVerdict::Verified => {
                                resolved_provenance = resolved.provenance.clone();
                            }
                            ExeIdentityVerdict::AllowedByOptIn(msg) => {
                                warn!("{}", msg);
                                state
                                    .logs
                                    .emit(LogSource::Supervisor, LogLevel::Warn, msg.clone())
                                    .await;
                                resolved.unverified_warning = Some(msg);
                                resolved_provenance = resolved.provenance.clone();
                            }
                        }
                    }
                    // The primary's own build dir is a supervisor build: the
                    // same posture as a slot.
                    ExeOrigin::PrimaryBuildDir(_) => {
                        resolved_provenance = resolved.provenance.clone();
                        if let Some(StartProvenanceWarning(msg)) = start_provenance_gate(
                            is_temp,
                            crate::build_profile::PRIMARY_BUILD_SLOT_ID,
                            resolved.provenance.as_ref(),
                        )? {
                            warn!("{}", msg);
                            state
                                .logs
                                .emit(LogSource::Supervisor, LogLevel::Warn, msg)
                                .await;
                        }
                    }
                    // An LKG holds only vouched builds by construction.
                    ExeOrigin::LkgFallback(_) => {
                        resolved_provenance = resolved.provenance.clone();
                    }
                    // `resolve_source_exe_detailed` never yields a pinned
                    // override — that arm is handled above, from the per-runner
                    // `source_exe_override`.
                    ExeOrigin::PinnedOverride => {}
                }
                let path = resolved.path.clone();
                resolved_record = Some(resolved);
                path
            }
        }
    };
    // Say which path won, every time. The stale-spawn incident survived a full
    // manual-test iteration because no log line and no response field named the
    // binary's directory.
    if let Some(record) = &resolved_record {
        info!(
            "Runner '{}' source exe resolved: {} (origin {}, profile {}, mtime {}, identity {})",
            managed.config.name,
            record.path.display(),
            record.origin.label(),
            record.profile,
            record.mtime_rfc3339().as_deref().unwrap_or("(unreadable)"),
            record.identity_label(),
        );
    }
    // The profile of what is about to run. Decides the copy's directory, so a
    // copy always sits in the dir of the profile it holds.
    let resolved_profile = resolved_record
        .as_ref()
        .map(|r| r.profile)
        .unwrap_or_else(|| state.config.runner_profile(&managed.config));
    // Publish before the (fallible) copy+spawn below: the provenance describes
    // the artifact we RESOLVED, which is a fact regardless of whether the
    // subsequent copy or process start succeeds — and a failed start is exactly
    // when an operator most wants to know which binary was about to run.
    *managed.build_provenance.write().await = resolved_provenance;
    *managed.resolved_exe.write().await = resolved_record;

    // All runners use a copy of the exe to avoid locking the build artifact.
    // This allows cargo build to succeed while any runner is running.
    //
    // The copy is `copy_executable`'s. On Unix a child `cp` writes a temp file
    // that is renamed over the copy path, so no thread of this process that
    // forks meanwhile can hand its child a write descriptor on the inode this
    // start execs (`ETXTBSY`, "Text file busy"), and a prior copy a lost
    // instance still runs is replaced by the rename rather than written in
    // place.
    //
    // The first copy can fail when a previous instance of this runner died
    // with the supervisor losing its PID — Windows will hold the prior copy
    // open until the OS releases the handle. Try to remove the stale copy
    // and retry once; that is for Windows and for real failures, since a Unix
    // copy is never refused for a running prior copy. If that still fails,
    // fail the spawn rather than fall back to running directly from
    // `source_exe` (the slot binary).
    //
    // Why we never fall back to source_exe: it leaves a process running
    // out of `target-pool/slot-{k}/debug/qontinui-runner.exe`, locking the
    // slot for every future cargo build. If the supervisor then loses the
    // PID, the slot becomes permanently unbuildable until the OS process
    // is killed externally — exactly the deadlock this code is meant to
    // prevent. A clean failure here surfaces the underlying problem
    // (locked previous copy, disk full, AV) instead of silently producing
    // a worse failure mode later.
    let exe_path = {
        let copy_path = state
            .config
            .runner_exe_copy_path_for(&managed.config, resolved_profile);
        // Ensure the copy target's parent dir exists. Supervisor-managed trees
        // only ever materialize `target-pool/`; a tree that has never had a
        // default `cargo build` won't have `target/debug/`, so the copy below
        // would fail with `os error 3` (path not found) and 500 the spawn.
        // Create it up-front, propagating any failure as the same
        // `SupervisorError::Process` kind the copy failure would produce.
        if let Some(parent) = copy_path.parent() {
            if let Err(e) = std::fs::create_dir_all(parent) {
                return Err(SupervisorError::Process(format!(
                    "Failed to create runner exe copy directory {:?} for '{}': {}",
                    parent, managed.config.name, e
                )));
            }
        }
        match copy_executable(&source_exe, &copy_path) {
            Ok(_) => {
                info!(
                    "Copied runner exe for '{}' to {:?}",
                    managed.config.name, copy_path
                );
                copy_path
            }
            Err(first_err) => {
                warn!(
                    "Initial copy of runner exe for '{}' failed: {} — \
                     attempting to remove stale copy and retry",
                    managed.config.name, first_err
                );
                let _ = std::fs::remove_file(&copy_path);
                match copy_executable(&source_exe, &copy_path) {
                    Ok(_) => {
                        info!(
                            "Copied runner exe for '{}' to {:?} on retry",
                            managed.config.name, copy_path
                        );
                        copy_path
                    }
                    Err(retry_err) => {
                        return Err(SupervisorError::Process(format!(
                            "Failed to copy runner exe for '{}' from {:?} to {:?}: \
                             initial error: {}; retry error: {}. \
                             Refusing to run directly from the build slot — that \
                             would lock the slot for future builds. Resolve the \
                             copy-target lock (likely a prior runner instance the \
                             supervisor lost track of) and retry.",
                            managed.config.name, source_exe, copy_path, first_err, retry_err
                        )));
                    }
                }
            }
        }
    };

    // Deploy the sidecars the runner resolves beside its own exe — the
    // `qontinui-shim` identity stub and the `qontinui-pr` session CLI — next
    // to the exe copy, in lockstep with the exe itself. The runner
    // materializes both into every terminal's identity shim dir from
    // `current_exe().parent()`, so a runner started without a fresh sidecar
    // propagates a stale stub (2026-07-03 incident) or a 0-byte placeholder
    // CLI (plan 2026-09-27-qontinui-pr-zero-byte-sidecar-placeholder-published-
    // as-session-cli) into every terminal. FAIL-OPEN: a missing, zero-length or
    // uncopyable sidecar logs one WARN naming it and never fails the start.
    for sidecar in crate::build_monitor::RUNNER_SIDECARS
        .iter()
        .filter(|s| s.deployed_beside_runner)
    {
        let outcome = deploy_sidecar(&source_exe, &exe_path, sidecar.filename);
        report_sidecar_deploy(
            state,
            &managed.config.name,
            sidecar.bin,
            sidecar.consequence,
            SidecarAbsence::Warn,
            outcome,
        )
        .await;
    }

    // Deploy the git credential helper beside the copy too: the runner finds
    // it only via `current_exe().parent()`, and a per-runner copy directory
    // (Temp/Named) holds nothing else. A build slot does not build the helper,
    // so when the source exe's dir lacks a non-empty one, fall back to the
    // resolved non-pool `target/debug/` — the dir the old flat copies lived
    // in, and so the helper those runners used to see. Optional in the runner
    // (it skips the install when absent), so a miss is logged at info, not
    // warned.
    {
        // The resolved profile's local build dir, then the dev one: an
        // optimized primary's sidecar build carries the helper beside its
        // exe, but an LKG or adopted start may not, and a dev `target/debug/`
        // helper serves every profile.
        let local_build_exe = state.config.runner_exe_path(resolved_profile);
        let dev_build_exe = state.config.runner_exe_path(RunnerBuildProfile::Dev);
        let helper_source = [
            source_exe.as_path(),
            local_build_exe.as_path(),
            dev_build_exe.as_path(),
        ]
        .into_iter()
        .find(|exe| {
            exe.parent().is_some_and(|d| {
                crate::build_monitor::SidecarFile::inspect(&d.join(GIT_CREDENTIAL_EXE_FILENAME))
                    .is_present()
            })
        })
        .unwrap_or(source_exe.as_path());
        let outcome = deploy_sidecar(helper_source, &exe_path, GIT_CREDENTIAL_EXE_FILENAME);
        report_sidecar_deploy(
            state,
            &managed.config.name,
            "qontinui-git-credential",
            "the runner will skip installing its git credential helper",
            SidecarAbsence::Info,
            outcome,
        )
        .await;
    }

    info!(
        "Starting runner '{}' in exe mode from {:?} on port {}",
        managed.config.name, exe_path, managed.config.port
    );

    // Isolation is chosen AT CONSTRUCTION: neither tokio's nor std's `Command`
    // can change its program afterwards. On Linux a user-owned runner's program
    // is `systemd-run --user --scope … -- <exe>`, which passes the env, cwd,
    // stdio and process group set below through to the runner it execs (so the
    // pid `spawn()` returns is the runner's); everything else spawns the exe
    // directly. Plan 2026-11-04-linux-dev-supervisor-dies-with-its-launcher-
    // and-orphans-its-temp-runners, Phase 1b.
    let (mut cmd, isolation, probe) = crate::process::systemd_scope::isolation_command(
        &managed.config.kind(),
        &managed.config.id,
        &exe_path,
    )
    .await;
    if let Some(probe) = probe {
        *state.runner_isolation_probe.write().await = Some(probe);
    }
    // A user-owned runner that could not be scoped out is spawned unscoped only
    // where that cannot kill it: never inside this supervisor's OWN service
    // (whose cgroup dies with it, crash included), and never when that cannot
    // be read.
    if let crate::process::systemd_scope::Isolation::Unscoped(_) = &isolation {
        let own = crate::process::systemd_scope::own_unit(std::path::Path::new("/proc")).await;
        if let Some(why) = crate::process::systemd_scope::unscoped_spawn_refusal(
            &isolation,
            &own,
            std::process::id(),
        ) {
            let msg = format!(
                "Runner '{}' did NOT start: {why}. It was not started unscoped; start it again \
                 once the cause above is resolved.",
                managed.config.name
            );
            error!("{}", msg);
            state
                .logs
                .emit(LogSource::Supervisor, LogLevel::Error, msg.clone())
                .await;
            return Err(SupervisorError::Process(msg));
        }
    }
    cmd.current_dir(&state.config.project_dir)
        // Never the supervisor's own stdin: a runner leads its own process
        // group on Unix (below), so if the supervisor runs in a terminal's
        // foreground the runner is a BACKGROUND group there, and any read of an
        // inherited tty would stop it with SIGTTIN.
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // The supervisor inherits Claude Code's topology markers from whatever
        // session launched it, and would pass them to every runner and every
        // `claude` those runners spawn — so top-level sessions would claim to
        // be somebody's child forever. `ExtraEnv` runs last (see
        // `env_forwarders::default_env_forwarders`), so a caller can still
        // re-inject a marker via `POST /runners/spawn-test {extra_env:{...}}`
        // to deliberately test the marked-child case.
        .strip_inherited_claude_markers()
        .env("QONTINUI_PORT", managed.config.port.to_string());

    // QONTINUI_API_URL policy (plan 2026-07-08). Decision factored into the pure
    // `resolve_child_api_url` helper so the primary/secondary/explicit branches
    // are unit-testable without spawning a process.
    if let Some(api_url) = resolve_child_api_url(
        std::env::var("QONTINUI_API_URL").ok(),
        managed.config.kind().is_primary(),
    ) {
        cmd.env("QONTINUI_API_URL", api_url);
    }

    if let Ok(tier) = std::env::var("QONTINUI_RUNNER_TIER") {
        cmd.env("QONTINUI_RUNNER_TIER", tier);
    }

    // Windows-only creation flags: detach from console (no flash window) +
    // own process group (so the supervisor can send Ctrl-Break for graceful
    // shutdown without killing siblings).
    #[cfg(windows)]
    {
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW);
    }
    // The Unix counterpart: the runner leads its own process group, so
    // `kill_by_pid_tree`'s `kill(-pid, …)` reaches its whole tree (panes,
    // helpers) — the shutdown sweep and every stop path rely on it. Nothing in
    // the supervisor signals its OWN group expecting runners to receive it.
    #[cfg(not(windows))]
    crate::process::unix_kill::lead_own_process_group(&mut cmd);

    // A supervisor launched from inside a subject's session inherits that
    // subject's QONTINUI_INSTANCE_ROOT and every location under it (children of
    // a subject do, by design). The primary must run under neither: under the
    // root it would exit 78 on port 9876, and with the locations it would run
    // on the SUBJECT's pairing, settings and cluster — deleted at its teardown.
    if managed.config.kind().is_primary() {
        drop_inherited_subject_env(&mut cmd, std::env::var_os(instance_root::INSTANCE_ROOT_ENV));
    }

    // Inline non-forwarder env vars. Test-auto-login credentials are pulled
    // by `TestAutoLoginEnv` below and apply to every supervisor-spawned
    // runner — primary included — for the rationale documented on the
    // forwarder type.
    //
    // Non-primary runners additionally get `QONTINUI_INSTANCE_NAME` to skip
    // the scheduler and `QONTINUI_PRIMARY_PORT` so they can proxy process
    // commands to the primary.
    if !managed.config.kind().is_primary() {
        // Find the primary runner's port for process log proxying. The
        // runner's `process_capture::primary_proxy::is_secondary()` requires
        // BOTH env vars to be set, so leaving the port unset would cause every
        // secondary to silently behave as a primary (re-introducing the
        // wrappers-dir contention this var was added to fix).
        let primary_port = primary_runner_port(state).await;

        // The rest of the block is `apply_non_primary_instance_env` so it can
        // be asserted as a WHOLE against a real `Command` in tests — see that
        // function for the per-var rationale.
        apply_non_primary_instance_env(
            &mut cmd,
            &state.config.ambient_user_dirs,
            &managed.config,
            primary_port,
        )?;
    }

    // Apply the registered env forwarders. Order is load-bearing — see
    // `process::env_forwarders` for the per-forwarder rationale. Adding a
    // new forwarder is one struct + one registration line in
    // `default_env_forwarders`, replacing the previous five-place edit
    // (forwarder fn + two cfg-gated call sites + state.rs storage).
    for forwarder in env_forwarders::default_env_forwarders() {
        debug!(
            "applying env forwarder '{}' for runner '{}'",
            forwarder.name(),
            managed.config.name
        );
        forwarder.apply(&mut cmd, state, managed).await;
    }

    // Linux temp runners need a display, and GTK's own failure without one is
    // a panic that names nothing actionable. Judged AFTER every forwarder
    // (`ExtraEnv` included), so it sees the final values the child would get.
    if let Some(refusal) = env_forwarders::display_refusal_for_command(&cmd, &managed.config) {
        warn!("{}", refusal);
        state
            .logs
            .emit(LogSource::Supervisor, LogLevel::Error, refusal.clone())
            .await;
        return Err(SupervisorError::NoDisplay(refusal));
    }

    // `PanicLogEnv` stashed the resolved per-runner panic-log path on
    // `managed.panic_log_dir` while applying — read it back so
    // `monitor_runner_process_exit` can find `runner-panic.log` after a
    // non-zero exit. Cloning out keeps the lock held for the minimum span.
    let panic_log_dir = managed.panic_log_dir.read().await.clone();

    // The second read of the shutdown latch (the first is on entry to
    // `start_managed_runner`): everything since then — the exe copy, the env
    // forwarders, a Linux scope probe — can take seconds, and the shutdown
    // sweep must find every temp runner it is going to orphan otherwise.
    if refuses_start_at_shutdown(state, &managed.config.kind(), crash_restart) {
        return Err(SupervisorError::ShuttingDown(managed.config.id.clone()));
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| SupervisorError::Process(format!("Failed to spawn exe: {}", e)))?;

    // A scoped spawn is a start only once it has LANDED in its unit. A scope
    // start that never execs, or hangs pending, is a FAILED start: the pending
    // `systemd-run` is killed and the failure reported. It is never re-spawned
    // unscoped — that would put a user-owned runner back into the supervisor's
    // reapable cgroup without anyone deciding to.
    if let crate::process::systemd_scope::Isolation::Scoped(unit) = isolation.clone() {
        let bound = crate::process::systemd_scope::landing_timeout();
        match crate::process::systemd_scope::await_scope_landing(
            &mut child,
            std::path::Path::new("/proc"),
            &unit,
            bound,
            crate::process::systemd_scope::LANDING_POLL_INTERVAL,
        )
        .await
        {
            crate::process::systemd_scope::LandingOutcome::Landed => {
                info!(
                    "Runner '{}' landed in its own systemd scope {}",
                    managed.config.name, unit
                );
            }
            crate::process::systemd_scope::LandingOutcome::ExitedBeforeLanding(reason) => {
                // A FAILED start, like the two shapes below: the process is
                // already dead, so nothing user-owned is left in the
                // supervisor's cgroup, and it is never retried unscoped. Reap
                // it and name what it said — when `systemd-run` could not
                // start the scope, its own error is on this stderr pipe.
                let (status, stderr_tail) =
                    crate::process::systemd_scope::reap_with_stderr_tail(&mut child).await;
                let msg = format!(
                    "Runner '{}' did NOT start: it exited before its systemd scope landing was \
                     confirmed — {}. Exit: {}. stderr (tail): {}. It was not retried unscoped.",
                    managed.config.name, reason, status, stderr_tail
                );
                error!("{}", msg);
                state
                    .logs
                    .emit(LogSource::Supervisor, LogLevel::Error, msg.clone())
                    .await;
                return Err(SupervisorError::Process(msg));
            }
            crate::process::systemd_scope::LandingOutcome::Failed(reason) => {
                let msg = format!(
                    "Runner '{}' did NOT start: its systemd scope start failed — {}. It was not \
                     retried unscoped (that would put a user-owned runner in the supervisor's \
                     reapable cgroup).",
                    managed.config.name, reason
                );
                error!("{}", msg);
                state
                    .logs
                    .emit(LogSource::Supervisor, LogLevel::Error, msg.clone())
                    .await;
                return Err(SupervisorError::Process(msg));
            }
        }
    }

    Ok(SpawnResult {
        child,
        panic_log_dir,
        isolation,
    })
}

/// Whether a start of a runner of `kind` must be refused because the
/// supervisor is shutting down — only once the shutdown has latched, and then
/// for a TEMP runner (the ownership predicate the sweep uses), or, off Windows,
/// for a crash-watchdog restart of any kind (see `start_managed_runner`).
fn refuses_start_at_shutdown(
    state: &SharedState,
    kind: &qontinui_types::wire::runner_kind::RunnerKind,
    crash_restart: bool,
) -> bool {
    shutdown_has_latched(state)
        && (crate::process::job::should_assign_to_ephemeral_job(kind)
            || (crash_restart && cfg!(not(windows))))
}

/// Whether the supervisor's shutdown has latched.
fn shutdown_has_latched(state: &SharedState) -> bool {
    state
        .shutdown_latched
        .load(std::sync::atomic::Ordering::Acquire)
}

/// Default deadline for a newly-spawned runner to bind its HTTP API
/// before the supervisor declares the spawn a failure and kills the PID.
/// Override via `QONTINUI_SUPERVISOR_FIRST_HEALTHY_TIMEOUT_SECS`.
const DEFAULT_FIRST_HEALTHY_TIMEOUT_SECS: u64 = 90;
const FIRST_HEALTHY_POLL_INTERVAL_SECS: u64 = 3;

pub(crate) fn first_healthy_timeout_secs() -> u64 {
    std::env::var("QONTINUI_SUPERVISOR_FIRST_HEALTHY_TIMEOUT_SECS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|n| *n > 0)
        .unwrap_or(DEFAULT_FIRST_HEALTHY_TIMEOUT_SECS)
}

/// Outcome of one poll tick of the first-healthy watchdog. Extracted as a
/// pure decision so the priority rules can be asserted by unit tests
/// without spinning up a process, HTTP server, or SharedState.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FirstHealthyDecision {
    /// Exit quietly: the pid moved on or `running` went false. That may be the exit
    /// monitor reaping the process, or a stop, or for a primary only a silent
    /// `/health` (see [`watch_first_healthy`]).
    Abandon,
    /// HTTP /health responded; record success and exit.
    Healthy,
    /// Deadline passed and still no /health response; kill the PID.
    Kill,
    /// None of the above; sleep one poll interval and retry.
    Wait,
}

/// Decide what the watchdog should do this tick. Priority is intentional:
///   1. Abandon — no longer ours to act on (see [`FirstHealthyDecision::Abandon`]).
///   2. Healthy — responding wins even if the deadline just passed
///      (avoids a pointless kill on a runner that made it just in time).
///   3. Kill — deadline passed and still unresponsive.
///   4. Wait — not yet past deadline, keep polling.
fn decide_first_healthy(
    still_tracked: bool,
    api_responding: bool,
    deadline_passed: bool,
) -> FirstHealthyDecision {
    if !still_tracked {
        return FirstHealthyDecision::Abandon;
    }
    if api_responding {
        return FirstHealthyDecision::Healthy;
    }
    if deadline_passed {
        return FirstHealthyDecision::Kill;
    }
    FirstHealthyDecision::Wait
}

/// Outcome of the post-kill port-confirmation reap inside
/// [`stop_runner_by_id`]. Extracted as a pure decision so the escalation
/// ladder (plain kill → tree kill → kill-by-port) can be asserted by unit
/// tests without spawning a process or touching a real port.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StopReapOutcome {
    /// The port is free (or never had a known holder) — the stop is
    /// confirmed and may return success.
    Confirmed,
    /// The port is still held — escalate by killing the holder's whole
    /// process tree, then re-confirm.
    EscalateTree,
    /// Tree-kill already attempted and the port is still held — escalate to
    /// a blind kill-by-port (kills whatever holds the port regardless of
    /// PID), then re-confirm.
    EscalatePort,
    /// Both kill escalations were tried and the port is still held — take
    /// no further action, wait one bounded backoff, and re-confirm once
    /// more. Covers a kill that landed but whose socket teardown is slow to
    /// be reflected by the OS.
    RetryAfterBackoff,
    /// Every escalation (and the backoff retry) was tried and the port is
    /// still in use — the stop must NOT report success.
    StillHeld,
}

/// One kill primitive the stop reap can run. Named so the ladder's choice is
/// a value a test can read, not only code it has to scan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReapKill {
    /// `kill_by_pid_tree` on the tracked PID: its child tree / process group.
    TrackedPidTree,
    /// `kill_by_pid_tree` on a listener the registry never tracked.
    UntrackedListenerTree,
    /// `kill_by_port`: on Unix it tree-kills each listener (`-(pgid)`).
    PortTree,
    /// `kill_listeners_by_port`: a plain per-PID kill of each listener,
    /// never a group or tree kill.
    ListenersOnly,
}

impl ReapKill {
    /// Does this primitive signal anything beyond the listener itself?
    #[cfg(test)]
    pub(crate) fn reaches_beyond_the_listener(self) -> bool {
        !matches!(self, ReapKill::ListenersOnly)
    }
}

/// Why the tree rung records itself as not run under a handoff.
const HANDOFF_TREE_KILL_SKIPPED: &str = "skipped under handoff: a tree / process-group kill \
                                          would signal the holder processes the handoff keeps \
                                          alive";

/// The kill primitives an escalation step runs. Under a handoff only the
/// listener-only kill runs, at BOTH escalation steps: every other primitive
/// can reach the holder processes the handoff exists to keep.
fn reap_kills(outcome: StopReapOutcome, intent: CloseIntent) -> &'static [ReapKill] {
    match (outcome, intent) {
        (
            StopReapOutcome::EscalateTree | StopReapOutcome::EscalatePort,
            CloseIntent::HandoffHolders,
        ) => &[ReapKill::ListenersOnly],
        (StopReapOutcome::EscalateTree, CloseIntent::Kill) => {
            &[ReapKill::TrackedPidTree, ReapKill::UntrackedListenerTree]
        }
        (StopReapOutcome::EscalatePort, CloseIntent::Kill) => &[ReapKill::PortTree],
        _ => &[],
    }
}

/// Run one [`ReapKill`] and record what it actually did on the ledger.
async fn run_reap_kill(
    kill: ReapKill,
    port: u16,
    pid_to_kill: Option<u32>,
    no_target_why: &str,
    runner_name: &str,
    ledger: &mut StopLedger,
) {
    match kill {
        ReapKill::TrackedPidTree => match pid_to_kill {
            Some(pid) => {
                let killed = crate::process::proc_kill::kill_by_pid_tree(pid)
                    .await
                    .unwrap_or(false);
                ledger.ran(
                    StopStrategy::TreeKill,
                    format!("PID {} (+ child tree)", pid),
                    killed,
                );
            }
            None => ledger.no_target(StopStrategy::TreeKill, no_target_why.to_string()),
        },
        // Also catch a survivor whose PID we never tracked (orphan adopted on
        // a port we knew but no PID for). A probe that could not RUN is
        // UNKNOWN — never a kill; the next escalation step re-confirms anyway.
        ReapKill::UntrackedListenerTree => {
            match crate::process::proc_kill::find_pid_on_port(port).await {
                Ok(Some(live_pid)) if Some(live_pid) != pid_to_kill => {
                    let killed = crate::process::proc_kill::kill_by_pid_tree(live_pid)
                        .await
                        .unwrap_or(false);
                    ledger.ran(
                        StopStrategy::TreeKill,
                        format!("untracked listener PID {}", live_pid),
                        killed,
                    );
                }
                Ok(_) => {}
                Err(e) => warn!(
                    "Stop-reap escalation for runner '{}': listener probe on port {} failed \
                     ({}) — skipping the untracked-survivor kill",
                    runner_name, port, e
                ),
            }
        }
        // The listener probe could not answer, so the port-level kill had
        // nothing to aim at. Recording this as a NON-RUN is the whole point:
        // it is exactly the case the old fixed failure sentence misreported as
        // an attempted kill.
        ReapKill::PortTree => match crate::process::proc_kill::kill_by_port(port).await {
            Ok(killed) => ledger.ran(StopStrategy::KillByPort, format!("port {}", port), killed),
            Err(e) => ledger.no_target(
                StopStrategy::KillByPort,
                format!("listener probe could not answer: {}", e),
            ),
        },
        ReapKill::ListenersOnly => {
            match crate::process::proc_kill::kill_listeners_by_port(port).await {
                Ok(killed) => ledger.ran(
                    StopStrategy::KillByPort,
                    format!("port {} (listeners only, no group kill)", port),
                    killed,
                ),
                Err(e) => ledger.no_target(
                    StopStrategy::KillByPort,
                    format!("listener probe could not answer: {}", e),
                ),
            }
        }
    }
}

/// Extra bounded wait before the final re-confirmation of the stop reap
/// (see [`StopReapOutcome::RetryAfterBackoff`]).
const STOP_REAP_BACKOFF_SECS: u64 = 4;

/// Decide the next reap action given the current attempt index and whether
/// the port is still in use.
///
/// `attempt` is 0-based and counts escalations already performed:
///   * 0 → after the initial graceful + PID kill, port still held: tree-kill.
///   * 1 → after the tree-kill, port still held: blind kill-by-port.
///   * 2 → both escalations exhausted: one bounded backoff, then re-confirm.
///   * ≥3 → backoff retry exhausted too: give up (StillHeld).
///
/// A free port at any attempt short-circuits to `Confirmed`.
fn decide_stop_reap(attempt: u32, port_in_use: bool) -> StopReapOutcome {
    if !port_in_use {
        return StopReapOutcome::Confirmed;
    }
    match attempt {
        0 => StopReapOutcome::EscalateTree,
        1 => StopReapOutcome::EscalatePort,
        2 => StopReapOutcome::RetryAfterBackoff,
        _ => StopReapOutcome::StillHeld,
    }
}

// =============================================================================
// Crash-Only Ambient Watchdog
// =============================================================================

/// Exponential backoff before each auto-restart attempt within one rolling
/// crash window: 5s → 30s → 120s.
const CRASH_RESTART_BACKOFF_SECS: [u64; 3] = [5, 30, 120];

/// Maximum auto-restarts per rolling [`CRASH_RESTART_WINDOW_SECS`] window
/// before the watchdog disarms itself and demands an operator.
const CRASH_RESTART_MAX_PER_WINDOW: usize = 3;

/// Rolling window (seconds) over which [`CRASH_RESTART_MAX_PER_WINDOW`] is
/// evaluated, using `WatchdogState::crash_history` timestamps.
const CRASH_RESTART_WINDOW_SECS: i64 = 30 * 60;

/// `disabled_reason` set when the crash-loop guard trips. `enabled` stays
/// true so the operator's intent remains visible — the reason field is what
/// blocks further restarts until an operator clears it (via
/// `POST /runners/{id}/watchdog {reset_attempts: true}`).
pub const CRASH_LOOP_DISABLED_REASON: &str = "crash loop — operator required";

/// Env kill-switch: `QONTINUI_SUPERVISOR_NO_CRASH_RESTART=1` disables all
/// crash-only auto-restarts without a rebuild or code change.
pub fn crash_restart_env_disabled() -> bool {
    std::env::var("QONTINUI_SUPERVISOR_NO_CRASH_RESTART")
        .map(|v| v == "1")
        .unwrap_or(false)
}

/// The single source of truth for whether crash-only auto-restart is globally
/// armed: the `--watchdog` CLI flag was set at launch AND the
/// `QONTINUI_SUPERVISOR_NO_CRASH_RESTART=1` kill-switch is not set. This is the
/// bit that actually gates [`maybe_crash_restart`] and is **independent** of
/// any per-runner [`crate::state::WatchdogState::enabled`] (which defaults
/// `true` for the primary). Surfaced in `/health` + `/runners` so
/// "watchdog enabled" can never imply protection that isn't there.
pub fn crash_restart_globally_armed(config: &crate::config::SupervisorConfig) -> bool {
    config.watchdog_enabled_at_start && !crash_restart_env_disabled()
}

/// Outcome of the crash-only watchdog decision for one observed exit.
/// Extracted as a pure function (like [`decide_first_healthy`] /
/// [`decide_stop_reap`]) so the priority, backoff, and rolling-window rules
/// can be asserted by unit tests without processes or SharedState.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CrashRestartDecision {
    /// Schedule an auto-restart after `delay_secs` of backoff. `attempt` is
    /// 1-based within the current rolling window (for the "attempt N/3" log).
    Restart { attempt: u32, delay_secs: u64 },
    /// Crash budget exhausted for the rolling window — set
    /// [`CRASH_LOOP_DISABLED_REASON`] and stop restarting.
    Disarm,
    /// The exit followed an operator stop request (`stop_requested` latched
    /// true) — never restart.
    SkipOperatorStop,
    /// The process exited cleanly (code 0) — a deliberate shutdown (window
    /// close, internal exit), not a crash.
    SkipCleanExit,
    /// Crash-restart is not globally armed (`--watchdog` absent, or the
    /// `QONTINUI_SUPERVISOR_NO_CRASH_RESTART=1` kill-switch is set).
    SkipNotArmed,
    /// Per-runner `WatchdogState.enabled` is false.
    SkipDisabled,
    /// The watchdog already disarmed itself (`disabled_reason` set) — an
    /// operator must reset it before restarts resume.
    SkipDisarmed,
}

/// Decide whether an observed runner exit warrants a crash auto-restart.
/// Priority is intentional: provenance and operator intent always win over
/// arming state, and the crash-loop guard is evaluated last so `Disarm`
/// only fires for an exit that would otherwise have restarted.
fn decide_crash_restart(
    stop_requested: bool,
    clean_exit: bool,
    globally_armed: bool,
    per_runner_enabled: bool,
    already_disarmed: bool,
    restarts_in_window: usize,
) -> CrashRestartDecision {
    if stop_requested {
        return CrashRestartDecision::SkipOperatorStop;
    }
    if clean_exit {
        return CrashRestartDecision::SkipCleanExit;
    }
    if !globally_armed {
        return CrashRestartDecision::SkipNotArmed;
    }
    if !per_runner_enabled {
        return CrashRestartDecision::SkipDisabled;
    }
    if already_disarmed {
        return CrashRestartDecision::SkipDisarmed;
    }
    if restarts_in_window >= CRASH_RESTART_MAX_PER_WINDOW {
        return CrashRestartDecision::Disarm;
    }
    CrashRestartDecision::Restart {
        attempt: restarts_in_window as u32 + 1,
        delay_secs: CRASH_RESTART_BACKOFF_SECS[restarts_in_window],
    }
}

// =============================================================================
// Serving Watchdog — liveness is per-route SERVING, not process-exists
// =============================================================================
//
// Plan `2026-09-03-runner-zombie-serving-watchdog`.
//
// The crash arm above is armed on process EXIT. Three times in nine days the
// primary runner's HTTP API stopped answering while the process stayed alive
// and kept its outbound work going, for 12 hours to 5 days, with
// `crash_restart_armed: true, restart_attempts: 0` throughout — an armed
// watchdog is not a recovery path for a process that never crashes. The
// supervisor detected every occurrence correctly and had no route from that
// signal to an actor permitted to use it.
//
// This is that route. It is deliberately narrower than the crash arm: it fires
// only when the supervisor's OWN process-subtree census finds zero live
// `claude` sessions under the runner — a zero census is the statement "there is
// nothing to destroy", made from evidence a wedged door cannot corrupt. Every
// prior plan's reason ("never destroy in-flight sessions") is preserved; what
// is removed is the UNCONDITIONAL refusal, which had turned "protect sessions"
// into "protect a process that has already lost them".

/// Maximum serving restarts per rolling [`SERVING_RESTART_WINDOW_SECS`] window
/// before the serving arm disarms itself.
///
/// No backoff ladder: the threshold IS the delay, and a recurrence inside the
/// window is the runner's accept-path leak, which a fourth restart does not fix.
const SERVING_RESTART_MAX_PER_WINDOW: usize = 3;

/// Rolling window for [`SERVING_RESTART_MAX_PER_WINDOW`].
const SERVING_RESTART_WINDOW_SECS: i64 = 24 * 60 * 60;

/// `serving_disabled_reason` set when the serving-loop guard trips. Distinct
/// from [`CRASH_LOOP_DISABLED_REASON`] so the two arms never mask each other.
pub const SERVING_LOOP_DISABLED_REASON: &str = "serving restart loop — operator required";

/// Env kill-switch: `QONTINUI_SUPERVISOR_NO_SERVING_RESTART=1`.
///
/// Separate from the crash arm's switch on purpose. The `--watchdog` CLI flag
/// is shared (one operator intent: "supervise the primary"); the kill-switches
/// are not, so an operator can disarm one arm without losing the other.
pub fn serving_restart_env_disabled() -> bool {
    std::env::var("QONTINUI_SUPERVISOR_NO_SERVING_RESTART")
        .map(|v| v == "1")
        .unwrap_or(false)
}

/// The global arm for serving restarts — the twin of
/// [`crash_restart_globally_armed`], sharing `--watchdog` and nothing else.
pub fn serving_restart_globally_armed(config: &crate::config::SupervisorConfig) -> bool {
    config.watchdog_enabled_at_start && !serving_restart_env_disabled()
}

/// Outcome of the serving watchdog decision for one escalating tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServingRestartDecision {
    /// Restart now, subject to the readiness gate (which consults the census).
    /// `attempt` is 1-based within the rolling window.
    Restart { attempt: u32 },
    /// Serving budget exhausted for the window — set
    /// [`SERVING_LOOP_DISABLED_REASON`] and stop.
    Disarm,
    /// Not the wedge class. `Responding`, `Stopped`, and — per Design decision
    /// 4 — `Unknown`, which is a runner that has NEVER answered: it has nothing
    /// to prove it is this failure mode, so it is alerted, never restarted.
    SkipNotWedged,
    /// Wedged, but not for long enough yet.
    SkipBelowThreshold,
    /// A temp runner. The max-age reaper owns those.
    SkipTempRunner,
    /// An operator is already stopping or restarting this runner.
    SkipOperatorIntent,
    /// A serving restart taken on an earlier tick has not returned yet.
    SkipInFlight,
    /// Not globally armed (`--watchdog` absent, or the kill-switch is set).
    SkipNotArmed,
    /// Per-runner `WatchdogState.enabled` is false.
    SkipDisabled,
    /// The serving arm already disarmed itself.
    SkipDisarmed,
    /// A respawn that has not answered during this spawn, and is either younger than
    /// the first-healthy budget or still tracked by its first-healthy watchdog
    /// ([`first_healthy_owns_boot`]). The budget half is the whole rule for a primary,
    /// whose watchdog stands down on its first tick; the tracked half applies to a
    /// temp or named runner. The serving restart, and the slot it would spend in the
    /// rolling window, wait.
    SkipInsideFirstHealthyBudget,
}

/// How long a runner's API has been silent, for the serving threshold: since its
/// last answer, or since this spawn started if that is later.
///
/// `last_seen_responding_at` survives a restart, so the stamp alone reads a primary
/// back from a 20-minute rebuild as 20 minutes silent about 30 s into its boot. A
/// booting runner's census is zero, so nothing later would stop that restart. Bounded
/// by the spawn, a boot gets the whole threshold, and a boot that really hangs still
/// reaches it. This only ever shortens the silence: a runner that answered during
/// this spawn counts from that answer, as `/runners` publishes it.
pub(crate) fn serving_silence_secs(
    liveness: crate::state::RunnerLiveness,
    started_at: Option<chrono::DateTime<chrono::Utc>>,
    now: chrono::DateTime<chrono::Utc>,
) -> u64 {
    match liveness {
        crate::state::RunnerLiveness::UnresponsiveSince(at) => {
            let since = started_at.map_or(at, |started| at.max(started));
            (now - since).num_seconds().max(0) as u64
        }
        _ => 0,
    }
}

/// Whether the first-healthy budget still covers this runner's boot: it has not
/// answered during this spawn, and either that spawn is younger than the budget or a
/// first-healthy watchdog is still tracking it (`watchdog_tracks_spawn`, the marker of
/// [`FirstHealthyTracking`]). Pure; the serving decision takes the answer.
///
/// `UnresponsiveSince` carries a previous boot's answer into a respawn from its first
/// tick, so the serving silence counts from the spawn ([`serving_silence_secs`]) and
/// nothing else compared it with the budget. With the budget above the serving
/// threshold, the serving restart would take a runner still inside its boot, and spend
/// one of the window's restarts, before the first-healthy watchdog had ruled on it.
pub(crate) fn first_healthy_owns_boot(
    liveness: crate::state::RunnerLiveness,
    started_at: Option<chrono::DateTime<chrono::Utc>>,
    now: chrono::DateTime<chrono::Utc>,
    budget_secs: u64,
    watchdog_tracks_spawn: bool,
) -> bool {
    let crate::state::RunnerLiveness::UnresponsiveSince(at) = liveness else {
        return false;
    };
    if answered_during_spawn(Some(at), started_at) {
        return false;
    }
    let budget = i64::try_from(budget_secs).unwrap_or(i64::MAX);
    watchdog_tracks_spawn
        || started_at.is_some_and(|started| (now - started).num_seconds() < budget)
}

/// How long a runner that has NEVER answered during this boot has been silent:
/// since the boot's `started_at` (its spawn, or its adoption). `None` where no
/// start is recorded, because then nothing was measured; never a made-up 0.
///
/// [`serving_silence_secs`] answers 0 for anything but `UnresponsiveSince`,
/// which is right for the restart decision (an `Unknown` runner is never
/// restarted) and false as a report of how long the runner has been silent.
pub(crate) fn never_answered_silence_secs(
    started_at: Option<chrono::DateTime<chrono::Utc>>,
    now: chrono::DateTime<chrono::Utc>,
) -> Option<u64> {
    started_at.map(|started| (now - started).num_seconds().max(0) as u64)
}

/// Whether the runner's API has answered during its current spawn.
///
/// `last_seen_responding_at` is never cleared, so a respawn that never answers
/// still carries the previous boot's stamp and reads `UnresponsiveSince`, which
/// renders `wedged`. This tells that respawn apart from a runner that answered
/// and then went silent. With no spawn recorded (`started_at` unset, as for an
/// adopted runner) the stamp can only be this process's, so it counts.
pub(crate) fn answered_during_spawn(
    last_seen_responding_at: Option<chrono::DateTime<chrono::Utc>>,
    started_at: Option<chrono::DateTime<chrono::Utc>>,
) -> bool {
    // One definition of "this boot answered" (`state::answered_since`). Where
    // it is UNKNOWN (no spawn recorded) this alerting predicate counts any
    // stamp, which can only be this process's.
    crate::state::answered_since(last_seen_responding_at, started_at)
        .unwrap_or(last_seen_responding_at.is_some())
}

/// How often a pre-bind hang alert repeats for one spawn: the escalation loop's
/// re-escalation interval (150 ticks of 2 s).
pub(crate) const PREBIND_REALERT_SECS: i64 = 300;

/// Whether a pre-bind hang alert is due. Pure.
///
/// Due once the newest spawn is alive, has not answered, and has been up for the
/// first-healthy budget, then again every [`PREBIND_REALERT_SECS`] while that
/// stays true. A new spawn starts over, because `last_alert` names the spawn it
/// was sent for.
pub(crate) fn prebind_alert_due(
    spawn_up: bool,
    answered_this_spawn: bool,
    boot_secs: u64,
    budget_secs: u64,
    started_at: chrono::DateTime<chrono::Utc>,
    last_alert: Option<(chrono::DateTime<chrono::Utc>, chrono::DateTime<chrono::Utc>)>,
    now: chrono::DateTime<chrono::Utc>,
) -> bool {
    if !spawn_up || answered_this_spawn || boot_secs < budget_secs {
        return false;
    }
    match last_alert {
        Some((spawn, at)) if spawn == started_at => {
            (now - at).num_seconds() >= PREBIND_REALERT_SECS
        }
        _ => true,
    }
}

/// Alert on a user-managed runner that is alive on its newest spawn, has not
/// answered during it, and does not hold its port, past the first-healthy
/// budget. Called from the health-cache loop when the port is not held and the
/// API is silent.
///
/// Nothing else reports this shape: the escalation loop (and so the serving
/// watchdog) needs a held port, and the first-healthy watchdog stands down once
/// the health cache lowers `running`. It alerts and never restarts or kills: a
/// slow cold boot looks the same, and killing one would read as a crash and spend
/// the crash arm's budget. The process check reads the spawn ring
/// ([`pid_of_newest_spawn_if_up`]), not `running`, which the health cache rewrites
/// from the probe.
pub async fn maybe_alert_prebind_hang(state: &SharedState, managed: &Arc<ManagedRunner>) {
    use crate::diagnostics::ServingEvent;

    let now = chrono::Utc::now();
    let (started_at, last_seen, stop_requested) = {
        let r = managed.runner.read().await;
        (r.started_at, r.last_seen_responding_at, r.stop_requested)
    };
    let Some(started) = started_at else { return };
    if stop_requested || answered_during_spawn(last_seen, started_at) {
        return;
    }
    let boot_secs = (now - started).num_seconds().max(0) as u64;
    let budget_secs = first_healthy_timeout_secs();
    if boot_secs < budget_secs {
        return;
    }
    let spawn_pid = pid_of_newest_spawn_if_up(started_at, &*managed.recent_spawns.read().await);
    let due = {
        let mut wd = managed.watchdog.write().await;
        let due = prebind_alert_due(
            spawn_pid.is_some(),
            false,
            boot_secs,
            budget_secs,
            started,
            wd.last_prebind_alert,
            now,
        );
        if due {
            wd.last_prebind_alert = Some((started, now));
        }
        due
    };
    if !due {
        return;
    }

    let runner_name = &managed.config.name;
    let port = managed.config.port;
    let msg = format!(
        "runner '{runner_name}' (port {port}, pid {spawn_pid:?}) has been alive for {boot_secs}s on the spawn started {started}, has not answered its HTTP API during it, and does not hold its port (first-healthy budget {budget_secs}s). It may be hung before its listener binds, or only slow to boot. Alerting, not restarting: no watchdog acts on a runner that does not hold its port."
    );
    warn!("{}", msg);
    state
        .logs
        .emit(LogSource::Supervisor, LogLevel::Error, msg)
        .await;
    emit_serving_event(
        state,
        &managed.config.id,
        port,
        spawn_pid,
        Some(boot_secs),
        ServingEvent::NeverBoundSinceSpawn,
        None,
        Some(format!(
            "never-bound-since-spawn; spawn started {started}, budget {budget_secs}s"
        )),
    )
    .await;
}

/// Decide whether a wedged runner warrants a serving restart. Pure.
///
/// Priority mirrors [`decide_crash_restart`]: classification and operator
/// intent first, arming next, the loop guard last, so `Disarm` only fires for a
/// wedge that would otherwise have restarted.
///
/// `silent_for_secs` is [`serving_silence_secs`] — **never a tick count.** The
/// health-cache loop is not 2 s per tick when `health_cache_notify` fires an
/// immediate refresh.
///
/// `boot_in_first_healthy_budget` is [`first_healthy_owns_boot`]. It sits just before
/// the loop guard, so a boot the first-healthy budget still covers neither restarts nor
/// disarms the arm.
#[allow(clippy::too_many_arguments)]
pub fn decide_serving_restart(
    liveness: crate::state::RunnerLiveness,
    silent_for_secs: u64,
    threshold_secs: u64,
    kind: &qontinui_types::wire::runner_kind::RunnerKind,
    stop_requested: bool,
    restart_requested: bool,
    in_flight: bool,
    globally_armed: bool,
    per_runner_enabled: bool,
    already_disarmed: bool,
    boot_in_first_healthy_budget: bool,
    restarts_in_window: usize,
) -> ServingRestartDecision {
    if !matches!(liveness, crate::state::RunnerLiveness::UnresponsiveSince(_)) {
        return ServingRestartDecision::SkipNotWedged;
    }
    if kind.is_temp() {
        return ServingRestartDecision::SkipTempRunner;
    }
    if stop_requested || restart_requested {
        return ServingRestartDecision::SkipOperatorIntent;
    }
    if in_flight {
        return ServingRestartDecision::SkipInFlight;
    }
    if silent_for_secs < threshold_secs {
        return ServingRestartDecision::SkipBelowThreshold;
    }
    if !globally_armed {
        return ServingRestartDecision::SkipNotArmed;
    }
    if !per_runner_enabled {
        return ServingRestartDecision::SkipDisabled;
    }
    if already_disarmed {
        return ServingRestartDecision::SkipDisarmed;
    }
    if boot_in_first_healthy_budget {
        return ServingRestartDecision::SkipInsideFirstHealthyBudget;
    }
    if restarts_in_window >= SERVING_RESTART_MAX_PER_WINDOW {
        return ServingRestartDecision::Disarm;
    }
    ServingRestartDecision::Restart {
        attempt: restarts_in_window as u32 + 1,
    }
}

/// Emit one serving-watchdog diagnostic event and — fire and forget — one coord
/// alert.
///
/// **The alert is never awaited on a decision path.** A coord outage must not
/// delay a restart by a single tick, so this spawns and returns; the
/// diagnostics ring and the operator log buffer are the durable record on this
/// box regardless of what coord does.
#[allow(clippy::too_many_arguments)]
async fn emit_serving_event(
    state: &SharedState,
    runner_id: &str,
    port: u16,
    pid: Option<u32>,
    silent_for_secs: Option<u64>,
    event: crate::diagnostics::ServingEvent,
    census: Option<serde_json::Value>,
    detail: Option<String>,
) {
    state
        .diagnostics
        .write()
        .await
        .emit(DiagnosticEventKind::ServingWatchdog {
            runner_id: runner_id.to_string(),
            event,
            pid,
            port,
            silent_for_secs,
            census: census.clone(),
            detail: detail.clone(),
        });

    // The alert follows the config's `ambient_coord`. A test drives
    // `maybe_serving_restart` directly with `Ignore`, so nothing is sent or
    // read; under `At` a stub, the base is the stub and
    // `DeviceSources::for_access` reads no `machine.json`, no seeded JWT and
    // mints nothing, so the alert carries no device identity.
    let access = state.config.ambient_coord.clone();
    let notice = crate::fleet::ServingWatchdogNotice {
        runner_id: runner_id.to_string(),
        event,
        pid,
        port,
        silent_for_secs,
        census_json: census,
        detail,
    };
    tokio::spawn(async move {
        match crate::fleet::notify_serving_watchdog(&access, &notice).await {
            Ok(outcome) => {
                debug!("serving watchdog alert delivered to coord: {outcome:?}");
            }
            Err(e) => {
                // A coord failure of any kind is a Warn and nothing else.
                warn!("serving watchdog alert could not reach coord: {e}");
            }
        }
    });
}

/// Whether a runner that holds its port and has never answered is worth an alert.
/// A spawn inside the first-healthy budget is not: it may simply still be booting, and
/// the first-healthy watchdog still answers for it. A cold boot that holds its port
/// past the first escalation, about 30 s in, would otherwise alert. Past the budget
/// that watchdog has killed it ([`alert_first_healthy_kill`]) or could not, and for a
/// primary whose `running` the health cache lowered it has stopped watching, so for a
/// port still held this alert is all that is left. An adopted runner has no such
/// budget, and neither does a spawn with no recorded start.
fn never_answered_alert_is_due(
    adopted: bool,
    started_at: Option<chrono::DateTime<chrono::Utc>>,
    now: chrono::DateTime<chrono::Utc>,
    first_healthy_budget: Duration,
) -> bool {
    adopted
        || started_at.is_none_or(|started_at| {
            (now - started_at).to_std().unwrap_or_default() >= first_healthy_budget
        })
}

/// Tell coord the first-healthy watchdog has killed a spawn. The kill closes the port,
/// so the escalation loop may never get to say so, and a named runner could wedge, die
/// and be crash-restarted in a loop that coord never hears of. Called only for a kill
/// that happened. Not for a runner a stop has latched on, which the operator ended.
/// "No answer" is the watchdog's own probes, each capped at 3 s, so a loaded box can
/// produce this for a runner that was only slow.
async fn alert_first_healthy_kill(
    state: &SharedState,
    managed: &Arc<ManagedRunner>,
    pid: u32,
    budget_secs: u64,
) {
    if managed.runner.read().await.stop_requested {
        return;
    }
    emit_serving_event(
        state,
        &managed.config.id,
        managed.config.port,
        Some(pid),
        Some(budget_secs),
        crate::diagnostics::ServingEvent::FirstHealthyKill,
        None,
        Some("no answer within the first-healthy budget".to_string()),
    )
    .await;
}

/// Whether the never-answered alert for the runner's current spawn goes out on this
/// tick. Both never-answered arms of [`maybe_serving_restart`] decide through this:
/// the runner never seen answering (`Unknown`), and a respawn that has not answered
/// during this spawn and reads `UnresponsiveSince` through an earlier boot's stamp.
///
/// Inside the first-healthy budget it never goes out ([`never_answered_alert_is_due`]).
/// Past it, on the loop's cadence (`should_alert`), and once more on the first tick
/// past the budget for a spawn no first-healthy watchdog is tracking and no stop has
/// latched on. The loop's cadence alerts at about 30 s and next at about 330 s. A spawn
/// the first-healthy watchdog still tracks is about to be killed, which alerts by
/// itself ([`alert_first_healthy_kill`]). One it has stopped tracking, a primary whose
/// flag the health cache lowered, would otherwise wait for the 330 s tick. A stop that
/// has latched is ending this spawn anyway. The once-past-the-budget alert is marked
/// per spawn on `WatchdogState::never_answered_alerted_spawn`, so it does not repeat.
/// "Tracked" is read off the watchdog's own marker
/// ([`crate::state::WatchdogState::first_healthy_tracks`], held by
/// [`FirstHealthyTracking`]), so a watchdog that has exited by a kill that failed, or by
/// an answer it saw before the health cache did, no longer holds the alert back.
async fn never_answered_alert_goes_out(
    managed: &ManagedRunner,
    adopted: bool,
    started_at: Option<chrono::DateTime<chrono::Utc>>,
    stop_requested: bool,
    should_alert: bool,
    now: chrono::DateTime<chrono::Utc>,
) -> bool {
    let due = never_answered_alert_is_due(
        adopted,
        started_at,
        now,
        Duration::from_secs(first_healthy_timeout_secs()),
    );
    let first_past_the_budget = due && !adopted && started_at.is_some() && !stop_requested && {
        let mut watchdog = managed.watchdog.write().await;
        let first = !watchdog.first_healthy_tracks(started_at)
            && watchdog.never_answered_alerted_spawn != started_at;
        if first {
            watchdog.never_answered_alerted_spawn = started_at;
        }
        first
    };
    due && (should_alert || first_past_the_budget)
}

/// The serving watchdog hook, called from the health-cache escalation loop on
/// every escalating tick for a runner.
///
/// `should_alert` carries the loop's existing re-escalation cadence
/// (`UNRESPONSIVE_ESCALATION_TICKS`, then every `UNRESPONSIVE_REESCALATION_TICKS`).
/// **Two cadences, deliberately:** the DECISION is evaluated every escalating
/// tick — it is a pure function over state already held, with no I/O — because
/// evaluating it only on the alert cadence would make the effective threshold
/// floor 330 s no matter what the operator configured. The ALERT keeps the
/// slower cadence so a long wedge does not spam coord. The never-answered alert, for a
/// spawn that has not answered during this spawn (both of its arms), never goes out
/// inside the first-healthy budget, and goes out once on passing it for a spawn no
/// first-healthy watchdog is tracking ([`never_answered_alert_goes_out`]).
///
/// Returns the decision taken on this tick, so the caller's log line can say
/// what the serving arm did rather than guess; `None` when no decision was
/// evaluated — an `Unknown` liveness (alerted and never restarted), or a
/// supervisor whose shutdown has latched (it restarts nothing).
pub async fn maybe_serving_restart(
    state: &SharedState,
    managed: &Arc<ManagedRunner>,
    liveness: crate::state::RunnerLiveness,
    should_alert: bool,
) -> Option<ServingRestartDecision> {
    use crate::diagnostics::ServingEvent;

    // A supervisor that is shutting down restarts nothing: the stop half could
    // land and the drain exit cut off the start, leaving a user-owned primary
    // down. Nobody asked for this restart.
    if shutdown_has_latched(state) {
        return None;
    }

    let runner_id = managed.config.id.clone();
    let runner_name = managed.config.name.clone();
    let port = managed.config.port;
    let kind = managed.config.kind();
    let now = chrono::Utc::now();

    let (pid, started_at, stop_requested, restart_requested) = {
        let r = managed.runner.read().await;
        (r.pid, r.started_at, r.stop_requested, r.restart_requested)
    };
    let silent_for_secs = serving_silence_secs(liveness, started_at, now);
    let adopted = runner_is_adopted(pid, &*managed.recent_spawns.read().await);

    // Design decision 4: a runner that holds its port and has NEVER answered
    // reads `Unknown` forever (adoption stamps `running`/`pid` from a port probe
    // and never stamps `last_seen_responding_at`, and a spawn the first-healthy
    // watchdog did not kill stays there too). That shape is occurrence 1's, and
    // it is never restarted — the supervisor cannot back the classification — but
    // it is never SILENT again either.
    if matches!(liveness, crate::state::RunnerLiveness::Unknown) {
        if never_answered_alert_goes_out(
            managed,
            adopted,
            started_at,
            stop_requested,
            should_alert,
            now,
        )
        .await
        {
            let (whose, event, detail) = if adopted {
                (
                    format!("adopted runner '{runner_name}'"),
                    ServingEvent::NeverAnsweredSinceAdoption,
                    "never-answered-since-adoption",
                )
            } else {
                (
                    format!("runner '{runner_name}', which this supervisor started,"),
                    ServingEvent::NeverAnsweredSinceSpawn,
                    "never-answered-since-spawn",
                )
            };
            let silence = never_answered_silence_secs(started_at, now);
            let silent_for = match silence {
                Some(secs) => {
                    let since = if adopted { "adoption" } else { "start" };
                    let at = started_at.map(|t| t.to_rfc3339()).unwrap_or_default();
                    format!("for the {secs}s since its {since} ({at})")
                }
                None => "(no start recorded, so the silence is not measured)".to_string(),
            };
            let msg = format!(
                "serving watchdog: {whose} (port {port}, pid {pid:?}) holds its port and has \
                 NEVER answered its HTTP API {silent_for}. Alerting, not restarting — the \
                 supervisor cannot classify this as a wedge, so it will not act on it."
            );
            warn!("{}", msg);
            state
                .logs
                .emit(LogSource::Supervisor, LogLevel::Error, msg)
                .await;
            emit_serving_event(
                state,
                &runner_id,
                port,
                pid,
                silence,
                event,
                None,
                Some(detail.to_string()),
            )
            .await;
        }
        return None;
    }

    // A respawn that has never answered reads `UnresponsiveSince`, not `Unknown`,
    // because the previous boot's stamp survives the restart. Alert on it the
    // way the branch above does, inside the same first-healthy budget, and then
    // let the decision below run: the serving restart on a zero census past the
    // threshold, counted from this spawn's start and not before the first-healthy
    // budget is out, is the recovery path for a boot that holds its port and hangs. A respawn is a spawn this
    // supervisor made, so it is never treated as adopted here.
    if let crate::state::RunnerLiveness::UnresponsiveSince(at) = liveness {
        if !answered_during_spawn(Some(at), started_at)
            && never_answered_alert_goes_out(
                managed,
                false,
                started_at,
                stop_requested,
                should_alert,
                now,
            )
            .await
        {
            let msg = format!(
                "serving watchdog: runner '{runner_name}' (port {port}, pid {pid:?}) holds its port and has NEVER answered its HTTP API during this spawn (started {started_at:?}). Its liveness reads wedged only because an earlier boot last answered at {at}. Where the serving arm is armed for it (`--watchdog`, by default the primary only), the serving restart still applies past its threshold."
            );
            warn!("{}", msg);
            state
                .logs
                .emit(LogSource::Supervisor, LogLevel::Error, msg)
                .await;
            emit_serving_event(
                state,
                &runner_id,
                port,
                pid,
                Some(silent_for_secs),
                ServingEvent::NeverAnsweredSinceSpawn,
                None,
                Some(format!(
                    "never-answered-since-spawn; an earlier boot last answered at {at}"
                )),
            )
            .await;
        }
    }

    let threshold_secs = crate::config::serving_restart_after_secs();
    let globally_armed = serving_restart_globally_armed(&state.config);

    // Decide + bookkeep under ONE watchdog write lock, so two escalating ticks
    // can never both observe the same window count or the same in-flight bit.
    let decision = {
        let mut wd = managed.watchdog.write().await;
        wd.serving_history
            .retain(|t| (now - *t).num_seconds() < SERVING_RESTART_WINDOW_SECS);
        let decision = decide_serving_restart(
            liveness,
            silent_for_secs,
            threshold_secs,
            &kind,
            stop_requested,
            restart_requested,
            wd.serving_restart_in_flight,
            globally_armed,
            wd.enabled,
            wd.serving_disabled_reason.is_some(),
            first_healthy_owns_boot(
                liveness,
                started_at,
                now,
                first_healthy_timeout_secs(),
                wd.first_healthy_tracks(started_at),
            ),
            wd.serving_history.len(),
        );
        match decision {
            ServingRestartDecision::Restart { .. } => {
                wd.serving_restart_attempts += 1;
                wd.last_serving_restart_at = Some(now);
                wd.serving_history.push(now);
                wd.serving_restart_in_flight = true;
            }
            ServingRestartDecision::Disarm => {
                wd.serving_disabled_reason = Some(SERVING_LOOP_DISABLED_REASON.to_string());
            }
            _ => {}
        }
        decision
    };

    match decision {
        ServingRestartDecision::Restart { attempt } => {
            let msg = format!(
                "serving watchdog: runner '{runner_name}' (port {port}, pid {pid:?}) holds its \
                 port, and its HTTP API has been silent for {silent_for_secs}s (threshold {threshold_secs}s) \
                 — attempting restart {attempt}/{SERVING_RESTART_MAX_PER_WINDOW}. The restart is \
                 still gated: it proceeds only if the supervisor's process-subtree census finds \
                 ZERO live `claude` sessions under this runner."
            );
            warn!("{}", msg);
            state
                .logs
                .emit(LogSource::Supervisor, LogLevel::Warn, msg)
                .await;
            state.notify_health_change();

            emit_serving_event(
                state,
                &runner_id,
                port,
                pid,
                Some(silent_for_secs),
                ServingEvent::Threshold,
                None,
                Some(format!(
                    "attempt {attempt}/{SERVING_RESTART_MAX_PER_WINDOW}, threshold \
                     {threshold_secs}s"
                )),
            )
            .await;

            let state = state.clone();
            let managed = managed.clone();
            tokio::spawn(async move {
                // The census safeguard must hold UNCONDITIONALLY for this arm.
                //
                // The readiness gate normally supplies it, but `enforce`
                // exempts an explicitly unprotected runner
                // (`POST /runners/{id}/protect {"protected": false}`) — an
                // operator opt-out that means "I can stop this without being
                // nagged", NOT "a background watchdog may kill it while
                // sessions are live". Without this pre-check an unprotected
                // wedged runner would be auto-restarted with NO evidence at
                // all, and this plan's central guarantee — restart only on a
                // zero census — would quietly not hold. A protected runner
                // (the primary is `protected: true` by default) skips it and
                // pays nothing: the gate answers for it.
                let unprotected_refusal = if managed.is_protected().await {
                    None
                } else {
                    match crate::process::subtree_census::take_census_for_port(
                        pid,
                        port,
                        started_at.map(|t| t.timestamp()),
                    )
                    .await
                    {
                        Ok(census)
                            if matches!(
                                census.verdict(),
                                crate::process::subtree_census::CensusVerdict::Idle
                            ) =>
                        {
                            None
                        }
                        Ok(census) => Some((
                            format!(
                                "serving watchdog refuses to restart UNPROTECTED runner \
                                 '{runner_name}': its own process-subtree census counted {} live \
                                 `claude` process(es). The readiness gate exempts an unprotected \
                                 runner, so this arm counts for itself.",
                                census.live.len()
                            ),
                            Some(census.to_json()),
                        )),
                        Err(e) => Some((
                            format!(
                                "serving watchdog refuses to restart UNPROTECTED runner \
                                 '{runner_name}': its process-subtree census could not be taken \
                                 ({e}), so nothing is known about what is live on it."
                            ),
                            None,
                        )),
                    }
                };

                let result = match unprotected_refusal {
                    None => serving_watchdog_restart(&state, &managed, attempt).await,
                    Some((message, census)) => Err(SupervisorError::RestartUnsafe(Box::new(
                        crate::restart_readiness::RefusalDetail {
                            cause: "sessions_live",
                            payload: serde_json::json!({
                                "error": "restart_refused_unsafe",
                                "cause": "sessions_live",
                                "source": "supervisor_census",
                                "runner_id": runner_id,
                                "message": message,
                                "census": census,
                            }),
                            message,
                        },
                    ))),
                };

                // Bookkeeping and the latch release happen under ONE lock.
                //
                // The latch is released on EVERY path — a restart that failed
                // must not silence the arm for the runner's lifetime. And a
                // REFUSAL gives its attempt back: the census counting live
                // sessions is the safeguard working, not a restart that was
                // taken, so three refusals must not disarm the arm without a
                // single restart having happened. Releasing the latch first
                // and refunding second would let the next 2 s tick push its
                // own history entry in between, and the refund would pop the
                // wrong one.
                // A shutdown refusal is no restart either: nothing was stopped.
                let refunded = matches!(
                    result,
                    Err(SupervisorError::RestartUnsafe(_) | SupervisorError::ShuttingDown(_))
                );
                {
                    let mut wd = managed.watchdog.write().await;
                    if refunded {
                        wd.serving_restart_attempts = wd.serving_restart_attempts.saturating_sub(1);
                        wd.serving_history.pop();
                    }
                    wd.serving_restart_in_flight = false;
                }

                match result {
                    Ok(()) => {
                        let msg = format!(
                            "serving watchdog RESTARTED runner '{runner_name}' \
                             (attempt {attempt}/{SERVING_RESTART_MAX_PER_WINDOW}) after \
                             {silent_for_secs}s of a silent API."
                        );
                        warn!("{}", msg);
                        state
                            .logs
                            .emit(LogSource::Supervisor, LogLevel::Error, msg)
                            .await;
                        emit_serving_event(
                            &state,
                            &runner_id,
                            port,
                            pid,
                            Some(silent_for_secs),
                            ServingEvent::RestartTaken,
                            None,
                            None,
                        )
                        .await;
                    }
                    // The readiness gate refused: the census counted live
                    // sessions (or could not be taken). NOT an attempt that
                    // failed — a refusal, which is the safeguard working.
                    Err(SupervisorError::RestartUnsafe(detail)) => {
                        let msg = format!(
                            "serving watchdog REFUSED to restart runner '{runner_name}': \
                             {}",
                            detail.message
                        );
                        warn!("{}", msg);
                        state
                            .logs
                            .emit(LogSource::Supervisor, LogLevel::Error, msg)
                            .await;
                        emit_serving_event(
                            &state,
                            &runner_id,
                            port,
                            pid,
                            Some(silent_for_secs),
                            ServingEvent::RestartRefusedSessionsLive,
                            detail.payload.get("census").cloned(),
                            Some(detail.cause.to_string()),
                        )
                        .await;
                    }
                    // The supervisor is shutting down: a skip, not a failure —
                    // nothing was stopped, and nothing is reported to coord.
                    Err(SupervisorError::ShuttingDown(_)) => {
                        let msg = format!(
                            "serving watchdog: skipped the restart of '{runner_name}': the \
                             supervisor is shutting down"
                        );
                        info!("{}", msg);
                        state
                            .logs
                            .emit(LogSource::Supervisor, LogLevel::Info, msg)
                            .await;
                    }
                    Err(e) => {
                        let msg = format!(
                            "serving watchdog FAILED to restart runner '{runner_name}' \
                             (attempt {attempt}/{SERVING_RESTART_MAX_PER_WINDOW}): {e}"
                        );
                        error!("{}", msg);
                        state
                            .logs
                            .emit(LogSource::Supervisor, LogLevel::Error, msg)
                            .await;
                        emit_serving_event(
                            &state,
                            &runner_id,
                            port,
                            pid,
                            Some(silent_for_secs),
                            ServingEvent::RestartFailed,
                            None,
                            Some(e.to_string()),
                        )
                        .await;
                    }
                }
                state.notify_health_change();
            });
        }
        ServingRestartDecision::Disarm => {
            let msg = format!(
                "serving watchdog DISARMED for runner '{runner_name}': \
                 {SERVING_RESTART_MAX_PER_WINDOW} serving restarts inside \
                 {SERVING_RESTART_WINDOW_SECS}s. A fourth restart does not fix a recurring \
                 wedge — an operator is required (POST /runners/{runner_id}/watchdog \
                 {{\"enabled\": true, \"reset_attempts\": true}})."
            );
            error!("{}", msg);
            state
                .logs
                .emit(LogSource::Supervisor, LogLevel::Error, msg)
                .await;
            state.notify_health_change();
            emit_serving_event(
                state,
                &runner_id,
                port,
                pid,
                Some(silent_for_secs),
                ServingEvent::Disarmed,
                None,
                Some(SERVING_LOOP_DISABLED_REASON.to_string()),
            )
            .await;
        }
        other => {
            debug!(
                "serving watchdog: no action for runner '{}' ({:?}, silent {}s/{}s)",
                runner_id, other, silent_for_secs, threshold_secs
            );
        }
    }
    Some(decision)
}

/// What the serving arm decided on one tick, as a clause for the health
/// cache's `RUNNER WEDGED` line. That line used to say `Not restarting` on
/// every tick, including the one where this arm had just decided to restart.
/// `None` is "no decision evaluated this tick", and says so rather than
/// claiming one.
pub(crate) fn serving_decision_clause(decision: Option<ServingRestartDecision>) -> String {
    match decision {
        None => "The serving watchdog made no restart decision on this tick".to_string(),
        Some(ServingRestartDecision::Restart { attempt }) => format!(
            "The serving watchdog decided on this tick to RESTART it (attempt \
             {attempt}/{SERVING_RESTART_MAX_PER_WINDOW}), still gated on a zero session census"
        ),
        Some(ServingRestartDecision::Disarm) => {
            "Not restarting: the serving watchdog DISARMED itself on this tick (restart-loop \
             guard); an operator is required"
                .to_string()
        }
        Some(ServingRestartDecision::SkipNotWedged) => {
            "Not restarting: the serving watchdog did not classify it as wedged".to_string()
        }
        Some(ServingRestartDecision::SkipTempRunner) => {
            "Not restarting: the serving watchdog does not act on a temp runner (a wedge is \
             not an exit, so the crash-only watchdog does not cover it either)"
                .to_string()
        }
        Some(ServingRestartDecision::SkipOperatorIntent) => {
            "Not restarting: an operator stop or restart is pending".to_string()
        }
        Some(ServingRestartDecision::SkipInFlight) => {
            "A serving restart taken on an earlier tick is still in flight".to_string()
        }
        Some(ServingRestartDecision::SkipBelowThreshold) => {
            "Not restarting yet: the silence is below the serving threshold".to_string()
        }
        Some(ServingRestartDecision::SkipNotArmed) => {
            "Not restarting: the serving watchdog is not armed for it (--watchdog absent, or \
             the kill-switch is set)"
                .to_string()
        }
        Some(ServingRestartDecision::SkipDisabled) => {
            "Not restarting: the watchdog is disabled for this runner".to_string()
        }
        Some(ServingRestartDecision::SkipDisarmed) => {
            "Not restarting: the serving watchdog disarmed itself earlier".to_string()
        }
        Some(ServingRestartDecision::SkipInsideFirstHealthyBudget) => {
            "Not restarting yet: this spawn has not answered and is still inside the \
             first-healthy budget, or its first-healthy watchdog still tracks it"
                .to_string()
        }
    }
}

/// The serving watchdog's restart of `managed`: a `restart` dev-action trial
/// with requester `watchdog`, stored once the readiness gate has admitted it.
///
/// Stored AFTER the gate ([`admit_restart`]), not before it: a refusal gives
/// its attempt back and the arm decides again on the next escalating tick, so
/// a wedged runner with live sessions is refused every few seconds for as long
/// as the wedge lasts, and a stored trial per refusal would flood the ledger
/// with trials of a restart that never ran. The trial is PREPARED before the
/// gate, though ([`crate::dev_action::prepare_action`]): its state evaluation
/// and coord fetch take up to seconds, and run between the gate's census and
/// the kill they would widen the window in which a session can start under a
/// runner the census found empty. Committing is an in-memory insert. An
/// admitted restart threads its action id into the start (so the spawn's ring
/// entry names it) and records its terminal result: the error on failure, the
/// detached health wait's verdict on success.
async fn serving_watchdog_restart(
    state: &SharedState,
    managed: &Arc<ManagedRunner>,
    attempt: u32,
) -> Result<(), SupervisorError> {
    let runner_id = managed.config.id.clone();
    // Read again here: the census between the decision and this call can take
    // long enough for the shutdown to latch in between.
    if shutdown_has_latched(state) {
        return Err(SupervisorError::ShuttingDown(runner_id));
    }
    // The watchdog never asks for a handoff: it acts only on a zero census, so
    // there is nothing to keep.
    let intent = CloseIntent::Kill;
    let prepared = crate::dev_action::prepare_action(
        state,
        crate::dev_action::ActionKind::Restart,
        format!("serving_watchdog;runner={runner_id};attempt={attempt}"),
        Some(SERVING_WATCHDOG_INITIATOR.to_string()),
        state.config.runner_profile(&managed.config),
    )
    .await;
    // A refusal drops `prepared`: no ledger row, no watcher.
    let admitted = admit_restart(
        state,
        &runner_id,
        false,
        RestartSource::ServingWatchdog,
        false,
        intent,
    )
    .await?;
    // And again AFTER admission: the readiness probe inside it can take up to
    // 15 s. Dropping `prepared` and `admitted` here writes no ledger row and
    // stops nothing. (A stop that is already running cannot be recalled by any
    // read; that residual is a known limit.)
    if shutdown_has_latched(state) {
        // `admit_restart` emitted a `RestartStarted`; pair it, as
        // `run_admitted_restart` does on every exit.
        state
            .diagnostics
            .write()
            .await
            .emit(DiagnosticEventKind::RestartFailed {
                source: RestartSource::ServingWatchdog,
                error: "the supervisor is shutting down".to_string(),
            });
        return Err(SupervisorError::ShuttingDown(runner_id.clone()));
    }
    let minted = crate::dev_action::commit_action(
        state,
        prepared,
        crate::dev_action::AttributionTargets::for_runner(managed.clone()),
        None,
    )
    .await;
    let guard = crate::dev_action::RunResultGuard::arm(
        minted.record.clone(),
        "the serving watchdog's restart task",
    );
    let result = run_admitted_restart(
        state,
        admitted,
        // `rebuild: false` — nothing is compiled, so the tree is inert. Name
        // the policy default anyway.
        BuildTree::OriginMain,
        intent,
        Some(minted.record.action_id),
    )
    .await;
    match &result {
        Ok(()) => crate::dev_action::record_start_verdict(
            state,
            &runner_id,
            crate::dev_action::StartVerdict::AfterHealthWait,
            guard,
        ),
        Err(e) => {
            minted
                .record
                .record_run_result(crate::dev_action::run_result_for(e));
        }
    }
    result
}

/// The requester the serving watchdog's restart trials are minted under.
pub const SERVING_WATCHDOG_INITIATOR: &str = "watchdog";

/// The requester the crash-only watchdog's restart trials are minted under.
pub const CRASH_WATCHDOG_INITIATOR: &str = "crash_watchdog";

/// A start of `managed` that nobody waits on, as a `spawn` dev-action trial with
/// requester `requester`: the crash-only watchdog's and the boot auto-start's.
///
/// `spawn`, not `restart`: the runner is already down, so nothing is stopped,
/// and the act is the same start `POST /runners/{id}/start` measures as a
/// `spawn`. It mints before it acts, as every lifecycle door does, threads the
/// action id into the start (so the spawn's ring entry names it) and records
/// the terminal result: the start's error, or the detached health wait's
/// verdict on success. `context` names the caller for the guard's record, should
/// the future end with no result.
async fn start_as_spawn_trial(
    state: &SharedState,
    managed: &Arc<ManagedRunner>,
    params_digest: String,
    requester: &'static str,
    context: &'static str,
    start_as: StartAs,
) -> Result<(), SupervisorError> {
    let minted = crate::dev_action::mint_action(
        state,
        crate::dev_action::ActionKind::Spawn,
        params_digest,
        Some(requester.to_string()),
        crate::dev_action::AttributionTargets::for_runner(managed.clone()),
        None,
    )
    .await;
    let guard = crate::dev_action::RunResultGuard::arm(minted.record.clone(), context);
    let result =
        start_managed_runner(state, managed, Some(minted.record.action_id), start_as).await;
    match &result {
        Ok(()) => crate::dev_action::record_start_verdict(
            state,
            &managed.config.id,
            crate::dev_action::StartVerdict::AfterHealthWait,
            guard,
        ),
        Err(e) => {
            minted
                .record
                .record_run_result(crate::dev_action::run_result_for(e));
        }
    }
    result
}

/// The crash-only watchdog's start of `managed` after its spawn exited: a
/// `spawn` dev-action trial with requester [`CRASH_WATCHDOG_INITIATOR`], through
/// [`start_as_spawn_trial`]. A start that finds the runner changed since the exit
/// ([`SupervisorError::StartSuperseded`]) records `Refused`: nothing ran.
///
/// Unlike the serving watchdog, nothing here needs to keep a refusal out of
/// the ledger: the arm acts at most three times per rolling 30 minutes and does
/// not retry a superseded start.
async fn crash_watchdog_start(
    state: &SharedState,
    managed: &Arc<ManagedRunner>,
    exited_spawned_at: chrono::DateTime<chrono::Utc>,
    attempt: u32,
) -> Result<(), SupervisorError> {
    start_as_spawn_trial(
        state,
        managed,
        format!(
            "crash_watchdog;runner={};attempt={attempt}",
            managed.config.id
        ),
        CRASH_WATCHDOG_INITIATOR,
        "the crash-only watchdog's restart task",
        StartAs::AfterCrash { exited_spawned_at },
    )
    .await
}

/// Whether the crash watchdog's backoff task must not restart the runner.
///
/// `running` alone cannot say so: for a primary it mirrors `/health`, so it is
/// false while a primary someone started during the backoff boots. `started_at`
/// can: only a start, an adoption and a stop's reset write it, so it is still
/// the exited spawn's `spawned_at` only if nobody did any of those since.
fn crash_restart_backoff_skips(
    running: bool,
    stop_requested: bool,
    started_at: Option<chrono::DateTime<chrono::Utc>>,
    exited_spawned_at: chrono::DateTime<chrono::Utc>,
) -> bool {
    running || stop_requested || started_at != Some(exited_spawned_at)
}

/// Whether the runner's current process is one this supervisor did not spawn:
/// it has no spawn yet, or the registry names a pid that is not the newest
/// spawn's. A cleared pid says neither: the health cache clears a booting
/// primary's, and PID recovery is Windows-only, so off Windows it stays cleared
/// for that process's life and must not turn a spawned runner into an adopted
/// one.
fn runner_is_adopted(registry_pid: Option<u32>, spawns: &crate::state::SpawnRing) -> bool {
    match (spawns.newest(), registry_pid) {
        (None, _) => true,
        (Some(spawn), Some(pid)) => spawn.pid != Some(pid),
        (Some(_), None) => false,
    }
}

/// Crash-only ambient watchdog hook, called by `monitor_runner_process_exit`
/// after every observed exit of a supervisor-spawned runner. Evaluates
/// [`decide_crash_restart`], does the `WatchdogState` bookkeeping, and — for
/// a `Restart` — spawns a detached task that waits out the backoff and
/// funnels through [`start_managed_runner`] (so the provenance start gate
/// applies). Never blocks the exit monitor.
async fn maybe_crash_restart(
    state: &SharedState,
    managed: &Arc<ManagedRunner>,
    stop_requested_at_exit: bool,
    clean_exit: bool,
    exited_spawned_at: chrono::DateTime<chrono::Utc>,
) {
    let runner_id = managed.config.id.clone();
    let runner_name = managed.config.name.clone();
    let globally_armed = crash_restart_globally_armed(&state.config);
    let now = chrono::Utc::now();

    // Decide + bookkeep under one watchdog write lock so two exits can't
    // both observe the same window count.
    let decision = {
        let mut wd = managed.watchdog.write().await;
        // Prune history that fell out of the rolling window; keeps the vec
        // bounded and makes `len()` the window count.
        wd.crash_history
            .retain(|t| (now - *t).num_seconds() < CRASH_RESTART_WINDOW_SECS);
        let decision = decide_crash_restart(
            stop_requested_at_exit,
            clean_exit,
            globally_armed,
            wd.enabled,
            wd.disabled_reason.is_some(),
            wd.crash_history.len(),
        );
        match decision {
            CrashRestartDecision::Restart { .. } => {
                wd.restart_attempts += 1;
                wd.last_restart_at = Some(now);
                wd.crash_history.push(now);
            }
            CrashRestartDecision::Disarm => {
                wd.disabled_reason = Some(CRASH_LOOP_DISABLED_REASON.to_string());
            }
            _ => {}
        }
        decision
    };

    match decision {
        CrashRestartDecision::Restart {
            attempt,
            delay_secs,
        } => {
            let msg = format!(
                "crash-only watchdog restarting runner '{}' (attempt {}/{}) after {}s backoff",
                runner_name, attempt, CRASH_RESTART_MAX_PER_WINDOW, delay_secs
            );
            warn!("{}", msg);
            state
                .logs
                .emit(LogSource::Supervisor, LogLevel::Warn, msg)
                .await;
            state.notify_health_change();

            let state = state.clone();
            let managed = managed.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(delay_secs)).await;

                // Re-check intent right before starting: the operator may
                // have stopped, started, or disabled the runner during the
                // backoff window. The start below re-checks once it holds the
                // lifecycle lock: a start or a stop running right now holds that
                // lock, and has not written what this reads yet.
                {
                    let runner = managed.runner.read().await;
                    if crash_restart_backoff_skips(
                        runner.running,
                        runner.stop_requested,
                        runner.started_at,
                        exited_spawned_at,
                    ) {
                        info!(
                            "crash-only watchdog: skipping restart of runner '{}' — \
                             state changed during backoff (running={}, stop_requested={}, \
                             started_at={:?}, exited spawn={})",
                            runner_name,
                            runner.running,
                            runner.stop_requested,
                            runner.started_at,
                            exited_spawned_at
                        );
                        return;
                    }
                }
                {
                    let wd = managed.watchdog.read().await;
                    if !wd.enabled || wd.disabled_reason.is_some() {
                        info!(
                            "crash-only watchdog: skipping restart of runner '{}' — \
                             watchdog disabled during backoff",
                            runner_name
                        );
                        return;
                    }
                }

                state
                    .diagnostics
                    .write()
                    .await
                    .emit(DiagnosticEventKind::RestartStarted {
                        source: RestartSource::Watchdog,
                        rebuild: false,
                    });
                let started = std::time::Instant::now();
                match crash_watchdog_start(&state, &managed, exited_spawned_at, attempt).await {
                    Ok(()) => {
                        let msg = format!(
                            "crash-only watchdog restarted runner '{}' (attempt {}/{})",
                            runner_name, attempt, CRASH_RESTART_MAX_PER_WINDOW
                        );
                        info!("{}", msg);
                        state
                            .logs
                            .emit(LogSource::Supervisor, LogLevel::Info, msg)
                            .await;
                        state.diagnostics.write().await.emit(
                            DiagnosticEventKind::RestartCompleted {
                                source: RestartSource::Watchdog,
                                rebuild: false,
                                duration_secs: started.elapsed().as_secs_f64(),
                                build_duration_secs: None,
                            },
                        );
                    }
                    // A correct skip, not a failure. The event pairs with the
                    // `RestartStarted` above, and its detail says superseded —
                    // or that the supervisor is shutting down, when no crash
                    // restart is started (any kind off Windows, a temp runner
                    // everywhere).
                    Err(
                        superseded @ (SupervisorError::StartSuperseded(_)
                        | SupervisorError::ShuttingDown(_)),
                    ) => {
                        info!("crash-only watchdog: not restarting: {superseded}");
                        state
                            .diagnostics
                            .write()
                            .await
                            .emit(DiagnosticEventKind::RestartFailed {
                                source: RestartSource::Watchdog,
                                error: superseded.to_string(),
                            });
                    }
                    Err(e) => {
                        let msg = format!(
                            "crash-only watchdog FAILED to restart runner '{}' \
                             (attempt {}/{}): {}",
                            runner_name, attempt, CRASH_RESTART_MAX_PER_WINDOW, e
                        );
                        error!("{}", msg);
                        state
                            .logs
                            .emit(LogSource::Supervisor, LogLevel::Error, msg)
                            .await;
                        state
                            .diagnostics
                            .write()
                            .await
                            .emit(DiagnosticEventKind::RestartFailed {
                                source: RestartSource::Watchdog,
                                error: e.to_string(),
                            });
                    }
                }
            });
        }
        CrashRestartDecision::Disarm => {
            let msg = format!(
                "crash-only watchdog DISARMED for runner '{}': {} auto-restarts within \
                 {} minutes — {}. Clear with POST /runners/{}/watchdog \
                 {{\"enabled\": true, \"reset_attempts\": true}}",
                runner_name,
                CRASH_RESTART_MAX_PER_WINDOW,
                CRASH_RESTART_WINDOW_SECS / 60,
                CRASH_LOOP_DISABLED_REASON,
                runner_id
            );
            error!("{}", msg);
            state
                .logs
                .emit(LogSource::Supervisor, LogLevel::Error, msg.clone())
                .await;
            state
                .diagnostics
                .write()
                .await
                .emit(DiagnosticEventKind::RestartFailed {
                    source: RestartSource::Watchdog,
                    error: msg,
                });
            state.notify_health_change();
        }
        // A GENUINE crash (a supervisor-spawned Child that exited uncleanly
        // without an operator stop) that goes unrestarted because crash-restart
        // is not armed / has disarmed itself must leave a PERSISTED breadcrumb,
        // not a debug line the buffer and log file both drop. This is the
        // observability half of the 2026-07-20 incident: the primary crashed,
        // the supervisor was up but launched without `--watchdog`, and the skip
        // was swallowed at `debug!`.
        skip @ (CrashRestartDecision::SkipNotArmed | CrashRestartDecision::SkipDisarmed)
            if !clean_exit && !stop_requested_at_exit =>
        {
            let reason = if matches!(skip, CrashRestartDecision::SkipNotArmed) {
                "not armed (started without --watchdog)"
            } else {
                "disarmed (crash-loop guard tripped — operator required)"
            };
            let msg = format!(
                "runner '{}' crashed (unclean exit) but crash-restart is {}; not restarting.",
                runner_name, reason
            );
            warn!("{}", msg);
            state
                .logs
                .emit(LogSource::Supervisor, LogLevel::Warn, msg)
                .await;
        }
        // An UNREQUESTED clean exit: the supervisor spawned this runner, nobody
        // asked it to stop, and it exited 0 anyway. Crash-only means we
        // correctly do not restart it — code 0 is also what an operator closing
        // the runner window produces, and resurrecting a deliberately closed
        // app would be worse than the silence. But the two are indistinguishable
        // from out here, so the one thing this MUST NOT do is stay quiet.
        //
        // The 2026-08-06 incident is the case in point: the runner's webview
        // recovery destroyed and rebuilt its window, a late `ExitRequested`
        // slipped past the veto, and the process exited 0 at 03:00. It read as
        // an ordinary shutdown, so nothing surfaced and it stayed down ~6 hours.
        // Same lesson as the 2026-07-20 breadcrumb above: an exit nobody asked
        // for is a reportable event even when not restarting it is correct.
        CrashRestartDecision::SkipCleanExit if !stop_requested_at_exit => {
            let msg = format!(
                "runner '{}' exited cleanly (code 0) but NO stop was requested. Not restarting \
                 (crash-only watchdog: code 0 is indistinguishable from an operator closing the \
                 window). If nobody closed it, this is an unrequested self-exit — check the \
                 runner log around the exit for the cause.",
                runner_name
            );
            warn!("{}", msg);
            state
                .logs
                .emit(LogSource::Supervisor, LogLevel::Warn, msg)
                .await;
        }
        skip => {
            debug!(
                "crash-only watchdog: no restart for runner '{}' exit ({:?})",
                runner_name, skip
            );
        }
    }
}

/// Watchdog for a newly-spawned runner. If its HTTP API doesn't respond
/// within `first_healthy_timeout_secs()`, the process is considered
/// wedged (alive but hung during startup — e.g. stuck on a DDL, on
/// WebView2 init, or inside a subprocess spawn) and the PID is killed.
/// `monitor_runner_process_exit` observes the resulting exit and cleans
/// up runner state naturally.
///
/// Scope: runs once per supervisor-initiated start. Does not auto-restart
/// and does not touch runners started outside the supervisor.
///
/// A primary gets almost none of this. The health cache sets `running` from each
/// `/health` probe (every 2 s) for any runner that is not `test-*` or `named-*`, so
/// its first tick on a boot that has not answered yet ends this watchdog, far inside
/// the budget. So such a runner is not killed here, and what follows depends on its
/// port. CLAUDE.md's "First-healthy watchdog" states the three cases. A temp or named
/// runner's `running` is latched at spawn, so the kill applies to those.
async fn watch_first_healthy(
    state: SharedState,
    managed: Arc<ManagedRunner>,
    pid: u32,
    spawned_at: chrono::DateTime<chrono::Utc>,
) {
    watch_first_healthy_with(
        state,
        managed,
        pid,
        spawned_at,
        first_healthy_timeout_secs(),
        Duration::from_secs(FIRST_HEALTHY_POLL_INTERVAL_SECS),
        crate::process::port::is_runner_responding,
        crate::process::proc_kill::kill_by_pid_tree,
    )
    .await;
}

/// Marks one spawn as tracked by a first-healthy watchdog for as long as it lives,
/// on [`crate::state::WatchdogState::first_healthy_tracked_spawn`].
///
/// "Tracked" has to mean the watchdog is still there, which `running && pid.is_some()`
/// does not: that outlives the watchdog after a kill that failed and after an answer
/// the watchdog saw before the health cache did. `Drop` clears the marker on every way
/// out of the watchdog, a panic included, and only if it still names this spawn, so a
/// newer spawn's watchdog that has already set its own is left alone.
struct FirstHealthyTracking {
    slot: Arc<std::sync::Mutex<Option<chrono::DateTime<chrono::Utc>>>>,
    spawned_at: chrono::DateTime<chrono::Utc>,
}

impl FirstHealthyTracking {
    async fn begin(managed: &ManagedRunner, spawned_at: chrono::DateTime<chrono::Utc>) -> Self {
        let slot = managed
            .watchdog
            .read()
            .await
            .first_healthy_tracked_spawn
            .clone();
        *slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(spawned_at);
        Self { slot, spawned_at }
    }
}

impl Drop for FirstHealthyTracking {
    fn drop(&mut self) {
        let mut tracked = self
            .slot
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if *tracked == Some(self.spawned_at) {
            *tracked = None;
        }
    }
}

/// [`watch_first_healthy`] with its timing, its health probe and its kill passed in,
/// so a test can drive every way out of it without a real process, port or budget.
#[allow(clippy::too_many_arguments)]
async fn watch_first_healthy_with<P, PF, K, KF>(
    state: SharedState,
    managed: Arc<ManagedRunner>,
    pid: u32,
    spawned_at: chrono::DateTime<chrono::Utc>,
    timeout_secs: u64,
    poll: Duration,
    probe: P,
    kill: K,
) where
    P: Fn(u16) -> PF,
    PF: std::future::Future<Output = bool>,
    K: Fn(u32) -> KF,
    KF: std::future::Future<Output = anyhow::Result<bool>>,
{
    let _tracking = FirstHealthyTracking::begin(&managed, spawned_at).await;
    let runner_name = managed.config.name.clone();
    let port = managed.config.port;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(timeout_secs);

    loop {
        let still_tracked = {
            let runner = managed.runner.read().await;
            runner.pid == Some(pid) && runner.running
        };
        let api_responding = if still_tracked {
            probe(port).await
        } else {
            false
        };
        let deadline_passed = tokio::time::Instant::now() >= deadline;

        match decide_first_healthy(still_tracked, api_responding, deadline_passed) {
            FirstHealthyDecision::Abandon => {
                debug!(
                    "First-healthy watchdog for runner '{}' (PID {}) exiting — pid moved on or running is false",
                    runner_name, pid
                );
                return;
            }
            FirstHealthyDecision::Healthy => {
                info!(
                    "Runner '{}' (PID {}) HTTP API responsive — first-healthy watchdog clear",
                    runner_name, pid
                );
                state
                    .logs
                    .emit(
                        LogSource::Supervisor,
                        LogLevel::Info,
                        format!(
                            "Runner '{}' healthy within first-healthy budget",
                            runner_name
                        ),
                    )
                    .await;
                return;
            }
            FirstHealthyDecision::Kill => {
                let msg = format!(
                    "Runner '{}' (PID {}) did not bind HTTP API within {}s — killing wedged process",
                    runner_name, pid, timeout_secs
                );
                error!("{}", msg);
                state
                    .logs
                    .emit(LogSource::Supervisor, LogLevel::Error, msg)
                    .await;

                // Tree-kill so the wedged runner's child processes release the
                // port too — cross-platform via the proc_kill facade.
                match kill(pid).await {
                    Ok(true) => {
                        info!(
                            "First-healthy watchdog killed wedged runner '{}' PID {}",
                            runner_name, pid
                        );
                        alert_first_healthy_kill(&state, &managed, pid, timeout_secs).await;
                    }
                    Ok(false) => warn!(
                        "First-healthy watchdog: PID {} for runner '{}' no longer present",
                        pid, runner_name
                    ),
                    Err(e) => error!(
                        "First-healthy watchdog: failed to kill PID {} for runner '{}': {}",
                        pid, runner_name, e
                    ),
                }
                return;
            }
            FirstHealthyDecision::Wait => {
                tokio::time::sleep(poll).await;
            }
        }
    }
}

/// Monitor one spawn's process for exit. It owns the spawn's `Child`, handed
/// over by value by `start_managed_runner`, the only place that holds one, so an
/// exit it observes is always of a process this supervisor spawned; `spawned_at`
/// is that spawn's identity.
///
/// Returns a concrete `BoxFuture` (not an `async fn` opaque type) on
/// purpose: the crash-only watchdog makes this function transitively
/// self-referential (`start_managed_runner` spawns this monitor → the
/// monitor calls [`maybe_crash_restart`] → which spawns a task calling
/// `start_managed_runner`). With an
/// opaque `async fn` future the compiler cannot resolve the cyclic hidden
/// type; boxing at this edge makes the spawn argument inside
/// `start_managed_runner` a concrete `Send` type and breaks the cycle.
fn monitor_runner_process_exit(
    state: SharedState,
    managed: Arc<ManagedRunner>,
    child: tokio::process::Child,
    spawned_at: chrono::DateTime<chrono::Utc>,
) -> futures::future::BoxFuture<'static, ()> {
    Box::pin(monitor_runner_process_exit_inner(
        state, managed, child, spawned_at,
    ))
}

/// Never takes the lifecycle lock: a stop holds it through its graceful wait,
/// which is waiting for this function to clear `running`.
async fn monitor_runner_process_exit_inner(
    state: SharedState,
    managed: Arc<ManagedRunner>,
    mut child: tokio::process::Child,
    spawned_at: chrono::DateTime<chrono::Utc>,
) {
    let is_primary = managed.config.kind().is_primary();
    let runner_name = managed.config.name.clone();

    let exit_status = match child.wait().await {
        Ok(status) => Some(status),
        Err(e) => {
            error!("Error waiting for runner '{}' process: {}", runner_name, e);
            None
        }
    };
    let exited_at = chrono::Utc::now();

    // Update per-runner state, but only while `started_at` is still this
    // spawn's: a newer spawn, or a stop's reset, may have landed while this
    // monitor waited, and its `running` and `pid` are not this exit's to clear.
    // `started_at` is the key because only a start, an adoption and a stop's
    // reset write it; the health cache clears a booting primary's `pid`.
    //
    // Read `stop_requested`, and the time of the earliest request with it, in
    // the same critical section, before publishing `running = false`. They are
    // only ever cleared by a subsequent start, so the values read here are the
    // stop flag as it stands when this monitor reads it, a failed stop's flag
    // included. A monitor that wakes after a later start reads that start's
    // cleared flag, and finds the request that start carried onto this spawn's
    // entry (`SpawnRing::carry_stop_request`).
    let (is_current_spawn, stop_requested_at_exit, stop_request_time) = {
        let mut runner = managed.runner.write().await;
        let is_current_spawn = runner.started_at == Some(spawned_at);
        let latched = (runner.stop_requested, runner.stop_requested_at);
        if is_current_spawn {
            runner.running = false;
            runner.pid = None;
        }
        (is_current_spawn, latched.0, latched.1)
    };

    // Stamp the exit on this spawn's ring entry at once: before the legacy-state
    // update, the log emit and the panic-log parse below, which would otherwise
    // widen the lag in which the dev-action attribution watcher reads a process
    // that has exited as still up. It still lags the exit by the wait's wake-up
    // and the critical section above. When the stop flag read above was latched,
    // the entry carries the request's time, or the exit's when the flag was
    // latched with none, unless the request is dated after this exit
    // (`SpawnRing::stamp_exit`). Only stamped, never removed; the panic parsed at
    // this exit is attached below to the same entry.
    let exit_requested_at =
        stop_requested_at_exit.then_some(stop_request_time.unwrap_or(exited_at));
    managed
        .recent_spawns
        .write()
        .await
        .stamp_exit(spawned_at, exited_at, exit_requested_at);

    // Update legacy state for primary. Gated on the compare above, not on a
    // compare of its own: the legacy `started_at` is a separate clock read, so
    // it never equals `spawned_at`.
    if is_primary && is_current_spawn {
        let mut runner = state.runner.write().await;
        runner.running = false;
        runner.pid = None;
    }

    state.notify_health_change();

    let exit_panic = if let Some(status) = exit_status {
        let msg = if status.success() {
            format!("Runner '{}' process exited normally", runner_name)
        } else {
            format!(
                "Runner '{}' process exited with status: {}",
                runner_name, status
            )
        };

        state
            .logs
            .emit(LogSource::Supervisor, LogLevel::Info, &msg)
            .await;
        info!("{}", msg);

        // If the process died non-zero, look for a startup-panic log. A
        // panic that fires during early init (DB connect, Tauri builder,
        // axum router construction) doesn't flow through stderr in a
        // shape our buffered reader can latch onto, so this file is the
        // only place the panic payload actually lives.
        if status.success() {
            None
        } else {
            check_and_record_panic_log(&state, &managed, &runner_name).await
        }
    } else {
        let msg = format!("Runner '{}' process terminated unexpectedly", runner_name);
        state
            .logs
            .emit(LogSource::Supervisor, LogLevel::Warn, &msg)
            .await;
        warn!("{}", msg);
        // Also check on unexpected termination — the child is gone either
        // way, and if a panic log exists within the freshness window it's
        // almost certainly the cause.
        check_and_record_panic_log(&state, &managed, &runner_name).await
    };

    // Attach the panic parsed at this exit to the entry stamped above, named
    // by this spawn's identity, so never to another spawn that reused the pid.
    // A watcher that closes between the stamp and this attach
    // sees the exit without the panic, and still finds it in `recent_panic`,
    // which `check_and_record_panic_log` stored, or in the file. Both ring
    // writes run BEFORE the crash watchdog below can schedule a restart, whose
    // spawn pushes the next entry and clears `recent_panic`; the next panic
    // then overwrites the file.
    if let Some(panic) = exit_panic {
        managed
            .recent_spawns
            .write()
            .await
            .attach_exit_panic(spawned_at, panic);
    }

    // Crash-only ambient watchdog: if this exit was a crash (not an
    // operator stop, not a clean exit) and the watchdog is armed for this
    // runner, schedule an auto-restart with exponential backoff + a
    // crash-loop guard. A wait() error (exit_status == None) is treated as a
    // crash — the process is gone and we can't prove it exited cleanly. The
    // hook reads the latch whatever the stamp above kept: a stop latched just
    // after an exit still means the operator was stopping this runner anyway.
    //
    // Only the current spawn's exit reaches it. Another spawn or a stop's reset
    // has replaced this one, so this exit is no crash of the runner, and what
    // the latch says belongs to that later start. It must not warn "crashed" or
    // take a crash-loop budget slot, since one exit too many disarms the arm.
    let clean_exit = exit_status.map(|s| s.success()).unwrap_or(false);
    if is_current_spawn {
        maybe_crash_restart(
            &state,
            &managed,
            stop_requested_at_exit,
            clean_exit,
            spawned_at,
        )
        .await;
    }
}

/// Look for `<panic_log_dir>/runner-panic.log`; if it exists and its
/// timestamp is within [`PANIC_LOG_FRESHNESS_SECS`] of now, parse it and
/// stash it on the managed runner so `GET /runners` can surface it. Also
/// emit a tagged `[runner-panic]` ERROR into the supervisor log buffer.
/// Returns the panic it stashed, which the exit monitor also attaches to the
/// ring entry it stamped for that exit, if it stamped one.
///
/// All errors are swallowed at debug level — panic telemetry is strictly
/// best-effort and must never interfere with normal process-exit handling.
async fn check_and_record_panic_log(
    state: &SharedState,
    managed: &Arc<ManagedRunner>,
    runner_name: &str,
) -> Option<crate::process::panic_log::RecentPanic> {
    let dir_opt = managed.panic_log_dir.read().await.clone();
    let path = crate::process::panic_log::resolve_panic_log_path(dir_opt.as_deref());

    let Some(parsed) = crate::process::panic_log::parse_panic_file(&path) else {
        debug!(
            "No panic log found for runner '{}' at {:?}",
            runner_name, path
        );
        return None;
    };

    // Freshness gate — a stale file from a previous boot shouldn't be
    // attributed to the exit we just observed.
    let now = chrono::Utc::now();
    if !crate::process::panic_log::is_fresh(&parsed, now) {
        debug!(
            "Panic log at {:?} is stale (timestamp {} vs now {}) — ignoring",
            path, parsed.timestamp, now
        );
        return None;
    }

    let location_str = parsed.location.as_deref().unwrap_or("<unknown>");
    let payload_preview: String = parsed.payload.chars().take(500).collect();
    let backtrace_preview = parsed.backtrace_preview.as_deref().unwrap_or("");
    let msg = format!(
        "[runner-panic] Runner '{}' panicked during startup at {}:\n{}\n{}",
        runner_name, location_str, payload_preview, backtrace_preview,
    );
    state
        .logs
        .emit(LogSource::Supervisor, LogLevel::Error, msg.clone())
        .await;
    error!("{}", msg);

    // Stash on the managed runner for JSON surfacing. The reaper may
    // later drop the runner from the registry — that's fine, callers
    // passing `?include_stopped=true` to the logs endpoint see the
    // panic via the stopped-cache snapshot once we extend that path.
    let mut slot = managed.recent_panic.write().await;
    *slot = Some(parsed.clone());
    Some(parsed)
}

/// POST to the runner's UI Bridge close-request endpoint so that
/// Tauri's WindowEvent::CloseRequested fires on the runner side and its
/// graceful teardown hooks run (e.g. UsbTransport::release_all, which
/// removes adb forwards). Best-effort: any error — including a hung
/// endpoint — is swallowed at debug level, and the caller falls through
/// to child.kill() after the wait window elapses.
/// Best-effort, bounded pre-stop drain (Phase 2 of
/// `2026-06-06-runner-dev-loop-and-restart-resilience`).
///
/// POST `http://127.0.0.1:<port>/drain` BEFORE the graceful close-request +
/// taskkill so the runner flushes in-flight AI turns to `output_log`, stashes
/// each session's dirty worktree to `refs/wip/*`, and heartbeats coord claims.
/// The runner-side `/drain` is itself hard-bounded (default 25s) and idempotent
/// with its own exit-seam drain. This call adds a short client-side timeout on
/// top so a wedged runner can NEVER block the restart — on any error/timeout we
/// log and fall through to the existing close-request + kill.
async fn request_drain(state: &SharedState, port: u16, runner_name: &str) {
    // Client-side cap. Generous enough to let the runner's bounded drain finish
    // a normal turn-flush + stash, but it never blocks the restart: on timeout
    // we proceed straight to the close-request + kill below.
    const DRAIN_REQUEST_TIMEOUT_SECS: u64 = 30;
    let url = format!("{}/drain", crate::loopback::runner_loopback_base(port));
    let result = state
        .http_client
        .post(&url)
        .timeout(Duration::from_secs(DRAIN_REQUEST_TIMEOUT_SECS))
        .send()
        .await;
    match result {
        Ok(resp) if resp.status().is_success() => {
            let body = resp.text().await.unwrap_or_default();
            let msg = format!(
                "Drained runner '{}' (port {}) before stop: {}",
                runner_name, port, body
            );
            info!("{}", msg);
            state
                .logs
                .emit(LogSource::Supervisor, LogLevel::Info, msg)
                .await;
        }
        Ok(resp) => {
            // Non-2xx (e.g. an older runner with no /drain route → 404). Not
            // fatal — the runner either drains on its own exit seam or there's
            // nothing to drain. Proceed to the close-request + kill.
            let msg = format!(
                "Pre-stop drain for runner '{}' (port {}) returned {} — proceeding to stop",
                runner_name,
                port,
                resp.status()
            );
            debug!("{}", msg);
            state
                .logs
                .emit(LogSource::Supervisor, LogLevel::Debug, msg)
                .await;
        }
        Err(e) => {
            let msg = format!(
                "Pre-stop drain for runner '{}' (port {}) failed: {} — proceeding to stop",
                runner_name, port, e
            );
            debug!("{}", msg);
            state
                .logs
                .emit(LogSource::Supervisor, LogLevel::Debug, msg)
                .await;
        }
    }
}

/// What the stop's graceful poll treats as "the runner has exited".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GracefulExitSignal {
    /// The registry's `running` flag went false — today's signal, used for
    /// every non-handoff stop.
    RunningFlag,
    /// This PID is no longer alive. Used under a handoff when the target PID
    /// came from the registry, because `running` can flip on one failed
    /// `/health` probe while the runner is still mid-teardown.
    PidGone(u32),
    /// As [`GracefulExitSignal::PidGone`], OR `running` is false AND the port
    /// is free. Used under a handoff when the PID came from a probe (listener
    /// or image identity): that PID is only a candidate, so the runner's own
    /// exit is also accepted on the joint evidence of a cleared flag and a
    /// released port — the flag alone is never enough.
    PidGoneOrStoppedAndPortFree(u32),
}

/// Whether a stop target's pid names this runner's own spawn rather than a
/// candidate a probe turned up. The ring's pid does: the stop has just read that
/// spawn as current and its pid as alive.
pub(crate) fn source_names_the_spawn(source: &PidSource) -> bool {
    matches!(source, PidSource::Registry | PidSource::SpawnRing)
}

/// Whether a stop publishes the pid it identified to `RunnerState::pid`. Not the
/// ring's: the registry's pid is exempt from the image check, so a ring pid the OS
/// has reused, refused here, would be killed by a retried stop that read it back.
pub(crate) fn publishes_discovered_pid(source: &PidSource) -> bool {
    !matches!(source, PidSource::SpawnRing)
}

/// Pick the graceful-exit signal. `pid_names_the_spawn` says whether `pid` is the
/// spawn's own (see [`source_names_the_spawn`]) or a probe's candidate. A handoff with no
/// known PID falls back to [`GracefulExitSignal::RunningFlag`], and the caller
/// logs that it did.
pub(crate) fn graceful_exit_signal(
    intent: CloseIntent,
    pid: Option<u32>,
    pid_names_the_spawn: bool,
) -> GracefulExitSignal {
    match (intent, pid) {
        (CloseIntent::HandoffHolders, Some(pid)) if pid_names_the_spawn => {
            GracefulExitSignal::PidGone(pid)
        }
        (CloseIntent::HandoffHolders, Some(pid)) => {
            GracefulExitSignal::PidGoneOrStoppedAndPortFree(pid)
        }
        _ => GracefulExitSignal::RunningFlag,
    }
}

/// Has the runner exited, by `signal`? `pid_alive` and `port_held` are
/// injected so the decision is testable without a process or a socket;
/// `port_held` is consulted only by the arm that needs it.
pub(crate) fn graceful_exit_observed(
    signal: GracefulExitSignal,
    running: bool,
    pid_alive: impl Fn(u32) -> bool,
    port_held: impl Fn() -> bool,
) -> bool {
    match signal {
        GracefulExitSignal::RunningFlag => !running,
        GracefulExitSignal::PidGone(pid) => !pid_alive(pid),
        GracefulExitSignal::PidGoneOrStoppedAndPortFree(pid) => {
            !pid_alive(pid) || (!running && !port_held())
        }
    }
}

/// Path of the runner's close-request door (`mcp/ui_bridge/page.rs`).
pub(crate) const CLOSE_REQUEST_PATH: &str = "/ui-bridge/control/page/close-request";

/// POST the close-request to `base_url`, carrying the intent's body.
///
/// [`CloseIntent::Kill`] sends no body and no `Content-Type` — the exact
/// request this supervisor has always sent. [`CloseIntent::HandoffHolders`]
/// sends `{"handoff":"holders"}` as JSON. Split out from
/// [`request_graceful_stop`] so the wire shape is testable against a real HTTP
/// server without a runner or a `SharedState`.
pub(crate) async fn post_close_request(
    client: &reqwest::Client,
    base_url: &str,
    intent: CloseIntent,
) -> Result<reqwest::Response, reqwest::Error> {
    let url = format!("{}{}", base_url.trim_end_matches('/'), CLOSE_REQUEST_PATH);
    let mut req = client.post(&url).timeout(Duration::from_millis(
        RUNNER_GRACEFUL_STOP_REQUEST_TIMEOUT_MS,
    ));
    if let Some(body) = intent.close_request_body() {
        req = req.json(&body);
    }
    req.send().await
}

async fn request_graceful_stop(
    state: &SharedState,
    port: u16,
    runner_name: &str,
    intent: CloseIntent,
) {
    let result = post_close_request(
        &state.http_client,
        &crate::loopback::runner_loopback_base(port),
        intent,
    )
    .await;
    match result {
        Ok(resp) if resp.status().is_success() => {
            let msg = if intent.is_handoff() {
                format!(
                    "Requested graceful HANDOFF stop for runner '{}' via close-request \
                     {{\"handoff\":\"holders\"}} (port {})",
                    runner_name, port
                )
            } else {
                format!(
                    "Requested graceful stop for runner '{}' via close-request (port {})",
                    runner_name, port
                )
            };
            info!("{}", msg);
            state
                .logs
                .emit(LogSource::Supervisor, LogLevel::Info, msg)
                .await;
        }
        Ok(resp) => {
            let msg = format!(
                "Graceful close-request for runner '{}' (port {}) returned {} — falling through to kill",
                runner_name,
                port,
                resp.status()
            );
            emit_close_request_fallthrough(state, intent, msg).await;
        }
        Err(e) => {
            let msg = format!(
                "Graceful close-request for runner '{}' (port {}) failed: {} — falling through to kill",
                runner_name, port, e
            );
            emit_close_request_fallthrough(state, intent, msg).await;
        }
    }
}

/// Log a close-request that did not land. Debug for a normal stop, as it always
/// was. For a handoff it is a Warn: the runner never received the intent, so
/// the PID kill that follows takes the holder panes down with it — the outcome
/// the caller asked to avoid — and that must be readable in the operator log.
async fn emit_close_request_fallthrough(state: &SharedState, intent: CloseIntent, msg: String) {
    if intent.is_handoff() {
        let msg = format!(
            "{msg} — the runner may NOT have received the HANDOFF intent; if it did not, \
             holder-backed panes are killed with the runner"
        );
        warn!("{}", msg);
        state
            .logs
            .emit(LogSource::Supervisor, LogLevel::Warn, msg)
            .await;
    } else {
        debug!("{}", msg);
        state
            .logs
            .emit(LogSource::Supervisor, LogLevel::Debug, msg)
            .await;
    }
}

/// Identify the process a stop should target, WITHOUT killing anything.
///
/// Drives [`resolve_stop_target`] from the three live sources. The third —
/// image-path identity via sysinfo — is the one that makes a stop survivable
/// when the netstat listener probe cannot answer: every runner runs from its
/// own deterministic `runner_exe_copy_path`, so the process can be named with
/// no subprocess, no locale dependence, and no listening socket required. It
/// is the same signal `orphan_scan::classify_exe_owner` already trusts to
/// decide a surviving primary is the operator's and must not be killed.
async fn resolve_stop_target_for(
    state: &SharedState,
    managed: &ManagedRunner,
    port: u16,
    registry_pid: Option<u32>,
    spawn_ring_pid: Option<u32>,
) -> StopTarget {
    // Short-circuit: the registry or the ring already knows, so neither probe is
    // worth paying for.
    if registry_pid.is_some() || spawn_ring_pid.is_some() {
        return resolve_stop_target(registry_pid, spawn_ring_pid, Ok(None), &[]);
    }

    // Both probes go through the cross-platform `proc_kill` facade. They used
    // to be Windows-only, with the non-Windows arm hard-coding "this build has
    // no Windows process probes compiled in" — honest, but it meant macOS/Linux
    // could never identify a stop target and so never killed anything (D7).
    // `Err` still means UNKNOWN, never "the port was idle".
    let listener = crate::process::proc_kill::find_pid_on_port(port)
        .await
        .map_err(|e| e.to_string());
    // Every path this runner may run from: a primary's copy sits in the dir of
    // the profile it was started in.
    let mut by_exe = Vec::new();
    for exe_copy in state.config.runner_exe_identity_paths(&managed.config) {
        by_exe.extend(crate::process::proc_kill::find_pids_holding_exe(&exe_copy).await);
    }
    resolve_stop_target(None, None, listener, &by_exe)
}

/// Adapter for [`verify_target_image`]: read the target's live image path and
/// compare it with the runner's own exe copy. sysinfo reads the image path on
/// every platform, so the pre-kill identity re-check guards the Unix kill path
/// too rather than only the Windows one.
async fn verify_kill_target(
    state: &SharedState,
    managed: &ManagedRunner,
    stop_target: &StopTarget,
    pid: u32,
) -> StopVerification {
    let source = match stop_target {
        StopTarget::Found { source, .. } => source.clone(),
        // Unreachable in practice (there is no pid without a Found), but a
        // conservative default beats an unwrap.
        StopTarget::NotFound { .. } => PidSource::ListenerProbe,
    };
    let observed = crate::process::proc_kill::pid_exe_path(pid).await;
    // Compare against the identity path the target actually runs from when it
    // is one of this runner's (a primary in either profile dir); otherwise
    // against the configured copy, which yields the mismatch refusal.
    let identity = state.config.runner_exe_identity_paths(&managed.config);
    let expected = observed
        .as_deref()
        .and_then(|o| {
            let o = o.to_string_lossy().to_ascii_lowercase();
            identity
                .iter()
                .find(|p| p.to_string_lossy().to_ascii_lowercase() == o)
        })
        .unwrap_or(&identity[0])
        .clone();
    verify_target_image(&source, observed.as_deref(), &expected)
}

/// Stop a specific runner by ID. Kills by PID (not by process name).
///
/// # `force` is real now
///
/// `force: false` (the default a caller gets by sending no body) consults the
/// runner's own `GET /restart-readiness` verdict first and **refuses** with
/// [`SupervisorError::RestartUnsafe`] when the runner reports live agent
/// sessions — or when the verdict cannot be established at all, which is
/// UNKNOWN and therefore also a refusal. `force: true` proceeds and logs the
/// verdict it overrode.
///
/// This function previously took **no** force parameter, while the routes above
/// it parsed one and threw it away. See [`crate::restart_readiness`] for the
/// exemptions (temp runners, explicitly-unprotected runners, and runners the
/// supervisor has no evidence are alive).
///
/// `intent` is forwarded on the close-request and sizes the graceful wait —
/// see [`CloseIntent`]. Every caller but a handoff restart passes
/// [`CloseIntent::Kill`], which is byte-for-byte the stop this always was.
pub async fn stop_runner_by_id(
    state: &SharedState,
    runner_id: &str,
    force: bool,
    intent: CloseIntent,
) -> Result<StopOutcome, SupervisorError> {
    stop_runner_as(state, runner_id, force, intent, StopCause::Request).await
}

/// Who asks for a stop, as [`stop_runner_as`] records it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StopCause {
    /// Anything but a restart: an operator, a route, a sweep.
    Request,
    /// A restart's own stop, which the restart answers with its start. It is
    /// marked as the restart's
    /// ([`crate::state::RunnerState::latch_restart_stop_request`]) in the same
    /// write that latches it, and only when it is the request that set the
    /// latched time, so a primary rebuild queued on the spawn container never
    /// reads it unmarked, whatever becomes of the restart, and never reads an
    /// earlier stop as the restart's.
    ///
    /// `yields_to` is set by a primary rebuild: in that same write, before
    /// anything is latched, the stop is refused
    /// ([`SupervisorError::RebuildAbandoned`]) when a stop no restart made was
    /// requested since the rebuild began ([`StopsSince::abandons`]).
    Restart { yields_to: Option<StopsSince> },
}

/// What a primary rebuild read of the runner's stops when it began, before any
/// wait for its spawn container: a stop requested after it, that no restart
/// made, abandons the rebuild. Carried to the restart's own stop and to its
/// start, so the check runs again after any wait and second readiness probe,
/// inside the stop under the lock that orders it against every other stop,
/// and after the build.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct StopsSince {
    /// [`crate::state::RunnerState::stop_requested_at`] before the wait.
    stop_before: Option<chrono::DateTime<chrono::Utc>>,
    /// [`crate::state::RunnerState::stop_asks`] before the wait.
    asks_before: u64,
}

impl StopsSince {
    /// Read from the runner as it stands now.
    fn of(runner: &crate::state::RunnerState) -> Self {
        Self {
            stop_before: runner.stop_requested_at,
            asks_before: runner.stop_asks,
        }
    }

    /// Whether a stop that no restart made was asked or latched since this
    /// was read: [`after_container_wait`] for a latched one, and the ask count
    /// for one still in its readiness probe or waiting for the lifecycle lock,
    /// which a latched time cannot show yet.
    fn abandons(self, runner: &crate::state::RunnerState) -> Result<(), SupervisorError> {
        after_container_wait(
            self.stop_before,
            runner.stop_requested_at,
            runner.restart_stop_at,
        )?;
        if runner.stop_asks != self.asks_before {
            return Err(rebuild_abandoned_error());
        }
        Ok(())
    }
}

/// [`stop_runner_by_id`], told who asks. Only `restart_after_gate` passes
/// [`StopCause::Restart`].
async fn stop_runner_as(
    state: &SharedState,
    runner_id: &str,
    force: bool,
    intent: CloseIntent,
    cause: StopCause,
) -> Result<StopOutcome, SupervisorError> {
    let managed = state
        .get_runner(runner_id)
        .await
        .ok_or_else(|| SupervisorError::RunnerNotFound(runner_id.to_string()))?;

    // A stop is asked now, seconds before it latches: counted here, before its
    // readiness probe and its wait for the lifecycle lock, so a primary
    // rebuild sees it in that window too.
    // A restart's own stop checks those stops instead, before its probe (so a
    // stop it then abandons logs no override) and again under the lock.
    match cause {
        StopCause::Request => managed.runner.write().await.stop_asks += 1,
        StopCause::Restart { yields_to } => {
            if let Some(since) = yields_to {
                let abandoned = since.abandons(&*managed.runner.read().await);
                abandoned?;
            }
        }
    }

    // The gate runs BEFORE `stop_requested` is latched and before any kill
    // rung: a refused stop must leave the runner — and the crash-watchdog's
    // stop-intent marker — as it found them, its ask count aside.
    crate::restart_readiness::enforce(
        state,
        &managed,
        crate::restart_readiness::GateAction::Stop,
        force,
        intent,
    )
    .await?;

    let runner_name = managed.config.name.clone();
    let port = managed.config.port;
    let is_primary = managed.config.kind().is_primary();

    // Ordered against this runner's starts, other stops and the max-age sweep,
    // from the latch through the reset and a `test-*` runner's teardown. A start
    // queues behind the drain, graceful wait and reap below; the exit monitor
    // does not take this lock, so the graceful wait still sees `running` fall.
    // See `ManagedRunner::lifecycle`. Waiting here may have let another stop
    // remove the entry and a later spawn take its port.
    let _lifecycle = managed.lifecycle.lock().await;
    if !is_registered(state, &managed).await {
        return Err(SupervisorError::RunnerNotFound(runner_id.to_string()));
    }

    // Latch the stop intent, and the time of the earliest request still
    // latched, before any kill rung. The exit monitor stamps that time on the
    // exited spawn's ring entry; this function never touches the ring.
    {
        let mut runner = managed.runner.write().await;
        match cause {
            StopCause::Request => runner.latch_stop_request(chrono::Utc::now()),
            StopCause::Restart { yields_to } => {
                if let Some(since) = yields_to {
                    since.abandons(&runner)?;
                }
                runner.latch_restart_stop_request(chrono::Utc::now());
            }
        }
    }

    state
        .logs
        .emit(
            LogSource::Supervisor,
            LogLevel::Info,
            format!("Stopping runner '{}'...", runner_name),
        )
        .await;

    // The Child handle is owned by the `monitor_runner_process_exit` task that
    // was spawned when the runner started, so we have to work via (a) the
    // graceful HTTP close endpoint, (b) an identified PID, and (c) the `running`
    // flag that the monitor task flips to false when the process exits.
    //
    // For an ADOPTED runner there is no monitor task and no Child at all, and
    // the stored PID can be None indefinitely — so (b) is resolved below from
    // three independent sources rather than read straight out of the registry.
    //
    // A pid the health cache cleared from a primary still booting is still in the
    // newest spawn's ring entry. It goes in as its own source, not as the
    // registry's, since the OS can have reused it: it gets the image check below.
    let (registry_pid, spawn_ring_pid) = {
        let runner = managed.runner.read().await;
        let spawns = managed.recent_spawns.read().await;
        (
            runner.pid,
            pid_of_newest_spawn_if_up(runner.started_at, &spawns),
        )
    };

    // Ledger of what this stop ACTUALLY does, so a failure can say which rungs
    // ran and which had nothing to aim at. See `stop_ledger` for why a fixed
    // "after PID kill, tree-kill, kill-by-port" sentence was worse than no
    // message at all.
    let mut ledger = StopLedger::new();

    // --- Target identification (no kills here) ---------------------------
    //
    // An ADOPTED runner (the startup orphan scan inherits a primary this
    // supervisor did not spawn) can sit at `pid: None` indefinitely: the health
    // cache's PID-recovery tick is the only writer, and it is gated on the
    // netstat listener probe. When that probe cannot answer, EVERY PID-based
    // rung below silently becomes a no-op and the stop fails while the runner
    // is plainly alive (observed 2026-07-31, PID 8872 on port 9876).
    //
    // So resolve the target from three independent sources before touching
    // anything, and fall back to DETERMINISTIC IDENTITY — the runner runs from
    // its own `runner_exe_copy_path`, so sysinfo can name it with no
    // subprocess, no locale, and no listening socket required. This is the
    // same identity signal `orphan_scan::classify_exe_owner` already trusts.
    //
    // Deliberately identification-only: the previous revision killed the
    // recovered PID here, on the spot, which skipped `request_drain` and
    // `request_graceful_stop` entirely — a hard kill of the operator's primary
    // with no chance to flush in-flight AI turns or stash dirty worktrees.
    // Identify now, kill through the normal ladder below.
    let stop_target =
        resolve_stop_target_for(state, &managed, port, registry_pid, spawn_ring_pid).await;

    // `mut` because the pre-kill identity re-check below can retract the
    // target.
    let mut pid_to_kill = match &stop_target {
        StopTarget::Found { pid, source } => {
            if registry_pid.is_none() {
                let msg = format!(
                    "Runner '{}': registry tracked no PID; identified PID {} via {} — \
                     stopping that process",
                    runner_name, pid, source
                );
                info!("{}", msg);
                state
                    .logs
                    .emit(LogSource::Supervisor, LogLevel::Info, msg)
                    .await;
                // Publish it so the dashboard, the exit monitor and any racing
                // health probe all see the same process we are about to stop.
                if publishes_discovered_pid(source) {
                    let mut runner = managed.runner.write().await;
                    if runner.pid.is_none() {
                        runner.pid = Some(*pid);
                    }
                }
            }
            Some(*pid)
        }
        StopTarget::NotFound { why } => {
            warn!(
                "Runner '{}' stop: could not identify a target process — {}. \
                 The port-level rung is the only one left.",
                runner_name, why
            );
            None
        }
    };
    // The reason every later PID-based rung records when it has nothing to
    // aim at. Starts as the identification failure and is REPLACED by the
    // retraction reason if the pre-kill identity check refuses the target —
    // otherwise the tree-kill rung would render "DID NOT RUN ()" with an
    // empty parenthesis, which is the content-free message this whole change
    // exists to remove.
    let mut no_target_why = match &stop_target {
        StopTarget::Found { .. } => String::new(),
        StopTarget::NotFound { why } => why.clone(),
    };

    // 0. Pre-stop drain (Phase 2): give the runner a bounded chance to flush
    //    in-flight AI turns, stash dirty worktrees to refs/wip/*, and persist
    //    coord claims BEFORE we close/kill it. Best-effort + hard-bounded — a
    //    wedged runner never blocks the stop; we fall straight through to the
    //    close-request + kill on any error/timeout.
    request_drain(state, port, &runner_name).await;

    // 1. Graceful-first: ask the runner to close itself via the same endpoint
    //    the UI uses, so WindowEvent::CloseRequested fires and its teardown
    //    hooks run (notably UsbTransport::release_all, which removes adb
    //    forwards — see qontinui-runner §1.6a). Best-effort: on any failure
    //    we fall through to the PID kill below.
    request_graceful_stop(state, port, &runner_name, intent).await;

    // 2. Poll the monitor's `running` flag for up to the intent's graceful
    //    wait — RUNNER_GRACEFUL_STOP_TIMEOUT_MS normally, extended to cover
    //    the runner's teardown budget for a handoff (see
    //    `CloseIntent::graceful_stop_timeout`). When the runner exits, the
    //    monitor task sets running=false — that's our signal that graceful
    //    worked.
    //
    //    Under a handoff the signal is the target PID being GONE, not the
    //    `running` flag: for a user-managed runner `running` mirrors the last
    //    `/health` probe, so one probe the tearing-down runner fails to answer
    //    would end the wait early and the PID kill below would cut the detach.
    //    See `graceful_exit_signal`.
    let graceful_timeout = intent.graceful_stop_timeout();
    let pid_names_the_spawn = matches!(
        &stop_target,
        StopTarget::Found { source, .. } if source_names_the_spawn(source)
    );
    let exit_signal = graceful_exit_signal(intent, pid_to_kill, pid_names_the_spawn);
    if intent.is_handoff() && exit_signal == GracefulExitSignal::RunningFlag {
        let msg = format!(
            "Runner '{}' handoff stop: no target PID was identified, so the graceful wait \
             falls back to the `running` flag, which a failed /health probe can end early",
            runner_name
        );
        warn!("{}", msg);
        state
            .logs
            .emit(LogSource::Supervisor, LogLevel::Warn, msg)
            .await;
    }
    let graceful_deadline = std::time::Instant::now() + graceful_timeout;
    let mut exited_gracefully = false;
    while std::time::Instant::now() < graceful_deadline {
        let running = managed.runner.read().await.running;
        if graceful_exit_observed(
            exit_signal,
            running,
            crate::process::proc_kill::pid_alive,
            || crate::process::port::is_port_listening(port),
        ) {
            let msg = format!(
                "Runner '{}' exited gracefully after close-request",
                runner_name
            );
            info!("{}", msg);
            state
                .logs
                .emit(LogSource::Supervisor, LogLevel::Info, msg)
                .await;
            exited_gracefully = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    if !exited_gracefully {
        let msg = format!(
            "Graceful stop timed out for runner '{}' after {}ms, falling through to taskkill",
            runner_name,
            graceful_timeout.as_millis()
        );
        info!("{}", msg);
        state
            .logs
            .emit(LogSource::Supervisor, LogLevel::Info, msg)
            .await;
    }

    ledger.ran(
        StopStrategy::GracefulClose,
        format!("port {}", port),
        exited_gracefully,
    );

    // 3. Kill by PID. This is a no-op if the process already exited gracefully
    //    (taskkill reports "PID not found" at debug level) and the primary
    //    mechanism otherwise.
    //
    // Re-verified immediately before firing: identification happened up to
    // ~34s ago (drain + close-request + graceful poll), and a probe-derived
    // PID was only ever a candidate. See `stop_ledger::verify_target_image`.
    // The kill itself goes through the cross-platform `proc_kill` facade — it
    // used to be Windows-only, with the non-Windows arm recording "not a
    // Windows host" and killing nothing, which is the D7 orphan leak.
    match pid_to_kill {
        Some(pid) => match verify_kill_target(state, &managed, &stop_target, pid).await {
            StopVerification::Proceed { note } => {
                if let Some(note) = note {
                    warn!("Runner '{}' stop: PID {} — {}", runner_name, pid, note);
                }
                let killed = crate::process::proc_kill::kill_by_pid(pid)
                    .await
                    .unwrap_or(false);
                ledger.ran(StopStrategy::PidKill, format!("PID {}", pid), killed);
            }
            StopVerification::Refuse { why } => {
                warn!(
                    "Runner '{}' stop: REFUSING to kill PID {} — {}",
                    runner_name, pid, why
                );
                state
                    .logs
                    .emit(
                        LogSource::Supervisor,
                        LogLevel::Warn,
                        format!(
                            "Runner '{}' stop: refused to kill PID {} — {}",
                            runner_name, pid, why
                        ),
                    )
                    .await;
                ledger.no_target(StopStrategy::PidKill, why.clone());
                no_target_why = why;
                pid_to_kill = None;
            }
        },
        None => ledger.no_target(StopStrategy::PidKill, no_target_why.clone()),
    }

    // 4. Confirm the process is actually gone before reporting success.
    //
    // Returning "stopped" while the OS process survives and keeps the port
    // held was an observed failure. The reap below gates success on a
    // confirmed port-free check (poll up to ~5s) and escalates the kill if
    // a survivor lingers:
    //   attempt 0 → wait_for_port_free; if still held, tree-kill the PID
    //               (`/F /T`) so the runner's *child* processes — which a
    //               plain `kill_by_pid` (`/F`, no `/T`) leaves alive — die
    //               too and release the port;
    //   attempt 1 → blind kill-by-port (kills whatever is LISTENING,
    //               regardless of PID — covers a re-parented orphan whose
    //               PID we never tracked);
    //   attempt 2 → give up and surface a `Process` error so the caller does
    //               NOT believe the runner stopped.
    // Each escalation re-confirms via `wait_for_port_free` before deciding
    // the next step, so a kill that lands late still resolves to success.
    {
        let mut attempt: u32 = 0;
        loop {
            // Confirm-first: poll the port for up to 5s. A graceful exit or a
            // prior kill that lands late resolves here without escalation.
            let port_free = wait_for_port_free(port, 5).await;
            let outcome = decide_stop_reap(attempt, !port_free);
            match outcome {
                StopReapOutcome::Confirmed => break,
                StopReapOutcome::EscalateTree | StopReapOutcome::EscalatePort => {
                    // WHICH kill primitives run is decided by `reap_kills`, a
                    // pure table, so the handoff guarantee — no tree or
                    // process-group kill, which would signal the holder
                    // processes the handoff keeps alive — is tested on the
                    // decision rather than on this loop's text.
                    let kills = reap_kills(outcome, intent);
                    warn!(
                        "Port {} still in use for runner '{}' (attempt {}), escalating: {:?}{}",
                        port,
                        runner_name,
                        attempt,
                        kills,
                        if intent.is_handoff() {
                            " — handoff: listener-only kills, no tree / process-group kill"
                        } else {
                            ""
                        }
                    );
                    if intent.is_handoff() && outcome == StopReapOutcome::EscalateTree {
                        ledger.no_target(StopStrategy::TreeKill, HANDOFF_TREE_KILL_SKIPPED);
                    }
                    for kill in kills {
                        run_reap_kill(
                            *kill,
                            port,
                            pid_to_kill,
                            &no_target_why,
                            &runner_name,
                            &mut ledger,
                        )
                        .await;
                    }
                }
                StopReapOutcome::RetryAfterBackoff => {
                    warn!(
                        "Port {} still in use for runner '{}' after every kill \
                         escalation — waiting {}s and re-confirming once before \
                         giving up (attempt {})",
                        port, runner_name, STOP_REAP_BACKOFF_SECS, attempt
                    );
                    tokio::time::sleep(Duration::from_secs(STOP_REAP_BACKOFF_SECS)).await;
                }
                StopReapOutcome::StillHeld => {
                    // Derived from the LEDGER, never asserted. The old fixed
                    // sentence claimed "after PID kill, tree-kill,
                    // kill-by-port" unconditionally — on 2026-07-31 none of
                    // the three had a target and the message sent diagnosis
                    // hunting for an unkillable process for hours. See
                    // `process::stop_ledger`.
                    let msg = ledger.failure_message(&runner_name, port, STOP_REAP_BACKOFF_SECS);
                    warn!("{}", msg);
                    state
                        .logs
                        .emit(LogSource::Supervisor, LogLevel::Warn, msg.clone())
                        .await;
                    // Leave the runner in the registry (not removed, not marked
                    // stopped) so the caller and the dashboard see it as still
                    // present rather than a phantom "stopped" entry holding a
                    // port. `stop_requested` deliberately stays LATCHED (true):
                    // the operator asked for a stop that we could not confirm —
                    // if the process dies moments later of its own accord, the
                    // exit monitor must still classify that death as
                    // operator-intended, NOT as a crash to auto-restart. The
                    // flag is cleared on the next start (see
                    // `start_managed_runner`).
                    return Err(SupervisorError::Process(msg));
                }
            }
            attempt += 1;
        }
    }

    // Snapshot the runner's state for post-mortem cache BEFORE clearing
    // `started_at` below. The crash-summary endpoint reports
    // `duration_alive_ms` computed from `started_at`/`stopped_at`, so the
    // snapshot must capture the value before the per-runner reset wipes it.
    // (For non-test runners we still capture so future post-mortem queries
    // can see the most recent stop event; the cache is bounded so this is
    // cheap.)
    let runner_id = managed.config.id.clone();
    let pre_clear_snapshot = if runner_id.starts_with("test-") {
        Some(
            crate::process::stopped_cache::snapshot_from_managed(
                &state.config.ambient_user_dirs,
                managed.as_ref(),
                None,
                crate::process::stopped_cache::StopReason::GracefulStop,
            )
            .await,
        )
    } else {
        None
    };

    // 4. Update per-runner state.
    //
    // `stop_requested` deliberately stays TRUE here. Its lifecycle is
    // "latched on stop request, cleared on next start" (see
    // `start_managed_runner`): the exit monitor reads it to distinguish an
    // operator-initiated stop from a crash, and clearing it at stop
    // *completion* raced the monitor's read (set → kill → child.wait()
    // returns → port-confirm → reset) — a lost race would auto-restart a
    // runner the operator deliberately stopped.
    {
        let mut runner = managed.runner.write().await;
        runner.running = false;
        runner.started_at = None;
        runner.pid = None;
    }

    // Update legacy state for primary
    if is_primary {
        let mut runner = state.runner.write().await;
        runner.running = false;
        runner.started_at = None;
        runner.pid = None;
    }

    state
        .logs
        .emit(
            LogSource::Supervisor,
            LogLevel::Info,
            format!("Runner '{}' stopped", runner_name),
        )
        .await;
    info!("Runner '{}' stopped", runner_name);

    // Auto-remove ephemeral test runners (spawned via /runners/spawn-test)
    // from the runners map so they don't accumulate over time. These have IDs
    // prefixed with "test-" and are not persisted to settings.
    let mut removed_entry = false;
    if runner_id.starts_with("test-") {
        if let Some(snapshot) = pre_clear_snapshot {
            let mut cache = state.stopped_runners.write().await;
            crate::process::stopped_cache::insert_and_evict(&mut cache, snapshot);
        }

        let mut runners = state.runners.write().await;
        removed_entry = runners.remove(&runner_id).is_some();
        if removed_entry {
            info!(
                "Removed ephemeral test runner '{}' (id: {}) from state",
                runner_name, runner_id
            );
        }
        drop(runners);
        // The runner's per-instance state (WebView2 profile, app-data trees,
        // instance config dir with its pairing). Kept when this stop is the
        // first half of a restart — see `reap_instance_state_on_stop`.
        let restarting = managed.runner.read().await.restart_requested;
        if reap_instance_state_on_stop(restarting) {
            reap_runner_instance_state(&state.config.ambient_user_dirs, &runner_id, &runner_name)
                .await;
        } else {
            info!(
                "Keeping per-instance state for test runner '{}' across its restart \
                 (pairing, config, dev logs, Restate journal)",
                runner_id
            );
        }

        // Clean up the per-runner exe copy (its whole directory, sidecars
        // included) to prevent disk bloat. Each copy is ~200MB + ~1.3GB PDB;
        // without cleanup, orphaned copies accumulated to ~200GB in a recent
        // audit.
        remove_runner_exe_copy(&state.config, &managed.config);
    }

    state.notify_health_change();
    managed.health_cache_notify.notify_one();

    Ok(StopOutcome { removed_entry })
}

/// What a completed [`stop_runner_by_id`] did that its caller cannot read back
/// reliably afterwards. The lifecycle lock is released when the stop returns, so a
/// registry read taken after it cannot tell this stop's removal from a `DELETE`
/// that landed in the gap.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StopOutcome {
    /// Whether THIS stop took the runner's entry out of the registry, as a
    /// `test-*` runner's does. Decided under the lifecycle lock, at the removal.
    pub removed_entry: bool,
}

/// Test seam: runs between a stop's return and its restart's decision, in the gap
/// the lifecycle lock does not cover. Keyed by runner id so concurrent tests cannot
/// fire each other's hook.
#[cfg(test)]
pub(crate) type AfterStopHook =
    std::sync::Arc<dyn Fn() -> futures::future::BoxFuture<'static, ()> + Send + Sync>;

#[cfg(test)]
pub(crate) static AFTER_STOP_HOOKS: std::sync::Mutex<Vec<(String, AfterStopHook)>> =
    std::sync::Mutex::new(Vec::new());

#[cfg(test)]
async fn after_stop_seam(runner_id: &str) {
    let hook = {
        let mut hooks = AFTER_STOP_HOOKS.lock().unwrap();
        hooks
            .iter()
            .position(|(id, _)| id == runner_id)
            .map(|at| hooks.remove(at).1)
    };
    if let Some(hook) = hook {
        hook().await;
    }
}

/// Phase B: build the primary from a fresh `origin/main` worktree.
///
/// Materializes (or refreshes) a managed `origin/main` worktree via
/// [`crate::spawn_worktree::prepare_worktree`] — which fetches origin itself and
/// pins the `qontinui-schemas` sibling to the sha the runner tree declares in
/// `.github/sibling-pins.conf` (else schemas `origin/main`), handling the
/// shared-path-dep-drift hazard for the primary too — then compiles its
/// `src-tauri` with an explicit [`BuildSourceKind::OriginMain`] carrying the
/// worktree's resolved SHA. The result is provenance-classified `origin_main`:
/// LKG-eligible and startable as the primary, unlike a spawn-test `Override`.
///
/// The chosen source + resolved sha are logged before the (long) build so the
/// next operator restart self-documents which commit the primary will run
/// (Phase B verification is deferred to that real restart — it can't be
/// exercised against the live primary from a session).
///
/// It builds in `.spawn-origin_main`, the container every default spawn-test
/// builds in, so it runs under that container's lock
/// ([`crate::spawn_worktree::SpawnContainerLocks`]), which its caller took
/// before stopping the primary (`take_origin_main_container`) and holds until
/// this build returns: `container` is that guard, so this cannot be called
/// without it. Unlocked, its `checkout --force` / `reset --hard` could reset a
/// spawn-test's tree mid-build, a spawn-test could reset this one, and any
/// sweep could delete the container under this build.
///
/// An optimized primary builds the same tree into its own dir instead
/// ([`crate::process::primary_start::primary_build`]), under the same guard.
async fn primary_rebuild_from_origin_main(
    state: &SharedState,
    container: &crate::spawn_worktree::SpawnContainerGuard,
) -> Result<(), SupervisorError> {
    use crate::process::primary_start::{primary_build, BuildNeed, PrimaryTree};
    if crate::build_profile::primary_profile(&state.config) != RunnerBuildProfile::Dev {
        return primary_build(
            state,
            PrimaryTree::OriginMainHeld(container),
            BuildNeed::Always,
        )
        .await;
    }
    let prepared =
        crate::spawn_worktree::prepare_worktree(&state.config.project_dir, "origin/main").await?;

    let msg = format!(
        "Primary rebuild: building from origin/main worktree (resolved_sha={}, src_tauri={:?}, \
         {}). This is the default Phase B path — the primary runs latest-green-main, not the \
         working checkout. Pass from_working_tree:true to compile the live tree instead.",
        prepared.resolved_sha,
        prepared.src_tauri,
        prepared.schemas_pin_summary()
    );
    info!("{}", msg);
    state.logs.emit(LogSource::Build, LogLevel::Info, msg).await;

    crate::build_monitor::run_cargo_build_with_dir(
        state,
        Some("primary-rebuild:origin/main".to_string()),
        Some(prepared.src_tauri.clone()),
        false,
        crate::build_monitor::BuildSourceKind::OriginMain {
            resolved_sha: prepared.resolved_sha.clone(),
        },
    )
    .await
    .map_err(|e| name_the_primary_rebuild_tree(e, &prepared))
}

/// Prefix a failed primary origin/main rebuild's error with the tree it
/// compiled: the runner commit and the schemas commit with its pin source.
///
/// The detached restart stores this error as the build's outcome
/// (`GET /build/{id}/status`), and a compile error against the schemas
/// sibling cannot be read without knowing which schemas commit that was
/// (2026-11-11: four `E0425`s against schemas `origin/main`, where the
/// runner's own declared pin built clean). The log line before the build
/// names the tree too, but a poller never sees it.
///
/// Only [`SupervisorError::BuildFailed`] is renamed, and its variant is kept,
/// so the HTTP status the error maps to does not change. Other errors pass
/// through unchanged.
pub(crate) fn name_the_primary_rebuild_tree(
    e: SupervisorError,
    prepared: &crate::spawn_worktree::PreparedWorktree,
) -> SupervisorError {
    match e {
        SupervisorError::BuildFailed(msg) => SupervisorError::BuildFailed(format!(
            "primary origin/main rebuild of runner {} against {}: {}",
            prepared.resolved_sha,
            prepared.schemas_pin_summary(),
            msg
        )),
        other => other,
    }
}

/// Pure gate for [`restart_runner_by_id`]: is an automated restart of this
/// runner refused outright?
///
/// Temp runners (`test-*`) are never blocked — the supervisor's own lifecycle
/// restarts them. For every other runner:
///
/// - [`RestartSource::Manual`] is admitted: an operator asked.
/// - [`RestartSource::Watchdog`] stays BLOCKED. It is the wire value
///   (`{"source": "watchdog"}` on `POST /runners/{id}/restart`), so any HTTP
///   caller can claim it, and "any caller may automate a restart of the
///   operator's primary" is precisely what this block exists to refuse.
/// - [`RestartSource::ServingWatchdog`] is admitted. It is unconstructible from
///   the wire (`diagnostics::restart_source_from_wire` never yields it — pinned
///   by test), so the only producer is the in-process serving-watchdog decision
///   (plan `2026-09-03-runner-zombie-serving-watchdog`, Phase 4), which fires
///   only on `UnresponsiveSince` past the serving threshold AND a zero
///   process-subtree census. That decision is the supervisor's own, not a
///   caller's claim, which is the whole difference.
pub fn automated_restart_blocked(is_temp: bool, source: &RestartSource) -> bool {
    !(is_temp || source.is_manual() || matches!(source, RestartSource::ServingWatchdog))
}

/// Pure stop predicate for [`restart_runner_by_id`]: is there evidence of a
/// live process to stop before starting?
///
/// The old predicate was `running` alone, and for a user-managed runner
/// `running` is overwritten from the `/health` probe every health-cache tick —
/// so a WEDGED primary (process alive, port held, API silent) read
/// `running == false`, the stop was skipped, and `start_managed_runner` spawned
/// a second runner against the held port (finding S2). Any of the three
/// signals is evidence of life: the tracked flag, a known PID, or a listener
/// on the runner's port (`CachedPortHealth::runner_port_open`, the same
/// port-level fact the liveness classifier derives `UnresponsiveSince` from).
/// `stop_runner_by_id` already copes with a runner it has no `Child` for; this
/// predicate is what gets it *reached*.
///
/// `newest_spawn_up` ([`newest_spawn_is_up`]) is the fourth signal. A primary
/// booting or wedged before it binds has all three of the others false, since
/// the health cache clears `running` and `pid` and its port is closed, and the
/// start then refuses it as already running for as long as it lives.
pub fn restart_should_stop(
    running: bool,
    pid: Option<u32>,
    port_open: bool,
    newest_spawn_up: bool,
) -> bool {
    running || pid.is_some() || port_open || newest_spawn_up
}

/// Pure half of [`refuse_if_port_held_by_live_runner`]: refuse only on
/// POSITIVE evidence — a listener on the port AND the listener's PID resolved
/// to a `qontinui-runner` image. A held port whose holder is not a runner (or
/// could not be named) is left to the spawn's own bind failure, exactly as
/// before; this guard exists to stop the S2 double-spawn, not to arbitrate
/// every port collision.
pub fn port_held_by_live_runner(listening: bool, pid_is_runner: bool) -> bool {
    listening && pid_is_runner
}

/// Refuse a start when `port` is already held by a LIVE `qontinui-runner`
/// process (finding S2: the double-spawn against a held port).
///
/// Called by [`start_managed_runner`] before it resolves an exe or spawns
/// anything, so it covers every caller — manual start, restart, the
/// `--watchdog` boot auto-start, the crash watchdog and the serving watchdog.
/// Three probes, each honest about its own failure:
///
/// 1. [`crate::process::port::is_port_listening`] (bind probe). Not held →
///    `Ok(())`.
/// 2. [`crate::process::proc_kill::find_pid_on_port`]. `Ok(None)` (the probe
///    RAN and named nobody) → `Ok(())`. `Err(_)` (the probe could not run —
///    no `lsof`/`netstat`) → the holder is UNKNOWN; log it and proceed, since
///    refusal keys on positive evidence only and the spawn's bind failure is
///    the pre-existing backstop.
/// 3. [`crate::process::proc_kill::is_qontinui_runner_pid`]. A runner image →
///    [`SupervisorError::PortHeldByLiveRunner`]; anything else → `Ok(())`.
///
/// Note for tests: on Unix `find_pid_on_port` deliberately excludes the
/// calling process's own PID, so a listener held by the test process itself
/// resolves as `Ok(None)` (step 2), never as a runner.
pub async fn refuse_if_port_held_by_live_runner(port: u16) -> Result<(), SupervisorError> {
    if !crate::process::port::is_port_listening(port) {
        return Ok(());
    }
    let pid = match crate::process::proc_kill::find_pid_on_port(port).await {
        Ok(Some(pid)) => pid,
        Ok(None) => {
            debug!(
                "port {} is held but the listener probe named no PID; not refusing the start \
                 (refusal keys on a positively identified runner image)",
                port
            );
            return Ok(());
        }
        Err(e) => {
            warn!(
                "port {} is held but the listener probe could not run ({}); the holder is \
                 UNKNOWN — proceeding to the spawn, whose bind failure is the backstop",
                port, e
            );
            return Ok(());
        }
    };
    let pid_is_runner = crate::process::proc_kill::is_qontinui_runner_pid(pid);
    if port_held_by_live_runner(true, pid_is_runner) {
        return Err(SupervisorError::PortHeldByLiveRunner { port, pid });
    }
    debug!(
        "port {} is held by non-runner PID {}; not refusing the start on its account",
        port, pid
    );
    Ok(())
}

/// What a stop or restart asks the runner to do with its holder-backed panes
/// when it POSTs the close-request (plan
/// `2026-10-21-graceful-runner-restart-detaches-holder-panes-instead-of-killing-them`,
/// D7).
///
/// **The supervisor only forwards this intent.** The decision of which panes
/// survive, and the mechanism that detaches them, live in the runner; the
/// supervisor is dev-only and nothing a user has depends on it. This type
/// carries the operator's request to the runner, selects which readiness field
/// gates it, and sizes the graceful wait — and nothing else.
///
/// The wire spelling on every restart door is `handoff: bool` (default
/// `false`); read it through [`CloseIntent::from_handoff`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CloseIntent {
    /// Today's close: the close-request carries NO body, every pane is killed,
    /// and the readiness gate reads `safe_to_restart`.
    #[default]
    Kill,
    /// The close-request carries `{"handoff":"holders"}`: the runner detaches
    /// holder-backed panes instead of killing them. The readiness gate reads
    /// `safe_with_handoff` instead (absent = UNKNOWN = refuse), and the
    /// graceful wait is extended to cover the runner's teardown budget.
    HandoffHolders,
}

impl CloseIntent {
    /// The typed value for a wire `handoff` flag. The one place that bool's
    /// polarity is interpreted.
    pub fn from_handoff(handoff: bool) -> Self {
        if handoff {
            CloseIntent::HandoffHolders
        } else {
            CloseIntent::Kill
        }
    }

    pub fn is_handoff(self) -> bool {
        matches!(self, CloseIntent::HandoffHolders)
    }

    /// The close-request body. `None` for [`CloseIntent::Kill`], so a
    /// non-handoff stop sends exactly the bodyless POST it always has.
    pub fn close_request_body(self) -> Option<serde_json::Value> {
        match self {
            CloseIntent::Kill => None,
            CloseIntent::HandoffHolders => Some(serde_json::json!({ "handoff": "holders" })),
        }
    }

    /// How long the stop waits for the runner to exit on its own after the
    /// close-request, before the PID kill. See
    /// [`RUNNER_HANDOFF_GRACEFUL_STOP_TIMEOUT_MS`] for why the handoff wait is
    /// longer and where its value comes from.
    pub fn graceful_stop_timeout(self) -> Duration {
        match self {
            CloseIntent::Kill => Duration::from_millis(RUNNER_GRACEFUL_STOP_TIMEOUT_MS),
            CloseIntent::HandoffHolders => {
                Duration::from_millis(RUNNER_HANDOFF_GRACEFUL_STOP_TIMEOUT_MS)
            }
        }
    }
}

/// Which tree a rebuild compiles **for the primary runner**.
///
/// A two-variant enum rather than a `bool`, deliberately. This was a bare
/// `bool` in the sixth positional slot of [`restart_runner_by_id`], and a
/// literal `true` written there — on a comment's false premise about which
/// runners the caller served — put a binary 384 commits diverged from
/// `origin/main` under the primary for four days (2026-09-09) with only a
/// `WARN` to show for it. A bare `true` no longer compiles at these call
/// sites, so that class of defect is unrepresentable rather than merely
/// tested-for. Plan
/// `2026-09-13-supervisor-per-runner-restart-hardcodes-from-working-tree`.
///
/// **Inert for named/temp runners.** The origin/main path is gated on
/// `is_primary()`, so they compile the live tree whichever variant is passed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BuildTree {
    /// Compile a fresh `origin/main` worktree — provenance `origin_main`, and
    /// the default everywhere, so the primary runs latest-green-main.
    OriginMain,
    /// Compile the live working checkout — provenance `live_tree`. The
    /// deliberate escape hatch for running uncommitted local changes on the
    /// primary; the canonical WIP-test path is a temp runner via spawn-test.
    LiveWorkingTree,
}

impl BuildTree {
    /// The typed value for a wire `from_working_tree` flag. The ONE place that
    /// bool's polarity is interpreted, so the two restart request structs
    /// cannot disagree about it.
    pub fn from_working_tree(from_working_tree: bool) -> Self {
        if from_working_tree {
            BuildTree::LiveWorkingTree
        } else {
            BuildTree::OriginMain
        }
    }

    /// True when this selects the `origin/main` worktree. Named so the call
    /// site reads as a question about the tree, not about a flag's polarity.
    pub fn is_origin_main(self) -> bool {
        matches!(self, BuildTree::OriginMain)
    }

    /// Whether a rebuild of a runner of this kind compiles `origin/main`.
    ///
    /// This is the policy predicate itself: [`restart_after_gate`] decides
    /// with it and the restart routes echo it in their 202 bodies, so the
    /// acknowledgement cannot describe a build the restart does not run.
    pub fn compiles_origin_main(self, is_primary: bool) -> bool {
        is_primary && self.is_origin_main()
    }

    /// The [`BuildSource`] a rebuild of a runner of this kind is recorded
    /// under — the same value `GET /runners` later reports as `build_source`.
    pub fn build_source(self, is_primary: bool) -> BuildSource {
        if self.compiles_origin_main(is_primary) {
            BuildSource::OriginMain
        } else {
            BuildSource::LiveTree
        }
    }
}

/// Restart a specific runner by ID.
///
/// Automated sources are rejected for non-temp runners — see
/// [`automated_restart_blocked`] for the one exception (the in-process serving
/// watchdog) and why the wire `watchdog` value is not it.
///
/// `restart_requested` is latched `true` only while a restart is genuinely in
/// flight: it is set after the readiness gate admits the request and cleared
/// on EVERY exit of the build → stop → start sequence, success or failure
/// (`restart_after_gate` is the single body; this wrapper clears the flag
/// once, before matching its result). Before this shape the flag was cleared
/// only on the success path, so one failed stop or start left it `true` for
/// the runner's lifetime — and the serving watchdog's `SkipOperatorIntent`
/// reads that flag, so its first failed attempt would have silenced it for
/// good (plan `2026-09-03-runner-zombie-serving-watchdog`, Phase 3 vet
/// finding).
///
/// `intent` ([`CloseIntent`]) is the restart's handoff option. With
/// [`CloseIntent::HandoffHolders`] the readiness gate reads the runner's
/// `safe_with_handoff` instead of `safe_to_restart` (absent refuses), the
/// close-request carries `{"handoff":"holders"}`, and the graceful wait is
/// extended. `force` keeps exactly its existing meaning under either intent.
///
/// `initiated_by` is the dev action this restart belongs to, `None` when nothing
/// minted one; see [`start_managed_runner`].
#[allow(clippy::too_many_arguments)]
pub async fn restart_runner_by_id(
    state: &SharedState,
    runner_id: &str,
    rebuild: bool,
    source: RestartSource,
    force: bool,
    build_tree: BuildTree,
    intent: CloseIntent,
    initiated_by: Option<uuid::Uuid>,
) -> Result<(), SupervisorError> {
    let admitted = admit_restart(state, runner_id, rebuild, source, force, intent).await?;
    run_admitted_restart(state, admitted, build_tree, intent, initiated_by).await
}

/// A restart the readiness gate admitted, not yet run. Only
/// [`admit_restart`] makes one and only [`run_admitted_restart`] takes it.
pub struct AdmittedRestart {
    managed: Arc<ManagedRunner>,
    runner_id: String,
    rebuild: bool,
    source: RestartSource,
    /// The readiness override the restart was admitted with, for the gate a
    /// primary rebuild asks again when it had to wait for its spawn container
    /// (`take_origin_main_container`).
    force: bool,
    /// For a primary, the runner's stops as they stood when the restart was
    /// admitted, read BEFORE its readiness probe: a stop asked after this, that
    /// no restart made, abandons a restart that builds ([`StopsSince`]), which
    /// a no-rebuild restart of an optimized primary with no artifact also does.
    /// `None` for every other runner.
    stops_at_admission: Option<StopsSince>,
    /// See [`restart_runner`]. Set through [`Self::pinned_to`].
    exe_pin: Option<std::path::PathBuf>,
    started: std::time::Instant,
}

impl AdmittedRestart {
    /// This restart, starting exactly `exe_pin` when it is `Some`.
    fn pinned_to(mut self, exe_pin: Option<std::path::PathBuf>) -> Self {
        self.exe_pin = exe_pin;
        self
    }
}

/// The front half of [`restart_runner_by_id`]: the automated-source block, the
/// `RestartStarted` diagnostic, the existence check and the readiness gate.
/// Nothing is stopped or latched here.
///
/// Split out so a caller that retries a refusal can mint a dev-action trial
/// only for a restart that will actually run: the serving watchdog is refused
/// on every escalating tick while sessions are live, and minting before the
/// gate would put one refused trial in the ledger per tick for the length of a
/// wedge (hours to days).
pub async fn admit_restart(
    state: &SharedState,
    runner_id: &str,
    rebuild: bool,
    source: RestartSource,
    force: bool,
    intent: CloseIntent,
) -> Result<AdmittedRestart, SupervisorError> {
    if automated_restart_blocked(is_temp_runner(runner_id), &source) {
        let msg = format!(
            "Automated restart of non-temp runner '{}' blocked (source: {}). \
             Only manual restarts — and the supervisor's own serving watchdog — \
             are allowed for user runners.",
            runner_id, source
        );
        warn!("{}", msg);
        return Err(SupervisorError::Validation(msg));
    }

    let restart_start = std::time::Instant::now();

    state
        .diagnostics
        .write()
        .await
        .emit(DiagnosticEventKind::RestartStarted {
            source: source.clone(),
            rebuild,
        });

    // Up-front existence check (option (b) for already-removed ids). A
    // `test-*` runner is auto-removed from `state.runners` when it stops, so
    // a restart on an already-stopped temp id finds nothing here. Reject it
    // cleanly WITHOUT killing or touching anything (we never had a process to
    // act on) and with a message that names the auto-remove so the caller
    // knows to spawn a fresh temp runner rather than restart this dead id.
    let managed = match state.get_runner(runner_id).await {
        Some(m) => m,
        None => {
            // `RunnerNotFound`'s Display prepends "Runner not found: ", so we
            // pass only the descriptive suffix for the temp case and the bare
            // id for the non-temp case to avoid a doubled prefix.
            let detail = if is_temp_runner(runner_id) {
                format!(
                    "{} — ephemeral test runners are auto-removed when stopped and \
                     cannot be restarted; spawn a new one via POST /runners/spawn-test",
                    runner_id
                )
            } else {
                runner_id.to_string()
            };
            return Err(SupervisorError::RunnerNotFound(detail));
        }
    };

    // A primary's baseline for the stops a restart that builds yields to, read before the
    // readiness probe below (up to 15 s): a stop asked during that probe is
    // newer than this rebuild. Read here rather than in the HTTP handler, so
    // a stop asked AND latched during the door's dev-action mint, before this
    // point, is not seen: up to about 2.75 s while coord is slow (the
    // expectations fetch's 750 ms bearer budget plus its 2 s timeout,
    // `dev_action::expectations`), and such a stop is concurrent with the
    // rebuild request. One that latches after this read moves the time and
    // is seen.
    let stops_at_admission = if managed.config.kind().is_primary() {
        Some(StopsSince::of(&*managed.runner.read().await))
    } else {
        None
    };

    // Readiness gate. Evaluated here, at the restart boundary, rather than being
    // left to the nested `stop_runner_by_id` call below — a restart that is
    // going to be refused must be refused BEFORE `restart_requested` is
    // latched, and before a `rebuild` kicks off a 40-minute cargo build whose
    // whole point was to be started.
    if let Err(e) = crate::restart_readiness::enforce(
        state,
        &managed,
        crate::restart_readiness::GateAction::Restart,
        force,
        intent,
    )
    .await
    {
        state
            .diagnostics
            .write()
            .await
            .emit(DiagnosticEventKind::RestartFailed {
                source,
                error: e.to_string(),
            });
        return Err(e);
    }

    Ok(AdmittedRestart {
        managed,
        runner_id: runner_id.to_string(),
        rebuild,
        source,
        force,
        stops_at_admission,
        exe_pin: None,
        started: restart_start,
    })
}

/// The back half of [`restart_runner_by_id`]: latch `restart_requested`, run
/// the (build) → stop → start body, clear the latch on every exit, and record
/// the outcome.
///
/// `initiated_by` is the dev action this restart belongs to, `None` when nothing
/// minted one; see [`start_managed_runner`].
pub async fn run_admitted_restart(
    state: &SharedState,
    admitted: AdmittedRestart,
    build_tree: BuildTree,
    intent: CloseIntent,
    initiated_by: Option<uuid::Uuid>,
) -> Result<(), SupervisorError> {
    let AdmittedRestart {
        managed,
        runner_id,
        rebuild,
        source,
        force,
        stops_at_admission,
        exe_pin,
        started: restart_start,
    } = admitted;
    let runner_id = runner_id.as_str();

    {
        let mut runner = managed.runner.write().await;
        runner.latch_restart();
    }

    // The restart stays cancellable: one whose client went away must not go on to
    // overlap a retry or undo a later stop. But a start already under way outlives
    // it, and the latch must not stay up on that runner, where it would silence the
    // serving watchdog for good. So the latch comes off on every exit, a dropped
    // future or a panic included.
    let latch_held = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let latch = {
        let (managed, held) = (managed.clone(), latch_held.clone());
        CleanupIfDropped::new(async move {
            release_restart_latch(&managed, &held).await;
        })
    };

    // A `test-*` runner's stop keeps its per-instance state for the start half that
    // follows, and the start re-registers the id. A restart cancelled between the two
    // never reaches the failure arm below, so nothing would visit that id again. On
    // the dropped path the guard waits for the lifecycle lock (a start already under
    // way holds it, and re-registers the id first), then reaps when the restart left
    // the state with no owner. The normal path reaps in place, without the lock.
    // Reaps only what THIS restart's own stop kept (`stop_removed_entry`): a second
    // restart of the same runner that lost the race to a stop saw the entry gone
    // without removing it, and the state belongs to the winner.
    let stop_removed_entry = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let orphan_guard = {
        let (state, managed, id) = (state.clone(), managed.clone(), runner_id.to_string());
        let (dropped_state, dropped_managed, dropped_id) =
            (state.clone(), managed.clone(), id.clone());
        let (removed, dropped_removed) = (stop_removed_entry.clone(), stop_removed_entry.clone());
        let dropped_latch = latch_held.clone();
        CleanupIfDropped::new(async move {
            reap_state_orphaned_by_restart(&state, &managed, &id, &removed).await;
        })
        .if_dropped_run(async move {
            reap_orphaned_state_once_free(
                &dropped_state,
                &dropped_managed,
                &dropped_id,
                &dropped_removed,
                &dropped_latch,
            )
            .await;
        })
    };

    // The single in-flight body. Whatever it returns, the latch comes off
    // BEFORE the result is inspected — there is exactly one exit from here.
    let mut acted = false;
    let outcome = restart_after_gate(
        state,
        &managed,
        runner_id,
        rebuild,
        build_tree,
        intent,
        force,
        stops_at_admission,
        StartIntent::of_restart(&source),
        exe_pin,
        initiated_by,
        &mut acted,
        &stop_removed_entry,
    )
    .await;
    // A failure after the body acted is never "nothing ran", whatever the
    // error: mark it so the door records it `Errored`.
    let outcome = outcome.map_err(|e| {
        if acted {
            SupervisorError::after_act(e)
        } else {
            e
        }
    });

    latch.run_now().await;

    match outcome {
        Ok(build_duration) => {
            // Registered again by the start, so this reaps nothing unless a removal landed
            // in the gap after it; it settles the guard.
            orphan_guard.run_now().await;
            state
                .diagnostics
                .write()
                .await
                .emit(DiagnosticEventKind::RestartCompleted {
                    source,
                    rebuild,
                    duration_secs: restart_start.elapsed().as_secs_f64(),
                    build_duration_secs: build_duration,
                });
            Ok(())
        }
        Err(e) => {
            // The stop half kept the temp runner's per-instance state for the
            // start half (`reap_instance_state_on_stop`). If the restart failed
            // before the start re-registered the id (e.g. a failed rebuild),
            // no cleanup path will ever visit that id again — `orphan_guard`
            // reaps all of it, pairing copy included.
            orphan_guard.run_now().await;
            state
                .diagnostics
                .write()
                .await
                .emit(DiagnosticEventKind::RestartFailed {
                    source,
                    error: e.to_string(),
                });
            Err(e)
        }
    }
}

/// Reap a `test-*` runner's per-instance state when a restart left it with no owner
/// ([`orphaned_by_failed_restart`]): the stop dropped the id from the registry and
/// kept that state for a start that never re-registered it.
async fn reap_state_orphaned_by_restart(
    state: &SharedState,
    managed: &Arc<ManagedRunner>,
    runner_id: &str,
    stop_removed_entry: &std::sync::atomic::AtomicBool,
) {
    // Only a `test-*` runner's stop keeps state for its start half.
    if !is_temp_runner(runner_id) {
        return;
    }
    if stop_removed_entry.load(std::sync::atomic::Ordering::SeqCst) {
        reap_if_unregistered(state, managed, runner_id).await;
        return;
    }
    // A peer's stop kept this state. Wait for the lifecycle lock first: a start
    // already under way holds it until it has re-registered the id, and its own
    // restart's latch can come off (a cancelled restart drops it at once) while that
    // start is still running, so the latch alone cannot say no start is pending.
    let _lifecycle = managed.lifecycle.lock().await;
    reap_peer_kept_state_unless_latched(state, managed, runner_id).await;
}

/// State this restart's own stop kept: reap it unless the id is registered again.
async fn reap_if_unregistered(state: &SharedState, managed: &Arc<ManagedRunner>, runner_id: &str) {
    let still_registered = state.get_runner(runner_id).await.is_some();
    if orphaned_by_failed_restart(is_temp_runner(runner_id), still_registered) {
        warn!(
            "Temp runner '{}' was not re-registered by its failed or cancelled restart; \
             reaping the per-instance state its stop kept",
            runner_id
        );
        reap_runner_instance_state(
            &state.config.ambient_user_dirs,
            runner_id,
            &managed.config.name,
        )
        .await;
    }
}

/// State a peer's stop kept (this restart's own stop found the entry gone). Called
/// with the runner's lifecycle lock held. Reaped only when no restart still holds the
/// latch: a peer restart that won the race holds it through its rebuild and start, so
/// its pairing copy is never deleted under it, while a PLAIN stop that kept the state
/// because it read this restart's latch leaves it with no owner once this restart
/// lets go. The caller releases its own latch first; a latch not yet released only
/// makes this skip (a leak), never reap early.
async fn reap_peer_kept_state_unless_latched(
    state: &SharedState,
    managed: &Arc<ManagedRunner>,
    runner_id: &str,
) {
    if managed.runner.read().await.restart_latches > 0 {
        return;
    }
    reap_if_unregistered(state, managed, runner_id).await;
}

/// The dropped path of a cancelled restart's reap: wait for the runner's lifecycle
/// lock, since a start already under way holds it and re-registers the id first, then
/// reap what is left unowned. Not part of `run_admitted_restart`'s own body, which
/// must never take the lock (it is not reentrant, and its start and stop take it).
async fn reap_orphaned_state_once_free(
    state: &SharedState,
    managed: &Arc<ManagedRunner>,
    runner_id: &str,
    stop_removed_entry: &std::sync::atomic::AtomicBool,
    own_latch: &std::sync::atomic::AtomicBool,
) {
    // This restart's latch guard is dropped in its own spawned task, unordered with
    // this one, so release this restart's hold here first (idempotently): otherwise
    // the latch check below can count it and leave a plain-stop-kept state behind.
    release_restart_latch(managed, own_latch).await;
    if !is_temp_runner(runner_id) {
        return;
    }
    let _lifecycle = managed.lifecycle.lock().await;
    if stop_removed_entry.load(std::sync::atomic::Ordering::SeqCst) {
        reap_if_unregistered(state, managed, runner_id).await;
    } else {
        reap_peer_kept_state_unless_latched(state, managed, runner_id).await;
    }
}

/// Release one restart's hold on the latch exactly once, whichever of its guards
/// gets there first (`held` is that restart's own flag).
async fn release_restart_latch(managed: &Arc<ManagedRunner>, held: &std::sync::atomic::AtomicBool) {
    if held.swap(false, std::sync::atomic::Ordering::SeqCst) {
        managed.runner.write().await.unlatch_restart();
    }
}

/// Whether a FAILED restart left a temp runner's per-instance state with no owner:
/// the stop half dropped the id from the registry and kept that state for a
/// start that never re-registered it.
pub(crate) fn orphaned_by_failed_restart(is_temp: bool, still_registered: bool) -> bool {
    is_temp && !still_registered
}

/// The label a primary rebuild holds `.spawn-origin_main` under.
const PRIMARY_REBUILD_TAKER: &str = "the primary's origin/main rebuild";

/// Take `.spawn-origin_main` for a primary rebuild, before the primary is
/// stopped. Free, it is taken at once and the readiness verdict the restart
/// was admitted on is still fresh. Held, the wait is logged and can last a
/// spawn-test's whole build, after which that verdict is stale: sessions may
/// have started on the primary meanwhile. So the gate is asked again once the
/// container is taken, before anything stops, and a refusal releases it.
///
/// A stop requested while the rebuild waited abandons it before that second
/// ask ([`StopsSince::abandons`]): the rebuild would otherwise start a runner
/// that was asked to stop after the rebuild was. `since` is what the rebuild
/// read when it began; `restart_after_gate` asks again before its own stop,
/// inside it, and before its start, waited or not.
async fn take_origin_main_container(
    state: &SharedState,
    managed: &Arc<ManagedRunner>,
    since: StopsSince,
    force: bool,
    intent: CloseIntent,
) -> Result<crate::spawn_worktree::SpawnContainerGuard, SupervisorError> {
    let container =
        crate::spawn_worktree::container_path_for_ref(&state.config.project_dir, "origin/main")?;
    if let Ok(guard) = state
        .spawn_container_locks
        .try_take(&container, PRIMARY_REBUILD_TAKER)
    {
        return Ok(guard);
    }
    let guard = state
        .take_spawn_container_lock(&container, PRIMARY_REBUILD_TAKER)
        .await;
    let abandoned = since.abandons(&*managed.runner.read().await);
    if let Err(e) = abandoned {
        return Err(rebuild_abandoned(state, e).await);
    }
    crate::restart_readiness::enforce(
        state,
        managed,
        crate::restart_readiness::GateAction::Restart,
        force,
        intent,
    )
    .await?;
    Ok(guard)
}

/// Log a primary rebuild's abandonment at `Warn`, and hand the error back.
async fn rebuild_abandoned(state: &SharedState, e: SupervisorError) -> SupervisorError {
    state
        .logs
        .emit(LogSource::Supervisor, LogLevel::Warn, e.to_string())
        .await;
    e
}

/// The refusal a primary rebuild answers with when a stop no restart made was
/// asked after the rebuild began.
fn rebuild_abandoned_error() -> SupervisorError {
    SupervisorError::RebuildAbandoned(
        "primary rebuild abandoned: a stop that no restart made was requested after \
         this rebuild began"
            .to_string(),
    )
}

/// Whether a primary rebuild may go on, given the runner's stop-request time
/// when it began (before any wait for its spawn container) and now,
/// and the one a restart marked as its own stop
/// ([`RunnerState::restart_stop_at`]). A stop latched during the wait is newer
/// than the rebuild request, so it wins: the rebuild is abandoned as a refusal
/// and nothing is stopped or started.
///
/// Two stops do not abandon it. One already latched before the wait does not
/// move the time ([`RunnerState::latch_stop_request`] keeps the earliest), and
/// is the stopped runner this rebuild exists to bring back. One a restart made
/// is that restart's to answer: the container may be held by another primary
/// rebuild, which stops the runner and releases the container before its
/// start, and if that rebuild fails, this one is what brings the runner back.
///
/// A restart's stop is marked as its own only when it set the latched time
/// ([`RunnerState::latch_restart_stop_request`]), so an operator stop latched
/// before a restart's is never read as the restart's.
///
/// This compares latched times only. A stop is latched seconds after it is
/// asked (its own readiness probe, its wait for the lifecycle lock), so
/// [`StopsSince::abandons`] also compares the runner's ask count, and is asked
/// after the wait, again before the restart's own stop, inside that stop
/// (before its probe, and under its lifecycle lock in the write that latches
/// it), and once more before the start, after the build. A stop asked while
/// an earlier stop is still latched, or one asked during the build, is seen
/// there by its ask.
///
/// It errs toward the stop, deliberately: one asked just BEFORE the rebuild
/// read its [`StopsSince`], and still in its readiness probe then, latches
/// later, moves the time, and abandons the rebuild although it was asked
/// first. Ignoring a moved time whenever the ask count is unchanged would fix
/// that, but would also ignore a stop latched by a path that does not count
/// asks, and a wrongly abandoned rebuild starts nothing and is retried, while a
/// wrongly continued one starts a runner someone stopped.
///
/// [`RunnerState::restart_stop_at`]: crate::state::RunnerState::restart_stop_at
/// [`RunnerState::latch_stop_request`]: crate::state::RunnerState::latch_stop_request
/// [`RunnerState::latch_restart_stop_request`]: crate::state::RunnerState::latch_restart_stop_request
fn after_container_wait(
    stop_before: Option<chrono::DateTime<chrono::Utc>>,
    stop_after: Option<chrono::DateTime<chrono::Utc>>,
    restart_stop: Option<chrono::DateTime<chrono::Utc>>,
) -> Result<(), SupervisorError> {
    if stop_after.is_some() && stop_after != stop_before && stop_after != restart_stop {
        return Err(rebuild_abandoned_error());
    }
    Ok(())
}

/// The (build) → stop → start body of [`restart_runner_by_id`], run only
/// after the readiness gate admitted the request and `restart_requested` was
/// latched. Returns the build duration (`None` when no rebuild was asked for).
///
/// A rebuild BUILDS FIRST, with the old runner still serving, and only a
/// successful build goes on to the stop and the start (the swap). A failed
/// build leaves the old runner running. The runner is down only for the swap,
/// not for the whole build (2026-12-05: a `force` rebuild stopped the primary at
/// 13:35:50 and spawned it at 13:58:20 — 22 minutes down for the build alone).
/// Building beside a live runner is safe because every runner runs a COPY of its
/// exe (`start_exe_mode_for_runner`), so the build never writes a locked file.
/// The readiness verdict the restart was admitted on is stale once a build has
/// run (sessions may have started on the still-serving runner), so the gate is
/// asked again after the build, before the stop; `force` keeps its meaning there.
///
/// Kept as a separate function so the caller can clear `restart_requested`
/// exactly once regardless of which step failed — every `?` here lands on the
/// same clearing line in the wrapper.
///
/// Holds the lifecycle lock around neither its stop nor its start: each takes
/// it itself, and the mutex is not reentrant. A start that slips in between
/// makes this one fail `RunnerAlreadyRunning`: ordered, and reported.
///
/// `acted` is set before the build and before the stop are attempted, so the
/// caller can tell a failure that acted on the runner from one that did not.
#[allow(clippy::too_many_arguments)]
async fn restart_after_gate(
    state: &SharedState,
    managed: &Arc<ManagedRunner>,
    runner_id: &str,
    rebuild: bool,
    build_tree: BuildTree,
    intent: CloseIntent,
    force: bool,
    stops_at_admission: Option<StopsSince>,
    start_intent: StartIntent,
    exe_pin: Option<std::path::PathBuf>,
    initiated_by: Option<uuid::Uuid>,
    acted: &mut bool,
    stop_removed_entry: &std::sync::atomic::AtomicBool,
) -> Result<Option<f64>, SupervisorError> {
    // A primary rebuild of origin/main builds in `.spawn-origin_main`, the
    // container every default spawn-test builds in. Take it first and hold it
    // across the prepare and the build: a wait for it can last a spawn-test's
    // whole build, and that wait (like the build itself) passes with the
    // primary still serving. After such a wait the readiness
    // verdict this restart was admitted on is stale, so
    // `take_origin_main_container` asks the gate again, before anything stops.
    //
    // Every primary rebuild, from either tree, yields to a stop no restart
    // made that is asked after it was admitted: `yields_to`, read by
    // `admit_restart` before its readiness probe ([`StopsSince`]), and checked
    // again after any container wait, after the build (before the stop) and
    // inside the stop. The build can last most of an hour, and a stop asked in
    // it is newer than the rebuild whether or not the rebuild had to wait.
    let is_primary = managed.config.kind().is_primary();
    let yields_to = if rebuild { stops_at_admission } else { None };
    let container_guard = match yields_to {
        Some(since) if build_tree.compiles_origin_main(is_primary) => {
            Some(take_origin_main_container(state, managed, since, force, intent).await?)
        }
        _ => None,
    };
    // The second readiness ask can take seconds: a stop requested during it
    // abandons the rebuild too, whether or not a stop is still needed below.
    if let Some(since) = yields_to {
        let abandoned = since.abandons(&*managed.runner.read().await);
        if let Err(e) = abandoned {
            return Err(rebuild_abandoned(state, e).await);
        }
    }

    // Rebuild if requested (global — single binary).
    //
    // Phase B: the PRIMARY rebuild defaults to building a fresh `origin/main`
    // worktree (provenance `origin_main`) so the primary always runs
    // latest-green-main and never compiles the contested working checkout.
    // `BuildTree::LiveWorkingTree` is the escape hatch back to the legacy
    // live-tree build. Non-primary runners (named/temp) keep the legacy
    // live-tree build unconditionally — origin/main pinning is a
    // primary-only policy.
    let build_duration = if rebuild {
        *acted = true;
        let build_start = std::time::Instant::now();
        match &container_guard {
            Some(container) => primary_rebuild_from_origin_main(state, container).await?,
            None if is_primary => {
                crate::process::primary_start::primary_build_live_tree(state).await?
            }
            None => crate::build_monitor::run_cargo_build(state).await?,
        }
        Some(build_start.elapsed().as_secs_f64())
    } else {
        None
    };
    // Done with the container: the exe the build produced is in the build
    // slot, and the start below reads nothing from the tree.
    drop(container_guard);

    // An optimized primary with nothing startable builds now, with the old
    // runner still serving, and a failure leaves it running: nothing has been
    // stopped. From here such a restart is a rebuild, so it yields to the same
    // stops and asks the readiness gate again.
    let mut built = rebuild;
    let exe = match exe_pin {
        Some(pin) => StartExe::Pinned(pin),
        None => match prepare_start_of(state, managed, start_intent).await {
            Ok(Some(prepared)) => {
                built |= prepared.built;
                StartExe::Prepared(prepared.resolved)
            }
            Ok(None) => StartExe::Resolve,
            Err(e) => {
                *acted = true;
                return Err(e);
            }
        },
    };
    *acted = built;
    let yields_to = if built { stops_at_admission } else { None };

    // A stop asked during the build (most of an hour) wins too: the runner is
    // left as that stop left it (stopped), nothing here stops or starts it,
    // and the failure reads as one that acted. A stop asked between this check
    // and the start's lifecycle lock is seen inside the stop below, or not at
    // all once that stop has run.
    if let Some(since) = yields_to {
        let abandoned = since.abandons(&*managed.runner.read().await);
        if let Err(e) = abandoned {
            return Err(rebuild_abandoned(state, e).await);
        }
    }

    // The build ran with the old runner serving, so the readiness verdict this
    // restart was admitted on is stale: sessions may have started on it during
    // the build. Ask again before anything stops. A refusal leaves the old
    // runner running; the exe the build produced stays in its build slot, so a
    // later restart without a rebuild starts it. `force` overrides here as it
    // did at admission. A restart that built nothing keeps its one decision.
    if built {
        if let Err(e) = crate::restart_readiness::enforce(
            state,
            managed,
            crate::restart_readiness::GateAction::Restart,
            force,
            intent,
        )
        .await
        {
            state
                .logs
                .emit(
                    LogSource::Supervisor,
                    LogLevel::Warn,
                    format!(
                        "Rebuild-restart of runner '{}': the build succeeded but the swap was \
                         refused after it ({}); the old runner keeps running and the new exe \
                         waits in its build slot",
                        runner_id, e
                    ),
                )
                .await;
            return Err(e);
        }
    }

    // The chosen exe may have gone since (an LKG dir wiped, a build replacing
    // it): find out while the old runner still serves.
    let chosen = match &exe {
        StartExe::Pinned(path) => Some(path),
        StartExe::Prepared(resolved) => Some(&resolved.path),
        StartExe::Resolve => None,
    };
    if let Some(path) = chosen.filter(|path| !path.exists()) {
        return Err(SupervisorError::Process(format!(
            "restart of runner '{runner_id}' abandoned before its stop: the exe it chose, \
             {path:?}, is missing. Nothing was stopped; rebuild to repopulate it."
        )));
    }

    // Stop on EVIDENCE OF LIFE, not on `running`. For a user-managed runner
    // `running` mirrors the last `/health` probe, so a wedged primary — the
    // process alive and holding its port, the API silent — reads
    // `running == false`. Gating the stop on that flag skipped the stop and
    // spawned a second runner against the held port (finding S2, PID 247696).
    // The port-level fact comes from the per-runner `CachedPortHealth`
    // (`managed.cached_health`), the same snapshot the liveness classifier
    // reads — never from the SSE `CachedRunnerHealth` vector.
    let (running, pid, newest_spawn_up) = {
        let runner = managed.runner.read().await;
        let spawns = managed.recent_spawns.read().await;
        (
            runner.running,
            runner.pid,
            newest_spawn_is_up(runner.started_at, &spawns),
        )
    };
    let port_open = managed.cached_health.read().await.runner_port_open;
    let mut removed_by_its_stop = false;
    if restart_should_stop(running, pid, port_open, newest_spawn_up) {
        if !running {
            info!(
                "Restart of runner '{}': tracked running=false but pid={:?}, port_open={}, \
                 newest_spawn_up={} — stopping the live process before starting (S2 guard)",
                runner_id, pid, port_open, newest_spawn_up
            );
        }
        // `force: true` — NOT a bypass. The readiness verdict was already
        // evaluated (and logged) at the restart boundary in the caller;
        // re-probing here would pay a second HTTP round trip and, worse,
        // could refuse a restart the caller was already granted because a
        // session appeared in between. One decision per operator request —
        // unless the request waited for its spawn container first, in which
        // case `take_origin_main_container` already asked again, or it built,
        // in which case the gate was asked again just above.
        // `intent` rides along so a handoff restart's close-request carries
        // the handoff body and gets the extended graceful wait.
        // A stop requested since the check above abandons it inside the stop,
        // before anything is latched or killed: the stop acted on nothing.
        *acted = true;
        let stopped = match stop_runner_as(
            state,
            runner_id,
            true,
            intent,
            StopCause::Restart { yields_to },
        )
        .await
        {
            Err(e @ SupervisorError::RebuildAbandoned(_)) => {
                // The stop acted on nothing; a build before it did.
                *acted = built;
                return Err(rebuild_abandoned(state, e).await);
            }
            stopped => stopped?,
        };
        // Before anything that can be cancelled: the reap of a cancelled restart
        // reads it.
        stop_removed_entry.store(stopped.removed_entry, std::sync::atomic::Ordering::SeqCst);
        #[cfg(test)]
        after_stop_seam(runner_id).await;
        // What the stop itself reports, decided under the lifecycle lock: a
        // registry read here would also count a `DELETE` that landed after the
        // lock was released, and re-insert a runner the operator deleted.
        removed_by_its_stop = stopped.removed_entry;
    }

    // Start.
    //
    // Use the `managed` Arc we already hold rather than re-looking-up by id:
    // stopping a `test-*` runner auto-removes its id from `state.runners`, so
    // an id lookup would 404 with "Runner not found" even
    // though we have the full config in hand. `start_runner_from`
    // re-inserts the id its own stop removed (`StartAs::Restart`), so a
    // restart of a *running* temp runner re-spawns on the SAME port instead
    // of stranding it. An entry anything else removed stays removed, and the
    // start fails `RunnerNotFound`. For non-temp runners the id was never
    // removed by the stop, so this is equivalent to the by-id path.
    start_runner_from(
        state,
        managed,
        initiated_by,
        StartAs::Restart {
            removed_by_its_stop,
        },
        exe,
    )
    .await?;

    Ok(build_duration)
}

/// Stop the runner process (primary). Attempts graceful shutdown, then force kill.
/// Legacy stop — targets the primary runner. Allowed for manual use.
/// `force` was `_force` here too — parsed by `POST /runner/stop`, threaded all
/// the way down, and dropped on the floor. It now reaches the readiness gate.
pub async fn stop_runner(state: &SharedState, force: bool) -> Result<(), SupervisorError> {
    let primary = state
        .get_primary()
        .await
        .ok_or_else(|| SupervisorError::Other("No primary runner configured".to_string()))?;

    stop_runner_by_id(state, &primary.config.id, force, CloseIntent::Kill)
        .await
        .map(|_| ())
}

/// The `exe_pin` of a [`restart_runner`] that pins nothing: its start resolves
/// its own exe. Named, so no call carries a bare `None` that could be taken for
/// a missing initiating action (`no_production_start_goes_unminted`).
pub const NO_EXE_PIN: Option<std::path::PathBuf> = None;

/// Legacy restart wrapper — targets the primary runner.
/// Only manual restarts are allowed; automated sources are rejected.
///
/// `build_tree` (Phase B): [`BuildTree::OriginMain`] — the default at every
/// door — materializes a fresh `origin/main` worktree and compiles THAT
/// (provenance `origin_main`), so the primary always runs latest-green-main;
/// [`BuildTree::LiveWorkingTree`] compiles the live working tree (legacy
/// `live_tree` behavior). Only consulted on the primary rebuild path inside
/// [`restart_runner_by_id`].
///
/// `exe_pin` starts exactly that exe (the LKG) in place of the one resolution
/// would pick. It travels with this restart as a value, never through the
/// runner's shared `source_exe_override`, so a restart that is refused, or one
/// that overlaps this one, can neither set nor clear it.
#[allow(clippy::too_many_arguments)]
pub async fn restart_runner(
    state: &SharedState,
    rebuild: bool,
    source: RestartSource,
    force: bool,
    build_tree: BuildTree,
    intent: CloseIntent,
    exe_pin: Option<std::path::PathBuf>,
    initiated_by: Option<uuid::Uuid>,
) -> Result<(), SupervisorError> {
    let primary = state
        .get_primary()
        .await
        .ok_or_else(|| SupervisorError::Other("No primary runner configured".to_string()))?;

    let admitted = admit_restart(state, &primary.config.id, rebuild, source, force, intent)
        .await?
        .pinned_to(exe_pin);
    run_admitted_restart(state, admitted, build_tree, intent, initiated_by).await
}

/// Implementation backing `POST /runners/{id}/rebuild-and-restart` (Item E
/// of the supervisor cleanup plan).
///
/// Sequence: stop → cargo build → start. Returns a JSON envelope containing
/// the same `build_result` shape used by spawn-test plus stop/build/start
/// timestamps. Rejects the primary outright — the supervisor never
/// rebuilds-and-restarts a user-managed primary runner.
///
/// On build failure this returns the cargo error directly (no automatic
/// stale-binary fallback). The runner is left stopped — callers can hit
/// `/runners/{id}/start` if they want to revive it from the previous slot
/// exe.
///
/// `initiated_by` is the dev action this rebuild belongs to, recorded on the
/// start's spawn ring entry; see [`start_managed_runner`].
pub async fn rebuild_and_restart_by_id(
    state: &SharedState,
    runner_id: &str,
    body: crate::routes::runners::RebuildAndRestartRequest,
    initiated_by: Option<uuid::Uuid>,
) -> Result<serde_json::Value, SupervisorError> {
    let managed = state
        .get_runner(runner_id)
        .await
        .ok_or_else(|| SupervisorError::RunnerNotFound(runner_id.to_string()))?;

    if managed.config.kind().is_primary() {
        return Err(SupervisorError::Validation(
            "cannot_rebuild_primary: refusing to rebuild a user-managed primary runner".to_string(),
        ));
    }

    // This is a restart, so it latches `restart_requested` like
    // [`run_admitted_restart`] does. Without the latch a `test-*` runner's stop
    // reaps the per-instance state (pairing copy, config, dev logs) that the start
    // below brings the same id back to (`reap_instance_state_on_stop`), and the
    // serving watchdog does not skip the runner as one being restarted. The latch
    // comes off on every exit.
    managed.runner.write().await.latch_restart();
    let latch_held = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let mut latch = Some({
        let (managed, held) = (managed.clone(), latch_held.clone());
        CleanupIfDropped::new(async move {
            release_restart_latch(&managed, &held).await;
        })
    });
    // The state the stop kept is reaped when the rebuild or the start fails before
    // the id is registered again, as [`run_admitted_restart`]'s guard does, and only
    // while this call's own stop removed the entry and its start has not put it back
    // (the body clears `stop_removed_entry` once the start returns). On a dropped
    // task (a panic, a runtime shutdown) the reap waits for the lifecycle lock first.
    let stop_removed_entry = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let orphan_guard = {
        let (state, managed, id) = (state.clone(), managed.clone(), runner_id.to_string());
        let (dropped_state, dropped_managed, dropped_id) =
            (state.clone(), managed.clone(), id.clone());
        let (removed, dropped_removed) = (stop_removed_entry.clone(), stop_removed_entry.clone());
        let dropped_latch = latch_held.clone();
        CleanupIfDropped::new(async move {
            reap_state_orphaned_by_restart(&state, &managed, &id, &removed).await;
        })
        .if_dropped_run(async move {
            reap_orphaned_state_once_free(
                &dropped_state,
                &dropped_managed,
                &dropped_id,
                &dropped_removed,
                &dropped_latch,
            )
            .await;
        })
    };
    let outcome = rebuild_and_restart_latched(
        state,
        &managed,
        runner_id,
        body,
        initiated_by,
        &stop_removed_entry,
        &mut latch,
    )
    .await;
    if let Some(latch) = latch.take() {
        latch.run_now().await;
    }
    orphan_guard.run_now().await;
    outcome
}

/// The body of [`rebuild_and_restart_by_id`], run with `restart_requested` latched.
/// The latch comes off once the start has returned, before the optional health
/// wait, as in [`run_admitted_restart`]; the caller takes it off on every other exit.
async fn rebuild_and_restart_latched(
    state: &SharedState,
    managed: &Arc<ManagedRunner>,
    runner_id: &str,
    body: crate::routes::runners::RebuildAndRestartRequest,
    initiated_by: Option<uuid::Uuid>,
    stop_removed_entry: &std::sync::atomic::AtomicBool,
    latch: &mut Option<CleanupIfDropped>,
) -> Result<serde_json::Value, SupervisorError> {
    let runner_name = managed.config.name.clone();
    let source_label = if body.source.is_empty() {
        "rebuild-and-restart".to_string()
    } else {
        format!("rebuild-and-restart:{}", body.source)
    };

    state
        .logs
        .emit(
            LogSource::Supervisor,
            LogLevel::Info,
            format!(
                "rebuild-and-restart: stopping runner '{}' (source={})",
                runner_name, source_label
            ),
        )
        .await;

    // Step 1: stop. Best-effort — if the runner is already stopped this
    // returns NotRunning which we tolerate.
    let stopped_at = chrono::Utc::now();
    // `body.force` was documented as "Reserved for future 'force unprotect'
    // semantics. Currently a no-op" and carried `#[allow(dead_code)]`. It is
    // no longer a no-op: it is the readiness-gate override, same meaning as on
    // `/runners/{id}/stop` and `/runners/{id}/restart`.
    // `stopped` is whether this call actually stopped a running runner: a build
    // or start failure after that has acted on the runner (see `AfterAct`).
    // `removed_by_its_stop` is what the stop reports under its lifecycle lock, never
    // a registry read after it: that would count a `DELETE` in the gap. No stop
    // ran on `RunnerNotRunning`, so it removed nothing.
    let (stopped, removed_by_its_stop) =
        match stop_runner_by_id(state, runner_id, body.force, body.close_intent()).await {
            Ok(outcome) => (true, outcome.removed_entry),
            Err(SupervisorError::RunnerNotRunning) => (false, false),
            Err(e) => return Err(e),
        };
    stop_removed_entry.store(removed_by_its_stop, std::sync::atomic::Ordering::SeqCst);
    #[cfg(test)]
    after_stop_seam(runner_id).await;

    // Step 2: rebuild.
    let rebuilt_at = chrono::Utc::now();
    let build_outcome = crate::build_monitor::run_cargo_build_with_requester(
        state,
        Some(format!("rebuild-and-restart:{}", runner_id)),
    )
    .await;

    let (build_attempted, build_succeeded, build_error): (bool, Option<bool>, Option<String>) =
        match build_outcome {
            Ok(()) => (true, Some(true), None),
            Err(e) if stopped => return Err(SupervisorError::after_act(e)),
            Err(e) => return Err(e),
        };

    // Step 3: start. The build already ran (and the stop, when the runner was
    // up), so a refused start is a failure of the action, not "nothing ran".
    let started_at = chrono::Utc::now();
    start_managed_runner(
        state,
        managed,
        initiated_by,
        StartAs::Restart {
            removed_by_its_stop,
        },
    )
    .await
    .map_err(SupervisorError::after_act)?;
    // The start registered the id again, so the kept state has an owner: a later
    // removal (a peer restart's stop during the health wait below) is that
    // owner's to account for, never this call's to reap.
    stop_removed_entry.store(false, std::sync::atomic::Ordering::SeqCst);
    if let Some(latch) = latch.take() {
        latch.run_now().await;
    }
    state
        .logs
        .emit(
            LogSource::Supervisor,
            LogLevel::Info,
            format!(
                "rebuild-and-restart: runner '{}' restarted (source={})",
                runner_name, source_label
            ),
        )
        .await;

    // Step 4: optional wait for /health.
    let mut wait_ms: u64 = 0;
    if body.wait {
        let timeout_secs = body.wait_timeout_secs.unwrap_or(120);
        let timeout = std::time::Duration::from_secs(timeout_secs);
        let poll_interval = std::time::Duration::from_secs(2);
        let start = std::time::Instant::now();
        let port = managed.config.port;
        let health_url = format!("{}/health", crate::loopback::runner_loopback_base(port));
        let client = reqwest::Client::new();

        while start.elapsed() < timeout {
            tokio::time::sleep(poll_interval).await;
            if let Ok(resp) = client
                .get(&health_url)
                .timeout(crate::config::health_wait_request_timeout(
                    timeout,
                    start.elapsed(),
                ))
                .send()
                .await
            {
                if resp.status().is_success() {
                    wait_ms = start.elapsed().as_millis() as u64;
                    break;
                }
            }
        }
        if wait_ms == 0 {
            wait_ms = start.elapsed().as_millis() as u64;
        }
    }

    // Build the response. Mirror spawn-test/spawn-named's build_result shape.
    let exe_meta = resolve_source_exe(state)
        .await
        .ok()
        .and_then(|p| binary_meta(&p));
    let post_build_slot_id = *state.build_pool.last_successful_slot.read().await;
    let build_result = crate::routes::runners::build_result_json(
        build_attempted,
        build_succeeded,
        false,
        build_error.as_deref(),
        post_build_slot_id,
        exe_meta.as_ref(),
    );

    Ok(serde_json::json!({
        "id": runner_id,
        "build_result": build_result,
        "stopped_at": stopped_at.to_rfc3339(),
        "rebuilt_at": rebuilt_at.to_rfc3339(),
        "started_at": started_at.to_rfc3339(),
        "wait_ms": wait_ms,
    }))
}

#[cfg(test)]
mod tests;
