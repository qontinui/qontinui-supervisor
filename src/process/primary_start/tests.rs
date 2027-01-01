#![cfg(test)]

//! Tests for the optimized primary's start decisions (plan
//! `2026-10-19-primary-runner-is-a-debug-build-and-nothing-shows-it`, Phase 5,
//! review round 1). The build step and the profile support are injected, so
//! every arm runs without cargo.

use super::*;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use crate::build_profile::RunnerBuildProfile;
use crate::config::RUNNER_BIN_NAME;

const WITHOUT_PROFILE: &str = "[workspace]\nmembers = []\n[profile.release]\nopt-level = 2\n";

fn with_profile() -> String {
    format!("{WITHOUT_PROFILE}[profile.release-checked]\ninherits = \"release\"\n")
}

/// A state whose runner tree lives under `root`. The profile is passed
/// explicitly so an ambient `QONTINUI_SUPERVISOR_PRIMARY_BUILD_PROFILE`
/// cannot change the fixture.
fn state_under(root: &std::path::Path) -> SharedState {
    use clap::Parser;
    let src_tauri = root.join("qontinui-runner").join("src-tauri");
    std::fs::create_dir_all(&src_tauri).expect("mkdir");
    // The sibling a workspace root is known by: with it a primary build gets as
    // far as its locks, and then fails at once, because nothing here is a git
    // repository.
    std::fs::create_dir_all(root.join("qontinui-schemas")).expect("mkdir");
    let project_dir = src_tauri.to_string_lossy().into_owned();
    let config = crate::config::SupervisorConfig::from_args(crate::config::CliArgs::parse_from([
        "test",
        "--project-dir",
        project_dir.as_str(),
        "--primary-build-profile",
        "release-checked",
    ]));
    let mut config = config;
    // A fixed two-slot pool, so no test depends on this machine's sizing.
    config.build_pool = crate::config::BuildPoolConfig::fixed(2);
    Arc::new(crate::state::SupervisorState::new(config))
}

fn write_file(p: &std::path::Path, bytes: &[u8]) {
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, bytes).unwrap();
}

fn write_lkg(state: &SharedState, profile: RunnerBuildProfile) {
    let dir = state.config.lkg_dir(profile);
    write_file(&dir.join(RUNNER_BIN_NAME), b"lkg");
    std::fs::write(
        dir.join("lkg.json"),
        format!(
            r#"{{"built_at":"2026-10-24T01:00:00Z","source_slot":0,"exe_size":3,"sha":"abc","source":"origin_main","profile":"{}"}}"#,
            profile.cargo_name()
        ),
    )
    .unwrap();
}

/// A build step that must never run.
fn no_build() -> impl FnOnce() -> std::future::Ready<Result<(), SupervisorError>> {
    || panic!("this start must not build in the foreground")
}

/// Whether any entry, in EITHER log buffer, contains `needle`: a
/// `LogSource::Build` entry lands only in the build buffer, which `history()`
/// does not read.
async fn logged(state: &SharedState, needle: &str) -> bool {
    state
        .logs
        .merged_history()
        .await
        .iter()
        .any(|e| e.message.contains(needle))
}

fn primary_copy_dir(state: &SharedState, profile: RunnerBuildProfile) -> String {
    let primary = crate::config::RunnerConfig::default_primary();
    let p = state.config.runner_exe_copy_path_for(&primary, profile);
    p.strip_prefix(state.config.runner_npm_dir())
        .unwrap()
        .to_string_lossy()
        .replace('\\', "/")
}

// ── B1: the build tree must declare the profile ─────────────────────────────

#[test]
fn profile_support_names_a_tree_without_release_checked() {
    let rc = RunnerBuildProfile::ReleaseChecked;
    assert_eq!(
        profile_support_from_manifest(Some(&with_profile()), "x", rc),
        ProfileSupport::Supported
    );
    match profile_support_from_manifest(Some(WITHOUT_PROFILE), "origin/main:Cargo.toml", rc) {
        ProfileSupport::Missing(cause) => {
            assert!(cause.contains("[profile.release-checked]"), "{cause}");
            assert!(cause.contains("origin/main:Cargo.toml"), "{cause}");
            assert!(cause.contains("Phase 3"), "{cause}");
        }
        other => panic!("{other:?}"),
    }
    match profile_support_from_manifest(None, "x", rc) {
        ProfileSupport::Missing(cause) => assert!(cause.contains("could not be read"), "{cause}"),
        other => panic!("an unreadable manifest is not support: {other:?}"),
    }
}

