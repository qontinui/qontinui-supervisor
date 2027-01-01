// Library crate for integration tests.
// main.rs has its own mod declarations; this re-exports all modules.

pub mod bazel_remote;
/// Pure rendering of a failed build's stderr into a diagnosable error. Split
/// out of `build_monitor` so the Linux-only merge gate can test it — a build
/// error that does not name its own cause is a defect the gate must catch.
pub mod build_diagnostics;
pub mod build_monitor;
pub mod build_profile;
pub mod build_sizing;
pub mod build_submissions;
pub mod cache_key;
pub mod cache_telemetry;
pub mod ci_runner_lifecycle;
pub mod ci_runner_probe;
pub mod config;
pub mod coord_client;
pub mod dev_action;
pub mod diagnostics;
pub mod error;
pub mod evaluation;
pub mod expo;
pub mod external_volume;
pub mod footprint;
// Row 2 Phase 1 (fleet topology): CPU/RAM/disk detection + the
// `max_concurrent_builds` budget POST. Exposed here (not only in `main.rs`) so
// `resource_sample` can reuse its machine-identity / coord-URL resolution and
// so both are reachable from tests.
pub mod fleet;
pub mod fs_atomic;
pub mod git_provenance;
pub mod health_cache;
pub mod log_capture;
/// The one loopback address the supervisor binds and dials, and the URL
/// builders for itself and for runners
/// (plan `2026-11-11-supervisor-and-temp-runner-probes-still-dial-localhost`).
pub mod loopback;
pub mod origin_guard;
pub mod otel;
pub mod pii_scrub;
pub mod process;
/// Pure build-provenance classification, `include!`d by `build.rs` so the
/// stamping rules and the reading rules are one source (and so a build
/// script's logic is covered by the merge-blocking CI gate).
pub mod provenance_stamp;
pub mod reapi;
/// §A2 of plan `2026-08-02-fleet-resource-telemetry-and-ci-allocation`: turns
/// the footprint snapshot into a `lane='host'`, `source='supervisor'` resource
/// sample and publishes it to coord. Best-effort — a coord outage never touches
/// the build lane.
pub mod resource_sample;
/// The restart-readiness gate: the supervisor consults the runner's own
/// `GET /restart-readiness` verdict before stopping or restarting it, and the
/// long-advertised (and until now inert) `force` field is the override. Plan
/// `2026-08-29-no-single-answer-to-is-it-safe-to-restart-the-runner`, Phase 3.
pub mod restart_readiness;
pub mod routes;
/// S3-backend degrade guard for the supervisor's own in-process cargo spawns
/// (`plans/2026-08-04-landed-infra-fixes-not-in-effect-on-this-machine.md`
/// Phase 1.3).
pub mod sccache_guard;
pub mod sdk_features;
/// The supervisor's own build commit, stamped by `build.rs` and surfaced on
/// `/health` (same plan, Phase 2.3).
pub mod self_provenance;
pub mod server;
pub mod settings;
/// Test-only: classifies a source file the codemod extracted as test code for
/// the source-scanning guards (plan 2026-10-01-oversized-source-files-owe-a-decomposition).
#[cfg(test)]
mod source_scan;
pub mod spawn_worktree;
pub mod state;
/// Test-only wall-clock policy: the one place a residual deadline's size is
/// decided, and the env knob that widens them. Plan
/// `2026-09-06-supervisor-test-wall-clock-deadlines-fail-under-fleet-load`.
///
/// Always compiled (rather than `#[cfg(test)]`) so the integration-test
/// binaries under `tests/` share ONE definition of the env knob's name with
/// the in-crate unit tests; a second spelling is how the two drift apart.
pub mod test_clock;
/// Test-only: serializes the tests that switch the build guards' env floors off.
#[cfg(test)]
mod test_env;
/// Test-only: the one place test code binds port 0, and a loopback-port
/// fixture per kind of consumer (a held listener, a refused port, a port
/// nothing holds and no kernel hands out).
#[cfg(test)]
mod test_ports;
// Phase 4.1 (`plans/2026-05-21-coordination-improvements.md`): per-machine
// tree-sitter symbol watcher daemon. Reports `ClaimKind::Symbol` claims to
// coord via the existing `/claims/{acquire,release}` endpoints. Shipped as
// a separate binary (`src/bin/symbol_watcher.rs`) but the module lives in
// the library crate so integration tests can drive it via
// `SymbolWatcher::with_transport(...)` + `MockTransport`.
pub mod symbol_watcher;
pub mod trace_propagation;
pub mod velocity;
pub mod velocity_improvement;
pub mod velocity_layer;
pub mod velocity_tests;
#[cfg(windows)]
pub mod webview;
pub mod wsl_util;