#[tokio::test]
async fn build_tree_profile_support_reads_the_live_tree_manifest() {
    let tmp = tempfile::TempDir::new().unwrap();
    let state = state_under(tmp.path());
    let rc = RunnerBuildProfile::ReleaseChecked;
    let live = BuildTree::LiveWorkingTree;
    assert!(!build_tree_profile_support(&state, rc, live)
        .await
        .is_supported());
    let manifest = state.config.runner_npm_dir().join("Cargo.toml");
    std::fs::write(&manifest, WITHOUT_PROFILE).unwrap();
    assert!(!build_tree_profile_support(&state, rc, live)
        .await
        .is_supported());
    std::fs::write(&manifest, with_profile()).unwrap();
    assert!(build_tree_profile_support(&state, rc, live)
        .await
        .is_supported());
    // dev is cargo's built-in profile.
    std::fs::write(&manifest, "").unwrap();
    assert!(
        build_tree_profile_support(&state, RunnerBuildProfile::Dev, live)
            .await
            .is_supported()
    );
}

/// The pre-check runs before the worktree prep and any frontend build: a tree with no `[profile.release-checked]` is refused with
/// the cause named, and the primary build dir is never touched.
#[tokio::test]
async fn primary_build_refuses_up_front_when_the_tree_lacks_the_profile() {
    let tmp = tempfile::TempDir::new().unwrap();
    let state = state_under(tmp.path());
    std::fs::write(
        state.config.runner_npm_dir().join("Cargo.toml"),
        WITHOUT_PROFILE,
    )
    .unwrap();
    let err = primary_build(&state, PrimaryTree::LiveTree, BuildNeed::Always)
        .await
        .expect_err("no profile, no build");
    let msg = err.to_string();
    assert!(msg.contains("unavailable"), "{msg}");
    assert!(msg.contains("[profile.release-checked]"), "{msg}");
    assert!(state.build_pool.primary_slot.busy.read().await.is_none());
    assert!(!state.config.primary_target_dir().exists());
    assert!(state.build_pool.primary_build_lock.try_lock().is_ok());
}

// ── M2 / m5: an unattended start never waits for a cold build ───────────────

#[tokio::test]
async fn an_unattended_start_takes_the_dev_lkg_at_once_and_kicks_a_background_build() {
    let tmp = tempfile::TempDir::new().unwrap();
    let state = state_under(tmp.path());
    write_lkg(&state, RunnerBuildProfile::Dev);

    let p = prepare_optimized_primary(
        &state,
        RunnerBuildProfile::ReleaseChecked,
        StartIntent::Unattended,
        no_build(),
    )
    .await
    .expect("an unattended start falls back");
    assert_eq!(p.resolved.profile, RunnerBuildProfile::Dev);
    assert_eq!(
        p.resolved.origin,
        ExeOrigin::LkgFallback(RunnerBuildProfile::Dev)
    );
    assert_eq!(
        p.resolved.path,
        state.config.lkg_exe_path(RunnerBuildProfile::Dev)
    );
    let why = p
        .resolved
        .profile_fallback
        .as_deref()
        .expect("fallback reason");
    assert!(why.contains("UNATTENDED"), "{why}");
    assert!(p.kick_background_build);
    assert!(logged(&state, "DEBUG PRIMARY FALLBACK").await);
    // The deployed copy lands in the directory of what it holds.
    assert_eq!(
        primary_copy_dir(&state, p.resolved.profile),
        format!(
            "target/debug/qontinui-runner-primary{}",
            std::env::consts::EXE_SUFFIX
        )
    );
}

/// Round 2, item 1: a COLD box (nothing at all to start) is not refused — an
/// unattended start builds in the foreground, because nothing else could be
/// started (a restart still stops the old process only after the build).
#[tokio::test]
async fn an_unattended_start_on_a_cold_box_builds_in_the_foreground() {
    let tmp = tempfile::TempDir::new().unwrap();
    let state = state_under(tmp.path());
    let built = state
        .config
        .primary_exe_path(RunnerBuildProfile::ReleaseChecked);
    let target = built.clone();
    let p = prepare_optimized_primary(
        &state,
        RunnerBuildProfile::ReleaseChecked,
        StartIntent::Unattended,
        move || {
            write_file(&target, b"cold-built");
            std::future::ready(Ok(()))
        },
    )
    .await
    .expect("a cold box builds");
    assert_eq!(
        p.resolved.origin,
        ExeOrigin::PrimaryBuildDir(RunnerBuildProfile::ReleaseChecked)
    );
    assert_eq!(p.resolved.path, built);
    assert!(p.resolved.profile_fallback.is_none());
    assert!(!p.kick_background_build);
    assert!(p.built, "time passed in the foreground build");
}

/// m5 nit: a dev slot whose provenance says `override` is never the last
/// resort while another slot is clean.
#[tokio::test]
async fn an_override_dev_slot_is_skipped_for_a_clean_one() {
    let tmp = tempfile::TempDir::new().unwrap();
    let state = state_under(tmp.path());
    for id in [0, 1] {
        write_file(&state.config.runner_exe_path_for_slot(id), b"dev-slot");
    }
    let override_prov = r#"{"sha":"f00","source":"override","built_from":"/ws/.spawn-feat","built_at":"2026-10-24T00:00:00Z"}"#;
    std::fs::write(
        state
            .config
            .runner_exe_path_for_slot(0)
            .with_file_name(crate::process::manager::SLOT_PROVENANCE_SIDECAR_FILENAME),
        override_prov,
    )
    .unwrap();
    let p = prepare_optimized_primary(
        &state,
        RunnerBuildProfile::ReleaseChecked,
        StartIntent::Unattended,
        no_build(),
    )
    .await
    .unwrap();
    assert_eq!(p.resolved.origin, ExeOrigin::Slot(1));
}

/// m5: with no dev LKG an unattended start takes an existing dev slot exe.
#[tokio::test]
async fn an_unattended_start_with_no_dev_lkg_takes_a_dev_slot_exe() {
    let tmp = tempfile::TempDir::new().unwrap();
    let state = state_under(tmp.path());
    let slot0 = state.config.runner_exe_path_for_slot(0);
    write_file(&slot0, b"dev-slot");
    let p = prepare_optimized_primary(
        &state,
        RunnerBuildProfile::ReleaseChecked,
        StartIntent::Unattended,
        no_build(),
    )
    .await
    .expect("the dev slot exe is the last resort");
    assert_eq!(p.resolved.origin, ExeOrigin::Slot(0));
    assert_eq!(p.resolved.path, slot0);
    assert_eq!(p.resolved.profile, RunnerBuildProfile::Dev);
    assert!(p.resolved.profile_fallback.is_some());
    assert!(logged(&state, "DEBUG PRIMARY FALLBACK").await);
}

/// A cold box whose foreground build fails is refused, naming the failure.
#[tokio::test]
async fn an_unattended_cold_box_whose_build_fails_refuses_naming_it() {
    let tmp = tempfile::TempDir::new().unwrap();
    let state = state_under(tmp.path());
    let err = prepare_optimized_primary(
        &state,
        RunnerBuildProfile::ReleaseChecked,
        StartIntent::Unattended,
        || std::future::ready(Err(SupervisorError::BuildFailed("cold-boom".to_string()))),
    )
    .await
    .expect_err("nothing to start");
    let msg = err.to_string();
    assert!(msg.contains("cold-boom"), "{msg}");
    assert!(msg.contains("no dev artifact"), "{msg}");
}

/// The release-checked LKG is still optimized, so it comes before any dev
/// artifact, with no fallback reason.
#[tokio::test]
async fn the_release_checked_lkg_beats_every_dev_artifact() {
    let tmp = tempfile::TempDir::new().unwrap();
    let state = state_under(tmp.path());
    write_lkg(&state, RunnerBuildProfile::Dev);
    write_lkg(&state, RunnerBuildProfile::ReleaseChecked);
    let p = prepare_optimized_primary(
        &state,
        RunnerBuildProfile::ReleaseChecked,
        StartIntent::Unattended,
        no_build(),
    )
    .await
    .unwrap();
    assert_eq!(
        p.resolved.origin,
        ExeOrigin::LkgFallback(RunnerBuildProfile::ReleaseChecked)
    );
    assert_eq!(p.resolved.profile, RunnerBuildProfile::ReleaseChecked);
    assert!(p.resolved.profile_fallback.is_none());
    assert!(p.kick_background_build, "refresh the optimized artifact");
}

#[tokio::test]
async fn a_startable_artifact_is_used_without_building_or_kicking() {
    let tmp = tempfile::TempDir::new().unwrap();
    let state = state_under(tmp.path());
    let built = state
        .config
        .primary_exe_path(RunnerBuildProfile::ReleaseChecked);
    write_file(&built, b"optimized");
    for intent in [StartIntent::Operator, StartIntent::Unattended] {
        let p = prepare_optimized_primary(
            &state,
            RunnerBuildProfile::ReleaseChecked,
            intent,
            no_build(),
        )
        .await
        .unwrap();
        assert_eq!(p.resolved.path, built);
        assert!(!p.kick_background_build);
        assert!(!p.built);
    }
}

// ── The operator arm: build now, never fall back to debug ───────────────────

#[tokio::test]
async fn an_operator_build_failure_refuses_and_never_takes_the_dev_lkg() {
    let tmp = tempfile::TempDir::new().unwrap();
    let state = state_under(tmp.path());
    write_lkg(&state, RunnerBuildProfile::Dev);
    let built = Arc::new(AtomicBool::new(false));
    let flag = built.clone();
    let err = prepare_optimized_primary(
        &state,
        RunnerBuildProfile::ReleaseChecked,
        StartIntent::Operator,
        move || {
            flag.store(true, Ordering::SeqCst);
            std::future::ready(Err(SupervisorError::BuildFailed("boom".to_string())))
        },
    )
    .await
    .expect_err("an operator start refuses");
    assert!(
        built.load(Ordering::SeqCst),
        "the operator start built first"
    );
    let msg = err.to_string();
    assert!(msg.contains("boom"), "{msg}");
    assert!(
        msg.contains("never falls back to a debug/ artifact"),
        "{msg}"
    );
    assert!(!logged(&state, "DEBUG PRIMARY FALLBACK").await);
}

#[tokio::test]
async fn an_operator_build_success_starts_the_fresh_artifact() {
    let tmp = tempfile::TempDir::new().unwrap();
    let state = state_under(tmp.path());
    let built = state
        .config
        .primary_exe_path(RunnerBuildProfile::ReleaseChecked);
    let target = built.clone();
    let p = prepare_optimized_primary(
        &state,
        RunnerBuildProfile::ReleaseChecked,
        StartIntent::Operator,
        move || {
            write_file(&target, b"fresh");
            std::future::ready(Ok(()))
        },
    )
    .await
    .unwrap();
    assert_eq!(
        p.resolved.origin,
        ExeOrigin::PrimaryBuildDir(RunnerBuildProfile::ReleaseChecked)
    );
    assert_eq!(p.resolved.path, built);
}

#[tokio::test]
async fn an_operator_start_on_a_tree_without_the_profile_refuses_naming_it() {
    let tmp = tempfile::TempDir::new().unwrap();
    let state = state_under(tmp.path());
    write_lkg(&state, RunnerBuildProfile::Dev);
    // The build step carries the profile pre-check (`primary_build`), so an
    // unsupported tree arrives as a named build failure.
    let err = prepare_optimized_primary(
        &state,
        RunnerBuildProfile::ReleaseChecked,
        StartIntent::Operator,
        || {
            std::future::ready(Err(SupervisorError::BuildFailed(
                "the release-checked primary build is unavailable: the tree declares no \
                 [profile.release-checked]"
                    .to_string(),
            )))
        },
    )
    .await
    .expect_err("refused");
    assert!(
        err.to_string().contains("[profile.release-checked]"),
        "{err}"
    );
}

// ── Wiring, pinned by scanning the source it lives in ───────────────────────

fn strip_ws(s: &str) -> String {
    s.chars().filter(|c| !c.is_whitespace()).collect()
}

fn fn_body<'a>(src: &'a str, start: &str, end: &str) -> &'a str {
    let a = src
        .find(start)
        .unwrap_or_else(|| panic!("{start} not found"));
    let b = src[a..]
        .find(end)
        .unwrap_or_else(|| panic!("{end} not found"))
        + a;
    &src[a..b]
}

/// A restart prepares an optimized primary (building if it must) before its
/// stop, and re-asks the readiness gate in between when it built. Each step is
/// the restart's own code, so nothing is stopped while nothing is startable.
#[test]
fn a_restart_prepares_the_optimized_primary_before_it_stops_anything() {
    let src = include_str!("../manager.rs");
    let body = crate::source_scan::fn_body(src, "async fn restart_after_gate(").expect("exists");
    let mut at = 0;
    for needle in [
        "primary_rebuild_from_origin_main(",
        "drop(container_guard);",
        "prepare_start_of(state, managed, start_intent)",
        "if built {",
        "crate::restart_readiness::enforce(",
        "stop_runner_as(",
        "start_runner_from(",
    ] {
        at += body[at..]
            .find(needle)
            .unwrap_or_else(|| panic!("{needle} missing or out of order"));
    }
}

/// The boot `--auto-start` and the crash watchdog are UNATTENDED starts; every
/// other start is an operator's. A restart prepares before its stop, so its
/// start decides nothing.
#[test]
fn boot_start_and_crash_restart_are_unattended() {
    let manager = include_str!("../manager.rs");
    let body = |sig: &str| {
        strip_ws(
            crate::source_scan::fn_body(manager, sig).unwrap_or_else(|| panic!("{sig} exists")),
        )
    };
    let decide = body("async fn exe_for_start(");
    for arm in [
        "StartAs::Registered=>StartIntent::Operator,",
        "StartAs::Boot|StartAs::AfterCrash{..}=>StartIntent::Unattended,",
        "StartAs::Restart{..}=>returnOk(StartExe::Resolve),",
    ] {
        assert!(decide.contains(arm), "{arm}: {decide}");
    }
    assert!(body("pub async fn boot_start_runner(").contains("StartAs::Boot"));
    assert!(body("async fn crash_watchdog_start(").contains("StartAs::AfterCrash{"));
}

#[test]
fn only_the_serving_watchdog_restart_is_unattended() {
    assert_eq!(
        StartIntent::of_restart(&RestartSource::ServingWatchdog),
        StartIntent::Unattended
    );
    assert_eq!(
        StartIntent::of_restart(&RestartSource::Watchdog),
        StartIntent::Operator
    );
    assert_eq!(
        StartIntent::of_restart(&RestartSource::Manual),
        StartIntent::Operator
    );
}

/// Round 2 items 2, 4, 7, 8, pinned at source level (they order locks and
/// tasks that a unit test cannot drive without cargo).
#[test]
fn the_primary_build_orders_its_locks_and_detaches_its_task() {
    let src = include_str!("../primary_start.rs");
    let build = fn_body(
        src,
        "pub async fn primary_build(",
        "pub async fn primary_build_live_tree(",
    );
    // container -> primary lock -> one resolved sha -> profile check at it ->
    // worktree at the SAME sha (the permit is taken inside run_primary_build).
    // A restart holds the container before its stop, so it must come first.
    let order = [
        "let _container = match tree",
        "take_spawn_container_lock",
        "PrimaryTree::OriginMainHeld(_)",
        "primary_build_lock",
        "origin_main_build_point",
        "profile_support_from_manifest",
        "prepare_worktree_at(&project_dir, \"origin/main\", &sha)",
        "run_primary_build",
    ];
    let mut at = 0;
    for needle in order {
        let i = build[at..]
            .find(needle)
            .unwrap_or_else(|| panic!("{needle} missing or out of order"))
            + at;
        at = i;
    }
    let point = fn_body(
        src,
        "async fn origin_main_build_point(",
        "async fn git_stdout(",
    );
    let fetch = point.find("fetch_origin").expect("bounded fetch");
    let rev = point.find("rev-parse").expect("resolve once");
    let show = point.find("show").expect("read at the sha");
    assert!(fetch < rev && rev < show);
    let prepare = fn_body(
        src,
        "pub async fn prepare_primary_start(",
        "pub async fn prepare_optimized_primary<",
    );
    assert!(
        prepare.contains("primary_build_detached"),
        "the start-path build must be detached"
    );
    let detached = fn_body(
        src,
        "pub async fn primary_build_detached(",
        "async fn log_origin_main_build(",
    );
    assert!(detached.contains("tokio::spawn"));
    let kick = fn_body(
        src,
        "pub fn spawn_background_primary_build(",
        "/// What [`prepare_optimized_primary`] decided.",
    );
    assert!(
        kick.contains("BackgroundBuildLatch"),
        "the in-flight flag needs a Drop guard"
    );
}

/// Round 2 item 2: the predicate a synchronous door uses to file a no-rebuild
/// restart as the build it will run.
#[tokio::test]
async fn primary_start_needs_build_only_when_nothing_is_startable() {
    let tmp = tempfile::TempDir::new().unwrap();
    let state = state_under(tmp.path());
    assert!(primary_start_needs_build(&state).await);
    // An LKG is a fallback, not a startable build: the operator path still builds.
    write_lkg(&state, RunnerBuildProfile::ReleaseChecked);
    assert!(primary_start_needs_build(&state).await);
    write_file(
        &state
            .config
            .primary_exe_path(RunnerBuildProfile::ReleaseChecked),
        b"optimized",
    );
    assert!(!primary_start_needs_build(&state).await);
}

// ── Review round 3 ──────────────────────────────────────────────────────────

/// A registered, UNPROTECTED primary on a port nothing listens on, so the
/// readiness gate skips and a restart reaches its latch without probing
/// anything real.
async fn register_dead_primary(state: &SharedState) -> Arc<crate::state::ManagedRunner> {
    let mut config = crate::config::RunnerConfig::default_primary();
    config.port = crate::test_ports::unheld_port();
    config.protected = false;
    let id = config.id.clone();
    let managed = Arc::new(crate::state::ManagedRunner::new(config, false));
    state.runners.write().await.insert(id, managed.clone());
    managed
}

/// Wait (bounded) until `cond` holds.
async fn eventually<F, Fut>(what: &str, mut cond: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while !cond().await {
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting: {what}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

/// Drive `fut` until its cold build holds the `origin/main` spawn container,
/// which it takes just before the build lock the test holds: from there it can
/// only wait. Fails if `fut` ends first.
async fn park<F>(state: &SharedState, fut: &mut std::pin::Pin<&mut F>, what: &str)
where
    F: std::future::Future<Output = Result<(), SupervisorError>>,
{
    let container =
        crate::spawn_worktree::container_path_for_ref(&state.config.project_dir, "origin/main")
            .expect("container path");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        tokio::select! {
            biased;
            r = fut.as_mut() => panic!("{what} must park on the held build lock: {r:?}"),
            _ = tokio::time::sleep(std::time::Duration::from_millis(20)) => {}
        }
        if state
            .spawn_container_locks
            .try_take(&container, "test probe")
            .is_err()
        {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "{what} never reached its build"
        );
    }
}

/// Make the fixture primary look alive, so a restart that gets as far as its
/// stop WOULD stop it: without this "nothing was stopped" proves nothing.
async fn look_alive(managed: &crate::state::ManagedRunner) {
    managed.runner.write().await.running = true;
    assert!(crate::process::manager::restart_should_stop(
        true, None, false, false
    ));
}

fn no_rebuild_restart<'a>(
    state: &'a SharedState,
    exe_pin: Option<std::path::PathBuf>,
) -> impl std::future::Future<Output = Result<(), SupervisorError>> + 'a {
    crate::process::manager::restart_runner(
        state,
        false,
        RestartSource::Manual,
        // Forced past the readiness gate, which refuses a primary that looks
        // alive and answers nothing.
        true,
        BuildTree::OriginMain,
        crate::process::manager::CloseIntent::Kill,
        exe_pin,
        None,
    )
}

/// A caller dropped MID-PREPARE (a disconnected HTTP client while a no-rebuild
/// restart cold-builds) strands nothing: `restart_requested`, which the
/// watchdogs read as operator intent, comes off, nothing was stopped, and the
/// build goes on without its caller.
#[tokio::test]
async fn a_restart_dropped_mid_prepare_clears_its_latch_and_keeps_its_build() {
    let tmp = tempfile::TempDir::new().unwrap();
    let state = state_under(tmp.path());
    let managed = register_dead_primary(&state).await;
    look_alive(&managed).await;
    let build_lock = state
        .build_pool
        .primary_build_lock
        .clone()
        .lock_owned()
        .await;
    {
        let restart = no_rebuild_restart(&state, None);
        tokio::pin!(restart);
        park(&state, &mut restart, "the restart").await;
        assert!(managed.runner.read().await.restart_requested);
    }
    eventually("the dropped restart's latch comes off", || async {
        !managed.runner.read().await.restart_requested
    })
    .await;
    assert!(!managed.runner.read().await.stop_requested);

    // The detached build is still there: it runs (and, on this fixture, fails).
    drop(build_lock);
    let state2 = state.clone();
    eventually("the orphaned build ran to its end", move || {
        let state = state2.clone();
        async move { logged(&state, "Primary build failed").await }
    })
    .await;
}

/// A no-rebuild restart whose cold build fails stops nothing, and its dev
/// action records a run (`after_act`), because a build did run.
#[tokio::test]
async fn a_restart_whose_cold_build_fails_stops_nothing() {
    let tmp = tempfile::TempDir::new().unwrap();
    let state = state_under(tmp.path());
    let managed = register_dead_primary(&state).await;
    look_alive(&managed).await;
    let err = no_rebuild_restart(&state, None)
        .await
        .expect_err("this fixture cannot build");
    assert!(
        matches!(
            crate::dev_action::run_result::run_result_for(&err),
            crate::dev_action::record::ActionRunResult::Errored { .. }
        ),
        "{err}"
    );
    let runner = managed.runner.read().await;
    assert!(!runner.stop_requested && !runner.restart_requested);
}

/// A stop asked while a restart cold-builds wins: once the build is done the
/// restart gives way, and its own stop never latches.
#[tokio::test]
async fn a_stop_asked_during_a_restarts_cold_build_abandons_it() {
    let tmp = tempfile::TempDir::new().unwrap();
    let state = state_under(tmp.path());
    let managed = register_dead_primary(&state).await;
    look_alive(&managed).await;
    let build_lock = state
        .build_pool
        .primary_build_lock
        .clone()
        .lock_owned()
        .await;
    let restart = no_rebuild_restart(&state, None);
    tokio::pin!(restart);
    park(&state, &mut restart, "the restart").await;
    managed.runner.write().await.stop_asks += 1;
    // The build it waits for "finishes": its artifact appears.
    write_file(
        &state
            .config
            .primary_exe_path(RunnerBuildProfile::ReleaseChecked),
        b"optimized",
    );
    drop(build_lock);
    let err = restart.await.expect_err("the stop wins");
    assert!(err.to_string().contains("abandoned"), "{err}");
    assert!(!managed.runner.read().await.stop_requested);
}

/// The same for a plain start, which builds before it takes the lifecycle lock
/// so that a stop is not held up by the build.
#[tokio::test]
async fn a_stop_asked_during_a_starts_cold_build_supersedes_it() {
    use crate::process::manager::{start_managed_runner, StartAs};
    let tmp = tempfile::TempDir::new().unwrap();
    let state = state_under(tmp.path());
    let managed = register_dead_primary(&state).await;
    let build_lock = state
        .build_pool
        .primary_build_lock
        .clone()
        .lock_owned()
        .await;
    let start = start_managed_runner(&state, &managed, None, StartAs::Registered);
    tokio::pin!(start);
    park(&state, &mut start, "the start").await;
    assert!(
        managed.lifecycle.try_lock().is_ok(),
        "a start must not hold the lifecycle lock through its build"
    );
    managed.runner.write().await.stop_asks += 1;
    write_file(
        &state
            .config
            .primary_exe_path(RunnerBuildProfile::ReleaseChecked),
        b"optimized",
    );
    drop(build_lock);
    let err = start.await.expect_err("the stop wins");
    assert!(err.to_string().contains("asked to stop"), "{err}");
    assert!(!managed.runner.read().await.running);
}

/// A start that will be refused anyway builds nothing first: with the build
/// lock held it still answers at once.
#[tokio::test]
async fn a_start_of_a_running_primary_is_refused_without_a_build() {
    use crate::process::manager::{start_managed_runner, StartAs};
    let tmp = tempfile::TempDir::new().unwrap();
    let state = state_under(tmp.path());
    let managed = register_dead_primary(&state).await;
    managed.runner.write().await.running = true;
    let _build_lock = state
        .build_pool
        .primary_build_lock
        .clone()
        .lock_owned()
        .await;
    tokio::time::timeout(
        std::time::Duration::from_secs(20),
        start_managed_runner(&state, &managed, None, StartAs::Registered),
    )
    .await
    .expect("refused before any build")
    .expect_err("already running");
}

/// A restart's LKG pin is its own: it wins over the runner's shared
/// `source_exe_override`, prepares (so builds) nothing, and neither sets nor
/// clears that override. The pinned file is missing, so the start fails naming it.
#[tokio::test]
async fn a_restarts_pin_wins_and_never_touches_the_shared_override() {
    let tmp = tempfile::TempDir::new().unwrap();
    let state = state_under(tmp.path());
    let managed = register_dead_primary(&state).await;
    look_alive(&managed).await;
    let earlier = tmp.path().join("earlier-override");
    *managed.source_exe_override.write().await = Some(earlier.clone());
    let _build_lock = state
        .build_pool
        .primary_build_lock
        .clone()
        .lock_owned()
        .await;
    let pin = tmp.path().join("pinned-lkg");
    let err = tokio::time::timeout(
        std::time::Duration::from_secs(60),
        no_rebuild_restart(&state, Some(pin)),
    )
    .await
    .expect("a pinned restart waits for no build")
    .expect_err("the pinned exe is missing");
    assert!(err.to_string().contains("pinned-lkg"), "{err}");
    assert_eq!(*managed.source_exe_override.read().await, Some(earlier));
    assert!(
        !managed.runner.read().await.stop_requested,
        "a missing pin is found before the stop"
    );
}

/// An unverified local build is refused while it is being prepared, with the
/// build failure named too, so a restart never stops a primary for an exe its
/// start would then refuse.
#[tokio::test]
async fn an_unverified_local_build_is_refused_before_any_stop() {
    let tmp = tempfile::TempDir::new().unwrap();
    let state = state_under(tmp.path());
    let managed = register_dead_primary(&state).await;
    look_alive(&managed).await;
    let rc = RunnerBuildProfile::ReleaseChecked;
    let (_, local) = state.config.runner_exe_candidates(rc).pop().expect("one");
    assert!(local.starts_with(tmp.path()), "{local:?}");
    write_file(&local, b"unvouched");
    for intent in [StartIntent::Operator, StartIntent::Unattended] {
        let err = prepare_optimized_primary(&state, rc, intent, || {
            std::future::ready(Err(SupervisorError::BuildFailed("boom".to_string())))
        })
        .await
        .expect_err("the identity gate refuses it");
        let msg = err.to_string();
        assert!(msg.contains("boom"), "{msg}");
        assert!(msg.contains("cannot be used"), "{msg}");
    }
    no_rebuild_restart(&state, None)
        .await
        .expect_err("refused before the stop");
    assert!(!managed.runner.read().await.stop_requested);
}

/// The cold-build filing is decided after the explicit LKG pin: a pinned
/// restart builds nothing, so it stays a `restart`.
#[test]
fn a_pinned_restart_is_not_filed_as_a_build() {
    let runner = include_str!("../../routes/runner.rs");
    let handler =
        crate::source_scan::fn_body(runner, "pub async fn restart_runner(").expect("exists");
    let pin = handler.find("let explicit_lkg_pin").expect("explicit pin");
    let cold = handler.find("let cold_build").expect("cold_build");
    assert!(pin < cold);
    assert!(handler.contains("&& !explicit_lkg_pin"));
}

/// Finding 3: a pre-check that read a local origin/main its fetch did not
/// refresh says so in the label every profile cause quotes.
#[test]
fn a_profile_check_after_a_failed_fetch_says_its_ref_may_be_stale() {
    let repo = std::path::Path::new("/ws/qontinui-runner");
    let fresh = build_point_label("abc", repo, true);
    assert!(!fresh.contains("may be stale"), "{fresh}");
    let stale = build_point_label("abc", repo, false);
    assert!(stale.contains(STALE_ORIGIN_NOTE), "{stale}");
    for manifest in [None, Some(WITHOUT_PROFILE)] {
        match profile_support_from_manifest(manifest, &stale, RunnerBuildProfile::ReleaseChecked) {
            ProfileSupport::Missing(cause) => assert!(
                cause.contains(
                    "fetch did not complete; checked the local origin/main ref, which may be stale"
                ),
                "{cause}"
            ),
            ProfileSupport::Supported => panic!("not supported"),
        }
    }
}

/// Finding 4: a detached build that fails with nobody awaiting it still logs
/// its error. The awaiter is dropped while the build waits for the lock; the
/// build then fails at once (this fixture's runner tree is no git repository).
#[tokio::test]
async fn a_detached_build_logs_its_failure_when_the_awaiter_is_gone() {
    let tmp = tempfile::TempDir::new().unwrap();
    let state = state_under(tmp.path());
    let build_lock = state
        .build_pool
        .primary_build_lock
        .clone()
        .lock_owned()
        .await;
    {
        let build = primary_build_detached(&state, BuildNeed::Always);
        let parked = tokio::time::timeout(std::time::Duration::from_millis(200), build).await;
        assert!(parked.is_err(), "the build must park on the held lock");
    }
    drop(build_lock);
    let state2 = state.clone();
    eventually("the orphaned build's failure is logged", move || {
        let state = state2.clone();
        async move { logged(&state, "Primary build failed").await }
    })
    .await;
}

fn slot_exe(id: usize, mtime_secs: u64) -> ResolvedRunnerExe {
    ResolvedRunnerExe {
        mtime: Some(std::time::UNIX_EPOCH + std::time::Duration::from_secs(mtime_secs)),
        path: std::path::PathBuf::from(format!("slot-{id}")),
        origin: ExeOrigin::Slot(id),
        provenance: None,
        unverified_warning: None,
        profile: RunnerBuildProfile::Dev,
        profile_fallback: None,
    }
}

/// Nit: the dev fallback takes the pool's last successful slot, else the
/// NEWEST slot exe — never the first slot by iteration order.
#[test]
fn the_dev_fallback_slot_is_the_last_successful_else_the_newest() {
    let pick = |last| {
        pick_dev_slot(
            vec![slot_exe(0, 100), slot_exe(1, 300), slot_exe(2, 200)],
            last,
        )
        .map(|r| r.origin)
    };
    assert_eq!(pick(None), Some(ExeOrigin::Slot(1)));
    assert_eq!(pick(Some(2)), Some(ExeOrigin::Slot(2)));
    // A last-successful slot that is not a candidate (busy, gone) falls back.
    assert_eq!(pick(Some(7)), Some(ExeOrigin::Slot(1)));
    assert!(pick_dev_slot(Vec::new(), None).is_none());
}

/// Nit: a slot that is building right now is never the dev fallback, even
/// when its exe is the newest.
#[tokio::test]
async fn a_busy_dev_slot_is_never_the_fallback() {
    let tmp = tempfile::TempDir::new().unwrap();
    let state = state_under(tmp.path());
    for id in [0, 1] {
        write_file(&state.config.runner_exe_path_for_slot(id), b"dev-slot");
    }
    // Slot 1 is an hour older; slot 0 is the newest, and is building.
    std::fs::OpenOptions::new()
        .write(true)
        .open(state.config.runner_exe_path_for_slot(1))
        .unwrap()
        .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(3_600))
        .unwrap();
    *state.build_pool.slots[0].busy.write().await = Some(crate::state::BuildInfo {
        started_at: chrono::Utc::now(),
        requester_id: None,
        rebuild_kind: "exe".to_string(),
        mem_gate: None,
    });
    let p = prepare_optimized_primary(
        &state,
        RunnerBuildProfile::ReleaseChecked,
        StartIntent::Unattended,
        no_build(),
    )
    .await
    .unwrap();
    assert_eq!(p.resolved.origin, ExeOrigin::Slot(1));
}
