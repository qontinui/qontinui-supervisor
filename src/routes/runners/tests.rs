#![cfg(test)]

//! Regression tests for `check_dist_freshness` and the
//! `FrontendStaleReason` wire format. The motivating bug
//! (`supervisor-frontend-build-silent-success.md`) was that the old
//! `check_src_newer_than_dist` returned `false` (= "not stale") on a
//! missing `dist/index.html`, exactly the case the gate was supposed
//! to catch. These tests pin the new contract: missing dist surfaces
//! as `Some(DistMissing)`, src drift as `Some(SrcDrift)`, healthy
//! state as `None`.
use super::{
    attach_build_slot_id, attach_build_tree, attach_spawn_identity, check_dist_freshness,
    probe_failure_status, probe_request_timeout, probe_runner_health, spawn_abandoned_body,
    wait_out_queue_timeout, FrontendStaleReason, ProbeOutcome, SpawnBuildTree,
};
use crate::build_monitor::BuildPhase;
use crate::source_scan::production_span;
use std::fs;
use std::sync::atomic::AtomicU8;
use std::sync::Arc;
use std::time::Duration;
use tempfile::TempDir;

/// Walk every `.rs` file under `src/`, returning `(path, line_no, line)` for
/// each PRODUCTION line matching `pred`.
///
/// "Production" = everything before the file's test modules,
/// nothing at all in a file that opens with `#![cfg(test)]` (an extracted
/// test module — [`crate::source_scan::production_span`]), and never a `//` / `///` line. Test modules legitimately build fixture
/// ids from ports, and the doc comments deliberately quote the old form to
/// explain why it is gone — neither reaches a spawn.
///
/// **The cut is anchored on the test MODULE, not the bare attribute.**
/// `#[cfg(test)]` also decorates test-only *helper items* at column 0, and
/// cutting at the first one discards every real function after it. Measured
/// on this tree, `"\n#[cfg(test)]\n"` cut `process/manager.rs` at line 455
/// (its `#[cfg(test)] pub fn read_slot_sha`) instead of 4448 and
/// `build_monitor.rs` at 2179 instead of 3732 — hiding 21,654 of 65,665
/// `src/` lines, including `reap_stale_test_runners`, `start_managed_runner`
/// and `apply_non_primary_instance_env`, i.e. the exact function this branch
/// extracted to hold `QONTINUI_INSTANCE_NAME`. A false NEGATIVE, and
/// invisible: the guard still passed.
///
/// It must be `mod ` and not `mod tests`: `supervisor_bridge.rs` alone has
/// five named test modules (`mod heartbeat_body_tests`, …).
///
/// **Line endings are normalized to LF before the split.**
/// `fs::read_to_string` does no newline translation, so on a CRLF checkout
/// (this repo's default working-copy state — `git` normalizes to LF only on
/// commit) a marker written as `"\n#[cfg(test)]\n"` never matches, the
/// split silently falls through to "whole file", and every test module in
/// the tree gets scanned as if it were production. That is a false POSITIVE
/// here, but the same mistake in a guard whose default is "skip" would be a
/// silent false negative — so normalize rather than rely on the checkout.
fn scan_production_lines(pred: impl Fn(&str) -> bool) -> Vec<(std::path::PathBuf, usize, String)> {
    fn walk(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
        let entries = fs::read_dir(dir).unwrap_or_else(|e| panic!("read_dir {dir:?}: {e}"));
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, out);
            } else if path.extension().is_some_and(|e| e == "rs") {
                out.push(path);
            }
        }
    }

    let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    walk(&src, &mut files);
    assert!(
        files.len() > 20,
        "the source walk found only {} files under {src:?} — it is not scanning the tree, \
             so this guard would pass vacuously",
        files.len()
    );

    // Anti-vacuity canary. `process/manager.rs` is the largest production
    // file and the one most likely to grow a spawn path; it is also the file
    // the bare-attribute split truncated to 455 lines. If the split ever
    // regresses, its scanned span collapses and this fires — the coverage
    // loss cannot go silent again. The floor is well under the real span —
    // since its test module moved to `process/manager/tests.rs`, the whole
    // of `manager.rs` (~6k lines) — so ordinary edits do not trip it. The
    // extracted file is test-only and is skipped, never counted here.
    const CANARY: &str = "manager.rs";
    const CANARY_MIN_PRODUCTION_LINES: usize = 3000;
    let mut canary_lines = 0usize;

    let mut hits = Vec::new();
    for path in files {
        // A file we cannot read must fail loudly, not skip: a silent skip
        // lets the guard rot into a no-op.
        let text = fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("spawn-site guard could not read {path:?}: {e}"))
            .replace("\r\n", "\n");
        let prod = production_span(&text);
        if path.ends_with(CANARY) {
            canary_lines = prod.lines().count();
        }
        for (i, line) in prod.lines().enumerate() {
            let l = line.trim();
            if l.starts_with("//") {
                continue;
            }
            if pred(l) {
                hits.push((path.clone(), i + 1, l.to_string()));
            }
        }
    }

    assert!(
        canary_lines >= CANARY_MIN_PRODUCTION_LINES,
        "the production span of {CANARY} scanned as only {canary_lines} lines (floor \
             {CANARY_MIN_PRODUCTION_LINES}). The `#[cfg(test)] mod` cut has regressed — most \
             likely back to the bare `#[cfg(test)]` attribute, which stops at the first \
             test-only helper item and hides thousands of production lines from every \
             predicate this scanner runs."
    );

    hits
}

/// The predicate of [`no_spawn_site_mints_a_port_derived_instance_name`]:
/// a (trimmed) line containing both `"test-{` and `port`. The needle is
/// assembled at runtime so no line of this file contains it.
fn mints_a_port_derived_name(line: &str) -> bool {
    let needle = format!("{}{}", "\"test-", '{');
    line.contains(needle.as_str()) && line.contains("port")
}

/// Phase 2b fixture: an extracted test file holding a line the spawn-site
/// predicate rejects is classified as test code and yields no flagged
/// line, while the same line in a production file (or before an inline
/// test module) still is. Dropping the `is_test_only_file` arm from
/// [`crate::source_scan::production_span`] reddens the first assertion.
#[test]
fn production_span_treats_an_extracted_test_file_as_test_code() {
    let flagged = |text: &str| {
        production_span(text)
            .lines()
            .filter(|l| mints_a_port_derived_name(l.trim()))
            .count()
    };
    // Assembled at runtime so this source never carries the needle itself.
    let offending = format!("    let id = format!(\"{}{}port}}\");\n", "test-", '{');
    // Self-check: the fixture line really is one the guard rejects, so the
    // assertions below cannot pass on a mis-built fixture.
    assert!(mints_a_port_derived_name(offending.trim()));

    let extracted = format!("#![cfg(test)]\n\nuse super::*;\n\nfn fixture() {{\n{offending}}}\n");
    assert_eq!(
        flagged(&extracted),
        0,
        "an extracted `#![cfg(test)]` file must contribute no production lines"
    );

    let production = format!("pub fn spawn() {{\n{offending}}}\n");
    assert_eq!(flagged(&production), 1, "a production line is still caught");

    let inline =
        format!("pub fn spawn() {{\n{offending}}}\n\n#[cfg(test)]\nmod tests {{\n{offending}}}\n");
    assert_eq!(
        flagged(&inline),
        1,
        "only the line before the inline test module is production"
    );
}

/// No spawn site anywhere in `src/` may mint a temp runner's instance name
/// or id from its PORT.
///
/// The env-block assertion in
/// `process::manager::tests::non_primary_env_block_keys_instance_name_per_spawn_not_per_port`
/// builds its fixture THROUGH [`crate::process::temp_runner_instance_name`], so it
/// pins the helper — not the call site's use of it. This test is the only
/// thing tying `spawn_test` to the helper, so it is deliberately
/// spelling-agnostic and repo-wide:
///
/// - **Normalized match, not one literal.** Any production line containing
///   both `"test-{` and `port` is rejected. That covers the original
///   `format!("test-{}", port)`, the inline-capture `format!("test-{port}")`
///   — which is the form a future author is most likely to reach for, since
///   it is the form this file's own rustdoc and tests use — and the
///   `managed.config.port` / `body.port` spellings.
/// - **Whole `src/` tree**, not just this file, so a spawn path added in a
///   new module is covered too (the same gap
///   `process::claude_env`'s `KNOWN_SPAWN_SITE_FILES` documents about
///   itself).
/// - **Plus a positive assertion** that `spawn_test`'s body still calls
///   `temp_runner_instance_name(&id)`. A negative grep alone would pass if
///   someone deleted the mint entirely, or routed it through a third,
///   port-derived helper whose name happens not to match.
#[test]
fn no_spawn_site_mints_a_port_derived_instance_name() {
    // The needle is assembled at runtime (`mints_a_port_derived_name`) so no
    // line here contains it and self-flags. (This file opens with
    // `#![cfg(test)]` and is excluded as test-only anyway — but only while
    // that classification works, and a guard that depends on its own
    // exclusion to pass is one edit away from crying wolf. Belt and braces.)
    let offenders = scan_production_lines(mints_a_port_derived_name);

    assert!(
        offenders.is_empty(),
        "a temp runner's name/id must never be derived from its port — ports 9877-9899 \
             are recycled, so the second spawn on a port inherits the first's \
             instance-<name> app-data tree (terminal-sessions.json included). Route it \
             through `temp_runner_instance_name(&id)` instead. Offending lines: {offenders:#?}"
    );

    // Positive half: `spawn_test` must still route through the helper.
    let this_file = fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("src")
            .join("routes")
            .join("runners.rs"),
    )
    .expect("this source file must be readable")
    .replace("\r\n", "\n");
    // Production code only — the same text whether this file's tests are
    // inline or extracted to `routes/runners/tests.rs`.
    // Bounded to spawn_test's own body by brace matching, so a match in a
    // LATER item — whatever its visibility or qualifiers — can never satisfy
    // this assertion.
    let spawn_test_body =
        crate::source_scan::fn_body(production_span(&this_file), "pub async fn spawn_test(")
            .expect("spawn_test must exist — did it get renamed?");
    assert!(
        spawn_test_body.contains("temp_runner_instance_name(&id)"),
        "spawn_test no longer mints its instance name via \
             `temp_runner_instance_name(&id)`. That helper is what keeps \
             QONTINUI_INSTANCE_NAME in lockstep with the per-spawn runner id; a call site \
             that stops using it re-opens the port-recycling inheritance even if the \
             negative grep above still passes."
    );
}

/// HEADLINE regression (2026-08-03): `queue_timeout_secs` must stop
/// counting once the build holds its slot and is compiling. Before this,
/// the bound wrapped the whole build future, so a caller who passed a
/// small bound to avoid queueing got a 504 that ALSO abandoned a live
/// compile.
#[tokio::test]
async fn queue_timeout_never_fires_once_the_build_is_compiling() {
    let marker = Arc::new(AtomicU8::new(BuildPhase::AwaitingSlot.as_u8()));
    // The build acquires its permit and starts compiling almost at once.
    BuildPhase::Compiling.store(&marker);

    let fired = tokio::time::timeout(
        Duration::from_millis(900),
        wait_out_queue_timeout(Duration::from_millis(100), marker),
    )
    .await;
    assert!(
        fired.is_err(),
        "the queue watcher fired against a COMPILING build — that 504s a live compile"
    );
}

/// The other half: while the request really is queued, the bound still
/// fires, and it names the phase that was blocking.
#[tokio::test]
async fn queue_timeout_still_fires_while_actually_queued() {
    let marker = Arc::new(AtomicU8::new(BuildPhase::AwaitingSlot.as_u8()));
    // Give-up budget on "the queue watcher fires at all", not a speed
    // assertion — it returns the instant the watcher does.
    let phase = tokio::time::timeout(
        crate::test_clock::poll_budget(Duration::from_secs(30)),
        wait_out_queue_timeout(Duration::from_millis(150), marker),
    )
    .await
    .expect("a genuinely queued request must still time out");
    assert_eq!(phase, BuildPhase::AwaitingSlot);
}

/// A build blocked on the serialized frontend (pnpm) lock is still queued
/// — no work of its own is happening — so the bound applies there too, and
/// the reported phase distinguishes it from cargo-slot exhaustion.
#[tokio::test]
async fn queue_timeout_covers_the_frontend_lock_wait() {
    let marker = Arc::new(AtomicU8::new(BuildPhase::AwaitingNpmLock.as_u8()));
    // Give-up budget, same reasoning as the test above.
    let phase = tokio::time::timeout(
        crate::test_clock::poll_budget(Duration::from_secs(30)),
        wait_out_queue_timeout(Duration::from_millis(150), marker),
    )
    .await
    .expect("a frontend-lock wait is still a queue wait");
    assert_eq!(phase, BuildPhase::AwaitingNpmLock);
}

/// A FAILED spawn-test build that had already claimed a slot must still
/// report `build_slot_id` on the error body.
///
/// The regression: the `Err` arm reads the slot off the `BuildAttempt`, but
/// then `return Err(e)`s, and `SupervisorError::to_status_body()` renders a
/// canonical `{"error": …}` that knows nothing about slots. So attribution
/// vanished exactly when it matters most — the build claimed slot N, ran the
/// cleanup pass over slot N (reaping whatever the harness had planted
/// there), and then cargo failed. Without the merge, a harness reading the
/// response cannot say which slot's probe its own build was responsible for.
#[test]
fn error_body_carries_the_claimed_build_slot_id() {
    let mut body = serde_json::json!({ "error": "cargo build failed" });
    attach_build_slot_id(&mut body, Some(1));
    assert_eq!(body["build_slot_id"], serde_json::json!(1));
    // The canonical error text is preserved, not replaced.
    assert_eq!(body["error"], serde_json::json!("cargo build failed"));
}

/// The key is ALWAYS present, `null` included, so a caller can read
/// `build_slot_id` unconditionally on success and failure alike instead of
/// having to distinguish "absent" from "no slot claimed".
#[test]
fn error_body_carries_a_null_build_slot_id_when_no_slot_was_claimed() {
    let mut body = serde_json::json!({ "error": "build_pool_full" });
    attach_build_slot_id(&mut body, None);
    assert!(
        body.as_object().unwrap().contains_key("build_slot_id"),
        "{body}"
    );
    assert_eq!(body["build_slot_id"], serde_json::Value::Null);
}

// ---------------------------------------------------------------------
// Regression: "a caller receives no answer, or a confidently useless one"
//
// `POST /runners/spawn-test` reserves the runner id and port BEFORE the
// (20-50 minute) build starts, but on the synchronous path it wrote nothing
// until the build was terminal. Two failures fell out of that:
//
//   * a supervisor restart mid-build closed the connection with no response
//     at all (`curl` reports `HTTP=000`), and
//   * every non-success body rendered from a `SupervisorError` named the
//     error and nothing else,
//
// so in both cases the caller could not learn the id of the runner it had
// just created — and the id is the only handle on `/runners/{id}/logs` and
// `/runners/{id}/stop`. These pin the contract: EVERY outcome names the
// runner, and "abandoned" is distinguishable from both "failed" and
// "succeeded".
// ---------------------------------------------------------------------

/// The canonical `SupervisorError` body carries `{"error": …}` and nothing
/// else. After the merge it must still name the runner that was reserved.
#[test]
fn spawn_error_body_names_the_runner_it_reserved() {
    let mut body = serde_json::json!({ "error": "cargo build failed" });
    attach_spawn_identity(&mut body, "test-abc123", 9878);

    assert_eq!(body["id"], serde_json::json!("test-abc123"));
    assert_eq!(body["port"], serde_json::json!(9878));
    assert_eq!(body["api_url"], serde_json::json!("http://127.0.0.1:9878"));
    // The two URLs a caller needs to follow and clean up its own runner.
    assert_eq!(
        body["logs_url"],
        serde_json::json!("/runners/test-abc123/logs")
    );
    assert_eq!(
        body["stop_url"],
        serde_json::json!("/runners/test-abc123/stop")
    );
    // The original diagnosis is preserved, not replaced.
    assert_eq!(body["error"], serde_json::json!("cargo build failed"));
}

/// The reservation is authoritative. A body that somehow disagrees with it
/// is corrected rather than trusted — a response naming a DIFFERENT runner
/// than the one reserved is the "confidently useless answer" failure mode,
/// which is worse than no answer.
#[test]
fn spawn_identity_is_authoritative_over_the_body_it_merges_into() {
    let mut body = serde_json::json!({ "id": "stale-id", "port": 1234, "status": "healthy" });
    attach_spawn_identity(&mut body, "test-real", 9880);

    assert_eq!(body["id"], serde_json::json!("test-real"));
    assert_eq!(body["port"], serde_json::json!(9880));
    assert_eq!(body["status"], serde_json::json!("healthy"));
}

/// A non-object body is left alone rather than silently reshaped —
/// same contract as `attach_build_slot_id`.
#[test]
fn spawn_identity_leaves_a_non_object_body_alone() {
    let mut body = serde_json::json!("not an object");
    attach_spawn_identity(&mut body, "test-abc", 9877);
    assert_eq!(body, serde_json::json!("not an object"));
}

/// The answer a synchronous caller gets when the supervisor starts shutting
/// down mid-build. It replaces a dropped connection (`HTTP=000`), so it has
/// to carry everything the caller lost: the runner id + port, the build id,
/// and an unambiguous "abandoned" verdict.
#[test]
fn abandoned_spawn_answer_names_the_runner_and_the_build() {
    let submission = uuid::Uuid::new_v4();
    let body = spawn_abandoned_body("test-1a0453e4740-2", 9879, submission);

    // The handle on the runner.
    assert_eq!(body["id"], serde_json::json!("test-1a0453e4740-2"));
    assert_eq!(body["port"], serde_json::json!(9879));
    assert_eq!(
        body["logs_url"],
        serde_json::json!("/runners/test-1a0453e4740-2/logs")
    );
    assert_eq!(
        body["stop_url"],
        serde_json::json!("/runners/test-1a0453e4740-2/stop")
    );

    // The handle on the build. `build_id` is the same token the sync body,
    // the async 202 and `GET /build/{id}/status` all use.
    assert_eq!(body["build_id"], serde_json::json!(submission.to_string()));
    assert_eq!(
        body["submission_id"],
        serde_json::json!(submission.to_string())
    );
    assert_eq!(
        body["poll_url"],
        serde_json::json!(format!("/build/{submission}/status"))
    );

    // The verdict: not "failed", not "succeeded", and machine-readable.
    assert_eq!(body["spawn_abandoned"], serde_json::json!(true));
    assert_eq!(body["error"], serde_json::json!("spawn_abandoned"));
    assert_eq!(body["status"], serde_json::json!("abandoned"));
}

/// Source guard: `execute_spawn_build` must merge the identity on BOTH
/// arms.
///
/// The `Err` arm is the one that matters — it renders through
/// `SupervisorError::to_status_body()`, which knows nothing about the
/// reservation — but a merge on only one arm is exactly the "uniform on
/// some paths and not others" state this fix exists to remove, so pin both.
/// Mirrors the `attach_build_slot_id` contract, which was lost the same way.
#[test]
fn execute_spawn_build_attaches_identity_on_both_arms() {
    let body = fn_source("async fn execute_spawn_build(");
    let merges = body
        .matches("attach_spawn_identity(&mut body, &id, port)")
        .count();
    assert_eq!(
        merges, 2,
        "execute_spawn_build must call `attach_spawn_identity` on the Ok arm AND the Err \
             arm (found {merges}). The Err arm renders through \
             `SupervisorError::to_status_body()`, which emits `{{\"error\": …}}` and nothing \
             else — without the merge, a caller whose spawn FAILED cannot learn the id of the \
             runner reserved for it, and so cannot read its logs or stop it. Body scanned:\n\
             {body}"
    );
}

// ---------------------------------------------------------------------
// Regression: a FAILED spawn-test build did not say which tree it compiled.
//
// qontinui-supervisor#309 pinned a spawn worktree's schemas sibling to the
// runner tree's declared `.github/sibling-pins.conf` sha and surfaced the pin
// as `schemas_sha` / `schemas_pin_ref` / `schemas_pin_source`, but only on the
// SUCCESS body. A compile failure against the schemas sibling (the motivating
// 2026-11-11 incident: four E0425s against schemas origin/main) is exactly
// when a caller needs those fields, and every `return Err(e)` lost them,
// together with `git_ref_resolved_sha` and `source`.
// ---------------------------------------------------------------------

const RUNNER_SHA: &str = "bb421e28c0000000000000000000000000000000";
const SCHEMAS_PIN: &str = "9f4f7b6001f2028c2824bd591ed2ef452c140ab7";

fn managed_tree(declared: bool) -> SpawnBuildTree {
    SpawnBuildTree::Managed {
        requested_ref: "origin/main".to_string(),
        resolved_sha: RUNNER_SHA.to_string(),
        source: "origin_main",
        schemas_path: std::path::PathBuf::from("/ws/.spawn-origin_main/qontinui-schemas"),
        schemas_sha: SCHEMAS_PIN.to_string(),
        schemas_pin_ref: if declared {
            SCHEMAS_PIN.to_string()
        } else {
            "origin/main".to_string()
        },
        schemas_pin_declared: declared,
    }
}

#[test]
fn a_failed_managed_build_body_names_its_runner_and_schemas_commits() {
    let mut body = serde_json::json!({ "error": "Build failed: E0425 cannot find type" });
    attach_build_tree(&mut body, Some(&managed_tree(true)));

    assert_eq!(body["source"], serde_json::json!("origin_main"));
    assert_eq!(body["git_ref"], serde_json::json!("origin/main"));
    assert_eq!(body["git_ref_resolved"], serde_json::json!("origin/main"));
    assert_eq!(body["git_ref_resolved_sha"], serde_json::json!(RUNNER_SHA));
    assert_eq!(
        body["git_ref_resolved_sha_short"],
        serde_json::json!(&RUNNER_SHA[..12])
    );
    assert_eq!(
        body["schemas_path"],
        serde_json::json!("/ws/.spawn-origin_main/qontinui-schemas")
    );
    assert_eq!(body["schemas_sha"], serde_json::json!(SCHEMAS_PIN));
    assert_eq!(body["schemas_pin_ref"], serde_json::json!(SCHEMAS_PIN));
    assert_eq!(
        body["schemas_pin_source"],
        serde_json::json!("sibling_pins_conf")
    );
    assert_eq!(body["schemas_is_shared"], serde_json::json!(false));
    // The diagnosis is preserved, not replaced.
    assert_eq!(
        body["error"],
        serde_json::json!("Build failed: E0425 cannot find type")
    );
}

#[test]
fn a_managed_tree_without_a_declared_pin_says_it_fell_back() {
    let mut body = serde_json::json!({ "error": "x" });
    attach_build_tree(&mut body, Some(&managed_tree(false)));
    assert_eq!(body["schemas_pin_ref"], serde_json::json!("origin/main"));
    assert_eq!(
        body["schemas_pin_source"],
        serde_json::json!("origin_main_fallback")
    );
}

#[test]
fn a_failed_caller_owned_build_body_names_its_schemas_sibling() {
    let tree = SpawnBuildTree::CallerOwned {
        worktree_path: std::path::PathBuf::from("/ws/agent-worktrees/a/qontinui-runner"),
        resolved_sha: Some(RUNNER_SHA.to_string()),
        schemas_path: Some(std::path::PathBuf::from("/ws/qontinui-schemas")),
        schemas_sha: Some(SCHEMAS_PIN.to_string()),
        schemas_is_shared: true,
    };
    let mut body = serde_json::json!({ "error": "x" });
    attach_build_tree(&mut body, Some(&tree));

    assert_eq!(body["source"], serde_json::json!("worktree_path"));
    assert_eq!(
        body["worktree_path"],
        serde_json::json!("/ws/agent-worktrees/a/qontinui-runner")
    );
    assert_eq!(body["git_ref_resolved_sha"], serde_json::json!(RUNNER_SHA));
    assert_eq!(
        body["schemas_path"],
        serde_json::json!("/ws/qontinui-schemas")
    );
    assert_eq!(body["schemas_sha"], serde_json::json!(SCHEMAS_PIN));
    assert_eq!(body["schemas_is_shared"], serde_json::json!(true));
    // A caller-owned sibling is whatever the caller checked out: there is no
    // pin to report, and a managed-only key here would claim one.
    let obj = body.as_object().unwrap();
    assert!(!obj.contains_key("schemas_pin_ref"), "{body}");
    assert!(!obj.contains_key("schemas_pin_source"), "{body}");
    assert!(!obj.contains_key("git_ref"), "{body}");
}

/// A caller-owned tree that is not a git checkout, with a sibling whose path
/// could not be canonicalized, keeps the schemas keys present as `null`
/// (UNKNOWN), the shape the success body always had.
#[test]
fn a_caller_owned_tree_with_unknown_shas_renders_nulls_not_absences() {
    let tree = SpawnBuildTree::CallerOwned {
        worktree_path: std::path::PathBuf::from("/ws/plain"),
        resolved_sha: None,
        schemas_path: None,
        schemas_sha: None,
        schemas_is_shared: false,
    };
    let mut body = serde_json::json!({});
    attach_build_tree(&mut body, Some(&tree));
    let obj = body.as_object().unwrap();
    assert_eq!(obj["schemas_path"], serde_json::Value::Null);
    assert_eq!(obj["schemas_sha"], serde_json::Value::Null);
    assert!(!obj.contains_key("git_ref_resolved_sha"), "{body}");
}

/// With no tree (a live-tree spawn, or a failure before the tree was
/// prepared) nothing is written: a `source` there would claim a tree the
/// request never reached.
#[test]
fn no_build_tree_writes_nothing() {
    let mut body = serde_json::json!({ "error": "failed to prepare worktree" });
    let before = body.clone();
    attach_build_tree(&mut body, None);
    assert_eq!(body, before);
}

#[test]
fn build_tree_leaves_a_non_object_body_alone() {
    let mut body = serde_json::json!("not an object");
    attach_build_tree(&mut body, Some(&managed_tree(true)));
    assert_eq!(body, serde_json::json!("not an object"));
}

/// Re-attaching onto a body that already carries the tree changes nothing,
/// which is what lets `execute_spawn_build` merge it onto the success body
/// the inner fn already rendered.
#[test]
fn build_tree_attach_is_idempotent() {
    let tree = managed_tree(true);
    let mut once = serde_json::json!({ "status": "healthy" });
    tree.attach(&mut once);
    let mut twice = once.clone();
    attach_build_tree(&mut twice, Some(&tree));
    assert_eq!(once, twice);
}

/// Source guard: `execute_spawn_build` merges the build tree on BOTH arms,
/// as it does the identity and the slot id. The Err arm is the one #309 left
/// bare.
#[test]
fn execute_spawn_build_attaches_the_build_tree_on_both_arms() {
    let body = fn_source("async fn execute_spawn_build(");
    let merges = body
        .matches("attach_build_tree(&mut body, side.tree.as_ref())")
        .count();
    assert_eq!(
        merges, 2,
        "execute_spawn_build must call `attach_build_tree` on the Ok arm AND the Err arm \
         (found {merges}): a failed build's body must name the runner and schemas commits \
         it compiled. Body scanned:\n{body}"
    );
}

/// Source guard: the spawn-test body has ONE renderer for the build-tree
/// fields. A second hand-written `resp["schemas_…"]` in the inner fn could
/// drift from what the failure bodies carry.
#[test]
fn the_build_tree_fields_have_one_renderer() {
    let body = fn_source("async fn execute_spawn_build_inner(");
    for key in [
        "resp[\"schemas_",
        "resp[\"git_ref",
        "resp[\"worktree_path\"]",
    ] {
        assert!(
            !body.contains(key),
            "execute_spawn_build_inner writes `{key}` directly; render it through \
             `SpawnBuildTree::attach` so failure bodies carry the same field"
        );
    }
}

/// Source guard: the SYNCHRONOUS spawn-test path must race its terminal
/// wait against the shutdown signal.
///
/// A bare `await_terminal(&sub_arc).await` holds the HTTP connection open
/// for the whole cargo build with nothing written. Axum's graceful shutdown
/// drops the LISTENER immediately but waits for in-flight connections, so
/// during a restart that produced the reported incident: the replacement
/// supervisor bound the port and answered `Runner not found` from an empty
/// registry, while the old process stayed alive compiling, holding this
/// connection, addressable by nobody — and the caller got `HTTP=000` when it
/// was finally force-killed. The race is what turns that into an answer.
#[test]
fn sync_spawn_test_wait_is_shutdown_aware() {
    let body = fn_source("pub async fn spawn_test(");
    assert!(
        body.contains("await_terminal"),
        "spawn_test's sync path no longer awaits the submission's terminal state — did the \
             handler get restructured? Re-point this guard at whatever replaced it."
    );
    assert!(
        body.contains("state.shutdown_signal()"),
        "spawn_test's synchronous terminal wait is not raced against \
             `state.shutdown_signal()`. Without that race a supervisor shutdown during a \
             20-50 minute build drops the caller's connection with no response written at all \
             (`curl` reports HTTP=000) and the caller never learns the runner id it created. \
             Body scanned:\n{body}"
    );
    assert!(
        body.contains("spawn_abandoned_body"),
        "spawn_test observes the shutdown but does not answer with \
             `spawn_abandoned_body`. Detecting the shutdown and still returning nothing useful \
             reproduces the defect in a politer form: the caller must be able to tell \
             'abandoned' from 'failed' and from 'it worked and I was not told'."
    );
}

/// A shutdown latched before the synchronous wait starts takes the shutdown arm:
/// on this current-thread runtime the exec task has not run, so the submission
/// is not terminal. The answer says abandoned and names the action the mint
/// created.
#[tokio::test]
async fn spawn_test_abandoned_at_shutdown_names_its_action() {
    use axum::response::IntoResponse;
    let (state, _root) = state_over_an_empty_runner_tree();
    state.signal_shutdown();

    let resp = super::spawn_test(
        axum::extract::State(state.clone()),
        axum::http::HeaderMap::new(),
        axum::Json(serde_json::json!({"rebuild": false})),
    )
    .await
    .expect("the abandoned spawn renders its answer")
    .into_response();
    let (status, body) = json_body(resp).await;

    assert_eq!(status, 503, "{body}");
    assert_eq!(body["error"], "spawn_abandoned", "{body}");
    crate::dev_action::test_support::assert_the_ack_carries_its_action_fields(&body);
    assert_eq!(
        body["action_id"],
        only_action(&state).await.action_id.to_string()
    );
}

/// S-4 at the route: the spawn path hands `paired_profile_id` to the
/// paired-state decision UNCONDITIONALLY (so an absent id reaches the
/// primary-snapshot arm, which `no_paired_profile_id_applies_the_primary_snapshot`
/// pins), and surfaces both new response fields. The identity argument
/// (Phase 8b) precedes it; only a `fresh_device_identity` runner skips the copy. Re-wrapping the call in
/// `if let Some(..)` — the pre-S-4 shape, under which a default spawn came
/// up unpaired — fails here.
#[test]
fn spawn_path_applies_paired_state_even_without_a_profile_id() {
    let body = fn_source("async fn execute_spawn_build_inner(");
    assert!(
        body.split_whitespace()
            .collect::<String>()
            .contains("body.paired_profile_id.as_deref(),id,){")
            && body.contains("let paired_state = match apply_paired_state_for_spawn("),
        "execute_spawn_build_inner must pass the OPTIONAL paired_profile_id straight to \
             apply_paired_state_for_spawn, so an absent id snapshots the primary"
    );
    assert!(
        !body.contains("if let Some(profile_id) = body.paired_profile_id"),
        "the paired-state copy is gated on a profile id again — a default spawn-test would \
             come up unpaired (plan 2026-09-23-conductor-e2e-phase1-defects, S-4)"
    );
    assert!(body.contains("resp[\"paired_state\"]"));
    assert!(body.contains("resp[\"coord_credential\"]"));
}

/// Read one function's body out of this source file, bounded at its own
/// closing brace ([`crate::source_scan::fn_body`]) so a match in a LATER item
/// can never satisfy an assertion. Same technique as
/// `no_spawn_site_mints_a_port_derived_instance_name`'s positive half.
fn fn_source(signature: &str) -> String {
    let this_file = fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("src")
            .join("routes")
            .join("runners.rs"),
    )
    .expect("this source file must be readable")
    .replace("\r\n", "\n");
    // Production code only, so a body bounded by EOF cannot run on into
    // the test module while it is inline and stop short once extracted.
    crate::source_scan::fn_body(production_span(&this_file), signature)
        .unwrap_or_else(|| panic!("`{signature}` must exist — did it get renamed?"))
        .to_string()
}

fn write_file(path: &std::path::Path, contents: &[u8]) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("mkdir parent");
    }
    fs::write(path, contents).expect("write file");
}

#[tokio::test]
async fn returns_dist_missing_when_dist_index_absent() {
    // Repro of the exact silent-success bug: src/ has files but
    // dist/index.html is gone. Old code returned false (not stale);
    // new code must return Some(DistMissing).
    let tmp = TempDir::new().expect("tempdir");
    write_file(
        &tmp.path().join("src").join("App.tsx"),
        b"export const App = () => null;",
    );

    let result = check_dist_freshness(tmp.path()).await;
    assert_eq!(
        result,
        Some(FrontendStaleReason::DistMissing),
        "missing dist/index.html must be flagged DistMissing, not silently treated as fresh"
    );
}

#[tokio::test]
async fn returns_dist_missing_even_when_src_tree_is_empty() {
    // Edge case: no src files at all, no dist either. Should still
    // flag DistMissing rather than silently returning None — a
    // runner with no embedded frontend is broken regardless of
    // whether src/ has anything to drift.
    let tmp = TempDir::new().expect("tempdir");
    let result = check_dist_freshness(tmp.path()).await;
    assert_eq!(result, Some(FrontendStaleReason::DistMissing));
}

/// The built tree's root itself is gone: `BuildTreeRemoved`, not
/// `DistMissing`, whose `npm run build` remedy cannot bring a tree back (plan
/// `2026-11-13-spawn-test-opportunistic-prune-deletes-the-container-it-just-built`,
/// D3).
#[tokio::test]
async fn returns_build_tree_removed_when_the_root_itself_is_absent() {
    let tmp = TempDir::new().expect("tempdir");
    let gone = tmp
        .path()
        .join(".spawn-origin_main")
        .join("qontinui-runner");
    assert_eq!(
        check_dist_freshness(&gone).await,
        Some(FrontendStaleReason::BuildTreeRemoved),
        "an absent root is a removed tree, not a missing dist/"
    );
}

/// What a spawn door answers on each refusal: the token, the reason on the
/// wire, and a remedy that fits the cause. A removed tree's remedy never sends
/// the caller to rebuild the frontend, and offers a retry only where a retry
/// brings the tree back: a managed container, whose message also names the
/// sweeps that keep a container while its lock is held.
#[test]
fn a_frontend_refusal_names_the_remedy_for_its_own_cause() {
    use super::CheckedTree;
    let managed_root = std::path::Path::new("/ws/.spawn-origin_main/qontinui-runner");
    let caller_root = std::path::Path::new("/home/me/runner-checkout");
    let live_root = std::path::Path::new("/ws/qontinui-runner");
    let removed = |tree: CheckedTree<'_>| {
        let body =
            super::frontend_refusal_body(FrontendStaleReason::BuildTreeRemoved, None, Some(tree));
        assert_eq!(body["error"], "frontend_build_tree_removed");
        assert_eq!(body["frontend_stale_reason"], "build_tree_removed");
        assert_eq!(body["frontend_stale"], true);
        let message = body["message"].as_str().expect("a message").to_string();
        assert!(
            message.contains(&tree.root().display().to_string()),
            "{message}"
        );
        assert!(!message.contains("npm run build"), "{message}");
        message
    };
    let managed = removed(CheckedTree::Managed(managed_root));
    assert!(managed.contains("Retry the spawn"), "{managed}");
    assert!(managed.contains("sweep"), "{managed}");
    for unretryable in [
        removed(CheckedTree::CallerOwned(caller_root)),
        removed(CheckedTree::Live(live_root)),
    ] {
        assert!(unretryable.contains("retry"), "{unretryable}");
        assert!(unretryable.contains("cannot help"), "{unretryable}");
        assert!(!unretryable.contains("Retry the spawn"), "{unretryable}");
    }
    assert!(removed(CheckedTree::CallerOwned(caller_root)).contains("worktree_path"));
    assert!(removed(CheckedTree::Live(live_root)).contains("--project-dir"));

    let root = Some(CheckedTree::Managed(managed_root));
    let missing = super::frontend_refusal_body(FrontendStaleReason::DistMissing, None, root);
    assert_eq!(missing["error"], "frontend_dist_missing");
    assert_eq!(missing["frontend_stale_reason"], "dist_missing");
    assert!(
        missing["message"]
            .as_str()
            .is_some_and(|m| m.contains("npm run build")),
        "{missing}"
    );

    let strict = super::frontend_refusal_body(FrontendStaleReason::SrcDrift, Some(2), root);
    assert_eq!(strict["error"], "frontend_stale");
    assert_eq!(strict["frontend_stale_reason"], "src_newer_than_dist");
    assert_eq!(strict["stale_slot_id"], 2);

    for reason in [
        FrontendStaleReason::DistMissing,
        FrontendStaleReason::BuildTreeRemoved,
    ] {
        assert!(reason.refuses_unconditionally(), "{reason:?}");
    }
    for reason in [
        FrontendStaleReason::BuildFailed,
        FrontendStaleReason::SrcDrift,
    ] {
        assert!(!reason.refuses_unconditionally(), "{reason:?}");
    }
}

#[tokio::test]
async fn returns_src_drift_when_src_newer_than_dist() {
    // Build dist first, then write src/. The src file's mtime will
    // be at least as new as dist/index.html — sleep is enough on
    // every supported platform to guarantee strict-newer.
    let tmp = TempDir::new().expect("tempdir");
    write_file(&tmp.path().join("dist").join("index.html"), b"<old/>");

    // Filesystem mtime resolution can be coarse (FAT = 2s, HFS = 1s);
    // sleep enough to clear the worst case so the assertion is
    // deterministic.
    std::thread::sleep(std::time::Duration::from_millis(2100));

    write_file(
        &tmp.path().join("src").join("App.tsx"),
        b"export const App = () => 'changed';",
    );

    let result = check_dist_freshness(tmp.path()).await;
    assert_eq!(result, Some(FrontendStaleReason::SrcDrift));
}

#[tokio::test]
async fn returns_none_when_dist_newer_than_src() {
    // Happy path: src/ written, then dist built afterward.
    let tmp = TempDir::new().expect("tempdir");
    write_file(
        &tmp.path().join("src").join("App.tsx"),
        b"export const App = () => null;",
    );

    std::thread::sleep(std::time::Duration::from_millis(2100));

    write_file(
        &tmp.path().join("dist").join("index.html"),
        b"<!doctype html><html/>",
    );

    let result = check_dist_freshness(tmp.path()).await;
    assert_eq!(
        result, None,
        "dist newer than src is the healthy state; must not be flagged"
    );
}

#[tokio::test]
async fn ignores_unrelated_extensions_in_src() {
    // Touching a .md or .png in src/ shouldn't trip the drift signal —
    // the walker only looks at .ts/.tsx/.css/.json/.html.
    let tmp = TempDir::new().expect("tempdir");
    write_file(&tmp.path().join("dist").join("index.html"), b"<built/>");
    std::thread::sleep(std::time::Duration::from_millis(2100));
    write_file(&tmp.path().join("src").join("README.md"), b"# notes");
    write_file(&tmp.path().join("src").join("logo.png"), b"\x89PNG fake");

    let result = check_dist_freshness(tmp.path()).await;
    assert_eq!(
        result, None,
        "non-source extensions must not trigger SrcDrift"
    );
}

/// Pins the built-tree fix: the freshness verdict follows the root you
/// pass, not some implicitly-derived live tree. A `git_ref` /
/// `worktree_path` spawn-test build embeds the BUILT tree's `dist/`, so
/// `resolve_frontend_stale_for_spawn` must hand `check_dist_freshness`
/// that tree — checking a stale live tree instead produced false
/// `src_newer_than_dist` warnings (and spurious 503s under
/// `frontend_strict`) for perfectly fresh worktree builds.
#[tokio::test]
async fn freshness_verdict_follows_the_root_passed_not_the_live_tree() {
    let tmp = TempDir::new().expect("tempdir");
    let live_root = tmp.path().join("live");
    let worktree_root = tmp.path().join("worktree");

    // Live tree: dist built first, then src edited → stale (SrcDrift).
    write_file(&live_root.join("dist").join("index.html"), b"<old/>");
    // Worktree: src written first, dist built after → fresh.
    write_file(
        &worktree_root.join("src").join("App.tsx"),
        b"export const App = () => 'worktree';",
    );

    // Coarse-mtime safety margin (FAT = 2s), same as the other tests.
    std::thread::sleep(std::time::Duration::from_millis(2100));

    write_file(
        &live_root.join("src").join("App.tsx"),
        b"export const App = () => 'edited after build';",
    );
    write_file(
        &worktree_root.join("dist").join("index.html"),
        b"<!doctype html><html/>",
    );

    assert_eq!(
        check_dist_freshness(&worktree_root).await,
        None,
        "fresh worktree build must not be flagged stale just because the live tree drifted"
    );
    assert_eq!(
        check_dist_freshness(&live_root).await,
        Some(FrontendStaleReason::SrcDrift),
        "the live tree really is stale — the verdict must follow the root passed"
    );
}

#[test]
fn frontend_stale_reason_wire_format_is_stable() {
    // External callers parse the `frontend_stale_reason` string —
    // pin the wire format so a refactor can't silently rename it.
    assert_eq!(FrontendStaleReason::BuildFailed.as_str(), "build_failed");
    assert_eq!(
        FrontendStaleReason::SrcDrift.as_str(),
        "src_newer_than_dist"
    );
    assert_eq!(FrontendStaleReason::DistMissing.as_str(), "dist_missing");
    assert_eq!(
        FrontendStaleReason::BuildTreeRemoved.as_str(),
        "build_tree_removed"
    );
}

/// D3 at source level (plan
/// `2026-11-13-spawn-test-opportunistic-prune-deletes-the-container-it-just-built`):
/// spawn-test reads its frontend verdict while it still holds its container's
/// lock, and refuses on it before it starts a runner. The build itself cannot
/// run in a unit test (`tests/spawn_test_build_result.rs`), so the wiring is
/// pinned here.
///
/// The lock used to be bound inside the rebuild block, so it was released
/// before the verdict read the built tree, and the spawn's own sweep deleted
/// the container in between. The brace walk fails if the guard is declared in
/// a scope that closes before the verdict, and the use count if anything
/// releases it early (`= None`, `.take()`, a second `drop`). A build that fell
/// back to a stale exe reads no tree (review round 1, S4), and the sweep runs
/// once the container is released (S3).
#[test]
fn spawn_test_reads_its_frontend_verdict_under_its_container_lock_and_before_starting() {
    let source = fn_source("async fn execute_spawn_build_inner(");
    let body: String = source
        .lines()
        .filter(|line| !line.trim_start().starts_with("//"))
        .flat_map(str::split_whitespace)
        .collect();
    let declared = "letmutcontainer_guard:Option<crate::spawn_worktree::SpawnContainerGuard>=None;";
    let verdict = "resolve_frontend_stale_for_spawn(";
    let released = "drop(container_guard);";
    let mut last = 0;
    for mark in [
        declared,
        "take_container_for_spawn(state,&container,&taker,no_wait,queue_budget)",
        "container_guard=Some(guard);",
        "crate::spawn_worktree::prepare_worktree(",
        "letmutbuild_result=run_detailed(build_dir_override.clone(),",
        "letchecked_tree=ifmatches!(build_succeeded,Some(false)){None}",
        verdict,
        released,
        "state.sweep_spawn_worktrees(None).await",
        "frontend_refusal_body(reason,stale_slot_id,checked_tree)",
        "apply_paired_state_for_spawn(",
        "manager::start_managed_runner(",
    ] {
        let at = body[last..]
            .find(mark)
            .unwrap_or_else(|| panic!("execute_spawn_build_inner: no {mark} after byte {last}"));
        last += at + mark.len();
    }
    assert_eq!(
        body.matches(verdict).count(),
        1,
        "one frontend verdict, read under the lock; a second one read after the start would \
         read a tree nothing protects"
    );
    // Structure, read with comments and literals stripped: no brace or name
    // in a message or a comment counts.
    let code: String = crate::source_scan::code_only(&source)
        .split_whitespace()
        .collect();
    assert_eq!(
        code.matches("container_guard").count(),
        3,
        "container_guard is declared, assigned once and dropped once, and used no other way"
    );
    let from = code.find(declared).expect("the declaration") + declared.len();
    let to = code.find(released).expect("the release");
    let mut depth = 0i32;
    for c in code[from..to].chars() {
        match c {
            '{' => depth += 1,
            '}' => depth -= 1,
            _ => {}
        }
        assert!(
            depth >= 0,
            "container_guard's scope closes before it is released, so the verdict between \
             them is not read under the container lock"
        );
    }
}

/// S8 (review round 1 of plan
/// `2026-11-13-spawn-test-opportunistic-prune-deletes-the-container-it-just-built`):
/// a spawn-test's wait for its container is a queue wait. Under `no-wait` a held
/// container answers `spawn_container_busy` naming its holder; a queue budget
/// bounds the wait and its timeout names the holder too; a free container is
/// taken at once either way.
#[tokio::test]
async fn a_spawn_tests_container_wait_honours_no_wait_and_its_queue_budget() {
    let state = make_state();
    let container = std::path::Path::new("/tmp/test/.spawn-origin_main");
    let held = state
        .spawn_container_locks
        .try_take(container, "spawn-test test-1 (requester a)")
        .expect("free");

    let refused =
        super::take_container_for_spawn(&state, container, "spawn-test test-2", true, None)
            .await
            .err()
            .expect("a held container refuses a no-wait take");
    match refused {
        crate::error::SupervisorError::SpawnContainerBusy {
            container: named,
            holder,
        } => {
            assert_eq!(named, container.display().to_string());
            assert_eq!(holder.as_deref(), Some("spawn-test test-1 (requester a)"));
        }
        other => panic!("expected spawn_container_busy, got {other:?}"),
    }

    let budget = Duration::from_millis(50);
    let timed_out = super::take_container_for_spawn(
        &state,
        container,
        "spawn-test test-2",
        false,
        Some(budget),
    )
    .await
    .err()
    .expect("a held container outlasts a short queue budget");
    match timed_out {
        crate::error::SupervisorError::Timeout(message) => {
            assert!(message.contains("for spawn container"), "{message}");
            assert!(
                message.contains("held by spawn-test test-1 (requester a)"),
                "{message}"
            );
        }
        other => panic!("expected a queue timeout, got {other:?}"),
    }

    drop(held);
    let taken = super::take_container_for_spawn(&state, container, "spawn-test test-2", true, None)
        .await
        .expect("a free container is taken under no-wait");
    assert!(taken.wait.is_none(), "a free container is no wait");
    drop(taken);
    let taken = super::take_container_for_spawn(
        &state,
        container,
        "spawn-test test-2",
        false,
        Some(budget),
    )
    .await
    .expect("a free container is taken within any budget");
    assert_eq!(
        taken.budget_left,
        Some(budget),
        "a free container leaves the build all of its budget"
    );
}

/// Waits, yielding, until the log names `wanted`. Yields rather than sleeps,
/// so a paused tokio clock does not move while it waits.
async fn yield_until_logged(state: &crate::state::SharedState, wanted: &str) {
    for _ in 0..10_000 {
        if state
            .logs
            .history()
            .await
            .iter()
            .any(|entry| entry.message.contains(wanted))
        {
            return;
        }
        tokio::task::yield_now().await;
    }
    panic!("the log never named {wanted:?}");
}

/// Review round 2 of plan
/// `2026-11-13-spawn-test-opportunistic-prune-deletes-the-container-it-just-built`:
/// a container that comes free only as `queue_timeout_secs` runs out leaves the
/// build nothing to queue with, so the spawn answers 504 there and then, naming
/// the build it waited for, instead of starting the build's queue watcher on a
/// zero timer. One that comes free earlier hands on exactly what is left, and
/// says whom it waited for. On a paused clock, so both are exact.
#[tokio::test(start_paused = true)]
async fn a_container_wait_that_spends_the_queue_budget_is_a_504_naming_its_holder() {
    let state = make_state();
    let container = std::path::PathBuf::from("/tmp/test/.spawn-origin_main");
    let budget = Duration::from_secs(60);
    let wait_for = |taker: &'static str| {
        let (state, container) = (state.clone(), container.clone());
        tokio::spawn(async move {
            super::take_container_for_spawn(&state, &container, taker, false, Some(budget))
                .await
                .map(|taken| (taken.budget_left, taken.wait))
        })
    };

    // The holder lets go just as the budget runs out.
    let held = state
        .spawn_container_locks
        .try_take(&container, "spawn-test test-1")
        .expect("free");
    let waiter = wait_for("spawn-test test-2");
    yield_until_logged(&state, "spawn-test test-2: waiting for spawn container").await;
    drop(held);
    tokio::time::advance(budget).await;
    match waiter.await.expect("the waiter ran") {
        Err(crate::error::SupervisorError::Timeout(message)) => {
            assert!(
                message.contains("all of queue_timeout_secs=60"),
                "{message}"
            );
            assert!(
                message.contains("held by spawn-test test-1 when the wait began"),
                "{message}"
            );
            assert!(
                message.contains("never queued for a cargo build slot"),
                "{message}"
            );
        }
        other => panic!("expected a 504 for the spent budget, got {other:?}"),
    }
    assert_eq!(
        state.spawn_container_locks.holder(&container),
        None,
        "the 504 lets go of the container it took"
    );

    // The holder lets go with 15 s of the budget left.
    let held = state
        .spawn_container_locks
        .try_take(&container, "spawn-test test-1")
        .expect("free");
    let waiter = wait_for("spawn-test test-3");
    yield_until_logged(&state, "spawn-test test-3: waiting for spawn container").await;
    tokio::time::advance(Duration::from_secs(45)).await;
    drop(held);
    let (left, wait) = waiter
        .await
        .expect("the waiter ran")
        .expect("taken with budget to spare");
    assert_eq!(left, Some(Duration::from_secs(15)));
    let wait = wait.expect("a held container is a wait");
    assert_eq!(wait.waited, Duration::from_secs(45));
    assert_eq!(wait.held.holder.as_deref(), Some("spawn-test test-1"));
}

/// Review round 2 of plan
/// `2026-11-13-spawn-test-opportunistic-prune-deletes-the-container-it-just-built`:
/// a build whose own queue wait runs out after a wait for its container says
/// how the caller's `queue_timeout_secs` was split between the two, rather
/// than charging all of it to the slot (or the frontend lock). Without a
/// container wait the message is the phase's own. The first attempt carries the
/// container wait and queues with what it left; the poisoned-slot retry queues
/// afresh with the whole budget, so its message carries none.
#[test]
fn a_build_queue_timeout_splits_its_budget_with_the_container_wait() {
    let wait = super::ContainerWait {
        container: std::path::PathBuf::from("/ws/.spawn-origin_main"),
        held: crate::spawn_worktree::ContainerHeld {
            holder: Some("spawn-test test-1".to_string()),
        },
        waited: Duration::from_millis(45_400),
    };
    assert_eq!(
        super::spawn_queue_timeout_message(BuildPhase::AwaitingSlot, 60, None, 2),
        BuildPhase::AwaitingSlot.timeout_message(60, 2)
    );
    let slot = super::spawn_queue_timeout_message(BuildPhase::AwaitingSlot, 60, Some(&wait), 2);
    assert!(slot.contains("waited 15s for a cargo build slot"), "{slot}");
    assert!(
        slot.contains("after 45s of queue_timeout_secs=60"),
        "{slot}"
    );
    assert!(
        slot.contains("spawn container \"/ws/.spawn-origin_main\""),
        "{slot}"
    );
    assert!(
        slot.contains("held by spawn-test test-1 when the wait began"),
        "{slot}"
    );
    assert!(!slot.contains("waited 60s"), "{slot}");
    let npm = super::spawn_queue_timeout_message(BuildPhase::AwaitingNpmLock, 60, Some(&wait), 2);
    assert!(
        npm.contains("waited 15s, blocked on the frontend (pnpm) lock with 2 cargo permits free"),
        "{npm}"
    );
    assert!(npm.contains("after 45s of queue_timeout_secs=60"), "{npm}");

    let left = super::queue_budget_left(Duration::from_secs(60), &wait).expect("budget left");
    assert_eq!(left, Duration::from_millis(14_600));

    let body: String = fn_source("async fn execute_spawn_build_inner(")
        .lines()
        .filter(|line| !line.trim_start().starts_with("//"))
        .flat_map(str::split_whitespace)
        .collect();
    for wiring in [
        "race_build_against_queue_budget(state,fut,phase_marker,budget,queue_timeout_secs.unwrap_or(budget.as_secs()),container_wait.as_ref(),)",
        "letmutbuild_result=run_detailed(build_dir_override.clone(),build_queue_budget,container_wait,)",
        "run_detailed(build_dir_override.clone(),queue_budget,None)",
    ] {
        assert!(
            body.contains(wiring),
            "execute_spawn_build_inner: no {wiring}"
        );
    }
    let race: String = fn_source("async fn race_build_against_queue_budget<")
        .lines()
        .filter(|line| !line.trim_start().starts_with("//"))
        .flat_map(str::split_whitespace)
        .collect();
    let wiring =
        "SupervisorError::Timeout(spawn_queue_timeout_message(phase,queue_timeout_secs,container_wait,";
    assert!(
        race.contains(wiring),
        "race_build_against_queue_budget: no {wiring}"
    );
}

/// W1 (review round 1 of plan
/// `2026-11-13-spawn-test-opportunistic-prune-deletes-the-container-it-just-built`):
/// `DELETE /spawn-worktrees` runs its sweep on a task of its own, so a client
/// that hangs up mid-sweep drops only its wait. The sweep keeps the lock of the
/// container it is removing until the removal is done: a builder that takes
/// that lock next finds the container gone, never half-removed.
#[tokio::test]
async fn a_delete_spawn_worktrees_hang_up_leaves_the_removal_to_finish_under_its_lock() {
    let tmp = TempDir::new().expect("tempdir");
    let runner = tmp.path().join("qontinui-runner");
    // `find_repo_root`'s marker; the sweep's git calls fail on it and fall
    // through to the directory delete, as on a broken registration.
    fs::create_dir_all(runner.join(".git")).expect("mkdir .git");
    fs::create_dir_all(runner.join("src-tauri")).expect("mkdir src-tauri");
    fs::create_dir_all(tmp.path().join("qontinui-schemas")).expect("mkdir schemas");
    let container = tmp.path().join(".spawn-origin_main");
    for i in 0..200 {
        write_file(
            &container
                .join("qontinui-runner")
                .join("src")
                .join(format!("f{i}.ts")),
            b"export {};",
        );
    }
    let state = make_state_at(&runner);

    let request = tokio::spawn(super::prune_spawn_worktrees_endpoint(
        axum::extract::State(state.clone()),
        axum::extract::Query(super::PruneSpawnQuery {
            older_than_hours: Some(0),
        }),
    ));
    // Hang up the moment the sweep holds the container: on this single-threaded
    // runtime nothing runs between the read and the abort.
    let budget = crate::test_clock::poll_budget(Duration::from_secs(30));
    let deadline = std::time::Instant::now() + budget;
    while state.spawn_container_locks.holder(&container).as_deref()
        != Some(crate::spawn_worktree::SPAWN_SWEEP_TAKER)
    {
        assert!(
            std::time::Instant::now() < deadline,
            "the sweep did not take the container within {budget:?}"
        );
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    request.abort();

    let _builder = state
        .spawn_container_locks
        .take(&container, "a builder")
        .await;
    assert!(
        !container.exists(),
        "a builder took the container's lock while its removal was unfinished"
    );
}

/// Pin the default + explicit-true wire shapes for the
/// `cleanup_worktree_on_fail` flag. External agents call this endpoint
/// with arbitrary JSON; a typo or default-change must be caught here.
#[test]
fn spawn_test_request_cleanup_worktree_on_fail_defaults_false() {
    // Empty payload (every field at default) — flag must be false so
    // existing callers' idempotent-reuse semantics are preserved.
    let req: super::SpawnTestRequest =
        serde_json::from_str("{}").expect("deserialize empty SpawnTestRequest");
    assert!(
        !req.cleanup_worktree_on_fail,
        "default must be false (idempotent reuse)"
    );
}

#[test]
fn spawn_test_request_cleanup_worktree_on_fail_explicit_true() {
    // Explicit opt-in by an agent that wants a fresh worktree on the
    // next attempt after a downstream cargo failure.
    let req: super::SpawnTestRequest =
        serde_json::from_str(r#"{"cleanup_worktree_on_fail": true}"#)
            .expect("deserialize SpawnTestRequest with cleanup_worktree_on_fail");
    assert!(req.cleanup_worktree_on_fail);
}

/// Phase 2b — `paired_profile_id` defaults to None and round-trips a
/// supplied string verbatim. Pinned so a typo or default-change is
/// caught here rather than at `/manual-test-coord` runtime.
#[test]
fn spawn_test_request_paired_profile_id_defaults_none() {
    let req: super::SpawnTestRequest =
        serde_json::from_str("{}").expect("deserialize empty SpawnTestRequest");
    assert!(req.paired_profile_id.is_none());
}

#[test]
fn spawn_test_request_paired_profile_id_explicit() {
    let req: super::SpawnTestRequest =
        serde_json::from_str(r#"{"paired_profile_id":"jspinak-spaceship"}"#)
            .expect("deserialize SpawnTestRequest with paired_profile_id");
    assert_eq!(req.paired_profile_id.as_deref(), Some("jspinak-spaceship"));
}

// -------------------------------------------------------------------
// Phase 2b — apply_paired_profile helper tests.
// -------------------------------------------------------------------

#[test]
fn apply_paired_profile_rejects_traversal() {
    let tmp_profiles = tempfile::tempdir().unwrap();
    let tmp_data = tempfile::tempdir().unwrap();
    for bad in ["", "../etc", "a/b", "a\\b", ".."] {
        let result = super::apply_paired_profile(bad, tmp_profiles.path(), tmp_data.path());
        assert!(
            result.is_err(),
            "profile_id={:?} must be rejected as traversal",
            bad
        );
        let (status, _body) = result.err().unwrap();
        assert_eq!(status, axum::http::StatusCode::BAD_REQUEST);
    }
}

#[test]
fn apply_paired_profile_404_when_snapshot_missing() {
    let tmp_profiles = tempfile::tempdir().unwrap();
    let tmp_data = tempfile::tempdir().unwrap();
    let result =
        super::apply_paired_profile("does-not-exist", tmp_profiles.path(), tmp_data.path());
    let (status, body) = result.expect_err("must error");
    assert_eq!(status, axum::http::StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "profile_not_found");
    assert_eq!(body["paired_profile_id"], "does-not-exist");
}

#[test]
fn apply_paired_profile_copies_paired_user_only_when_no_tokens() {
    // Snapshot dir has paired_user.json but no auth_tokens.enc.
    // applied list must include only the file actually present.
    let tmp_profiles = tempfile::tempdir().unwrap();
    let tmp_data = tempfile::tempdir().unwrap();
    let snapshot = tmp_profiles.path().join("dev-profile");
    std::fs::create_dir_all(&snapshot).unwrap();
    std::fs::write(
        snapshot.join("paired_user.json"),
        r#"{"user_id":"abc","tenant_id":"def"}"#,
    )
    .unwrap();

    let applied = super::apply_paired_profile("dev-profile", tmp_profiles.path(), tmp_data.path())
        .expect("must succeed");

    assert_eq!(applied, vec!["paired_user.json".to_string()]);
    // File landed in the data dir.
    let dst = tmp_data.path().join("paired_user.json");
    assert!(dst.exists(), "paired_user.json must be copied to data dir");
    let copied = std::fs::read_to_string(&dst).unwrap();
    assert!(copied.contains("abc"));
}

#[test]
fn apply_paired_profile_copies_both_files_when_present() {
    let tmp_profiles = tempfile::tempdir().unwrap();
    let tmp_data = tempfile::tempdir().unwrap();
    let snapshot = tmp_profiles.path().join("paired");
    std::fs::create_dir_all(&snapshot).unwrap();
    std::fs::write(snapshot.join("paired_user.json"), b"{}").unwrap();
    std::fs::write(snapshot.join("auth_tokens.enc"), b"\x00\x01\x02").unwrap();

    let applied = super::apply_paired_profile("paired", tmp_profiles.path(), tmp_data.path())
        .expect("must succeed");

    assert_eq!(
        applied,
        vec![
            "paired_user.json".to_string(),
            "auth_tokens.enc".to_string()
        ]
    );
    assert!(tmp_data.path().join("paired_user.json").exists());
    assert!(tmp_data.path().join("auth_tokens.enc").exists());
}

/// The spawn-test route must write the profile snapshot into the SPAWNED
/// RUNNER'S per-instance dir — the same
/// `<config_dir>/com.qontinui.runner/instances/<runner id>` that
/// `process::manager` exports to the child as `QONTINUI_CONFIG_DIR` +
/// `QONTINUI_SECURE_STORAGE_DIR`.
///
/// The bug this pins: the wrapper used to copy into the shared
/// `dirs::data_local_dir()/com.qontinui.runner` fallback, which a
/// supervisor-spawned runner never consults (its env vars win). The spawn
/// reported `paired_profile_applied` and the runner came up UNPAIRED.
///
/// Driven through the real `apply_paired_state_for_spawn` rather than
/// re-deriving the destination, so re-inlining a different path in the
/// route fails here even though the helper itself is unchanged. Every root
/// is a tempdir's ([`crate::config::AmbientUserDirs::At`]): the profile
/// snapshot under its harness home, the destination under its config dir.
#[test]
fn instance_config_dir_is_where_apply_paired_profile_for_spawn_writes() {
    let tmp = tempfile::TempDir::new().expect("tempdir");
    let dirs = crate::config::AmbientUserDirs::At(tmp.path().to_path_buf());
    let unique = "supervisor-selftest";
    let runner_id = format!("test-{unique}");
    let home = dirs.home_dir().expect("At has a home");
    let dest = crate::process::instance_config_dir(&dirs, &runner_id).expect("an instance root");
    let snapshot = home.join(".qontinui").join("profiles").join(unique);
    std::fs::create_dir_all(&snapshot).expect("create profile snapshot dir");
    std::fs::write(
        snapshot.join("paired_user.json"),
        r#"{"user_id":"selftest"}"#,
    )
    .expect("write paired_user.json");
    std::fs::write(snapshot.join("auth_tokens.enc"), b"\x00\x01\x02")
        .expect("write auth_tokens.enc");

    let report = super::apply_paired_state_for_spawn(
        &dirs,
        crate::process::instance_root::DeviceIdentity::Harness,
        Some(unique),
        &runner_id,
    )
    .expect("must succeed");

    assert_eq!(report["source"], "paired_profile");
    assert_eq!(
        report["applied"],
        serde_json::json!(["paired_user.json", "auth_tokens.enc"])
    );
    // The destination is the per-instance dir, spelled out literally so a
    // drift on the ROUTE side trips this assertion. The spawn side (the
    // `cmd.env(...)` that tells the child to read this dir) is pinned
    // separately by
    // `process::manager::tests::apply_instance_root_env_exports_the_root_and_confines_every_location`
    // and, end to end, by `paired_state_writer_targets_the_childs_secure_storage_dir`.
    let expected = dirs
        .config_dir()
        .expect("At has a config dir")
        .join("com.qontinui.runner")
        .join("instances")
        .join(&runner_id);
    assert_eq!(dest, expected);
    assert!(
        dest.join("paired_user.json").exists(),
        "paired_user.json must land in the runner's instance dir {dest:?}"
    );
    assert!(
        dest.join("auth_tokens.enc").exists(),
        "auth_tokens.enc must land in the runner's instance dir {dest:?}"
    );
    // And NOT in the shared fallback the runner ignores.
    assert_ne!(
        Some(dest),
        crate::process::primary_paired_state_dir(&dirs),
        "the copy landed in the shared fallback the runner ignores"
    );
}

/// The paired-state writer and the spawn's env block agree END TO END: the dir
/// `apply_paired_state_for_spawn` copies the pairing into is exactly the
/// `QONTINUI_SECURE_STORAGE_DIR` the child is handed, and it lies inside the
/// child's `QONTINUI_INSTANCE_ROOT` (plan
/// `2026-10-04-a-subject-runner-must-be-fully-isolated-from-the-harness-runner`
/// Phase 4). Both sides are driven for real — the env block against a real
/// `Command` — so neither can drift without failing here.
#[test]
fn paired_state_writer_targets_the_childs_secure_storage_dir() {
    let tmp = tempfile::TempDir::new().expect("tempdir");
    let dirs = crate::config::AmbientUserDirs::At(tmp.path().to_path_buf());
    let unique = "supervisor-selftest-secure";
    let runner_id = format!("test-{unique}");
    let home = dirs.home_dir().expect("At has a home");
    let snapshot = home.join(".qontinui").join("profiles").join(unique);
    std::fs::create_dir_all(&snapshot).expect("create profile snapshot dir");
    std::fs::write(
        snapshot.join("paired_user.json"),
        r#"{"user_id":"selftest"}"#,
    )
    .expect("write paired_user.json");

    let config = crate::config::RunnerConfig {
        id: runner_id.clone(),
        name: crate::process::temp_runner_instance_name(&runner_id),
        port: 9877,
        kind: qontinui_types::wire::runner_kind::RunnerKind::Temp {
            id: runner_id.clone(),
        },
        protected: true,
        server_mode: false,
        restate_ingress_port: None,
        restate_admin_port: None,
        restate_service_port: None,
        external_restate_admin_url: None,
        external_restate_ingress_url: None,
        extra_env: Default::default(),
        fresh_device_identity: false,
    };
    let mut cmd = tokio::process::Command::new("cargo");
    crate::process::manager::apply_non_primary_instance_env_with(
        &mut cmd, &dirs, &config, 9876, None,
    )
    .expect("env block must apply");
    let env = |key: &str| -> Option<std::path::PathBuf> {
        cmd.as_std()
            .get_envs()
            .find(|(k, _)| *k == std::ffi::OsStr::new(key))
            .and_then(|(_, v)| v)
            .map(std::path::PathBuf::from)
    };
    let child_secure = env("QONTINUI_SECURE_STORAGE_DIR").expect("secure dir exported");
    let child_root = env("QONTINUI_INSTANCE_ROOT").expect("instance root exported");

    super::apply_paired_state_for_spawn(
        &dirs,
        crate::process::instance_root::DeviceIdentity::Harness,
        Some(unique),
        &runner_id,
    )
    .expect("must succeed");

    assert!(
        child_secure.join("paired_user.json").is_file(),
        "the pairing must land in the dir the child reads as QONTINUI_SECURE_STORAGE_DIR \
         ({child_secure:?})"
    );
    assert!(
        crate::process::instance_root::is_inside_root(&child_secure, &child_root),
        "the child's secure dir {child_secure:?} must lie inside its root {child_root:?}"
    );
}

// -------------------------------------------------------------------
// S-4 — spawn-test with no `paired_profile_id` snapshots the PRIMARY.
// -------------------------------------------------------------------

/// The route's paired-state decision with no `paired_profile_id`: the
/// primary's live `paired_user.json` + `auth_tokens.enc` are copied into
/// the spawned runner's instance dir, and the named-profile root is not
/// consulted at all. Every root is injected, as `apply_paired_profile`'s
/// tests do.
#[test]
fn no_paired_profile_id_applies_the_primary_snapshot() {
    let profiles = tempfile::tempdir().unwrap();
    let primary = tempfile::tempdir().unwrap();
    let dest_root = tempfile::tempdir().unwrap();
    let dest = dest_root.path().join("instances").join("test-abc");
    std::fs::write(
        primary.path().join("paired_user.json"),
        r#"{"user_id":"operator"}"#,
    )
    .unwrap();
    std::fs::write(primary.path().join("auth_tokens.enc"), b"\x09\x08").unwrap();
    // A profile the route must NOT pick up when no id is given.
    let decoy = profiles.path().join("decoy");
    std::fs::create_dir_all(&decoy).unwrap();
    std::fs::write(decoy.join("paired_user.json"), r#"{"user_id":"decoy"}"#).unwrap();

    let report =
        super::apply_spawn_paired_state(None, profiles.path(), Some(primary.path()), &dest)
            .expect("primary snapshot must succeed");

    assert_eq!(report["source"], "primary_snapshot");
    assert_eq!(report["status"], "paired");
    assert_eq!(
        report["applied"],
        serde_json::json!(["paired_user.json", "auth_tokens.enc"])
    );
    assert!(
        std::fs::read_to_string(dest.join("paired_user.json"))
            .unwrap()
            .contains("operator"),
        "the PRIMARY's pairing must land in the instance dir, not a profile's"
    );
    assert_eq!(
        std::fs::read(dest.join("auth_tokens.enc")).unwrap(),
        b"\x09\x08"
    );
}

/// An unpaired primary is not an error: the snapshot copies nothing — not
/// even a lone token cache with no pairing beside it — says so, and the
/// spawn proceeds.
#[test]
fn unpaired_primary_snapshot_reports_primary_unpaired() {
    let profiles = tempfile::tempdir().unwrap();
    let primary = tempfile::tempdir().unwrap();
    let dest = tempfile::tempdir().unwrap();
    std::fs::write(primary.path().join("auth_tokens.enc"), b"\x01").unwrap();

    let report =
        super::apply_spawn_paired_state(None, profiles.path(), Some(primary.path()), dest.path())
            .expect("an unpaired primary must not fail the spawn");
    assert_eq!(report["status"], "primary_unpaired");
    assert_eq!(report["applied"], serde_json::json!([]));
    assert!(!dest.path().join("paired_user.json").exists());
    assert!(!dest.path().join("auth_tokens.enc").exists());

    let report = super::apply_spawn_paired_state(None, profiles.path(), None, dest.path())
        .expect("an unresolvable primary dir must not fail the spawn");
    assert_eq!(report["status"], "primary_dir_unresolved");
}

/// With a `paired_profile_id` the named snapshot still wins and a missing
/// one is still a 400 — the primary is never a silent fallback for it.
#[test]
fn paired_profile_id_still_selects_the_profile_not_the_primary() {
    let profiles = tempfile::tempdir().unwrap();
    let primary = tempfile::tempdir().unwrap();
    let dest = tempfile::tempdir().unwrap();
    std::fs::write(
        primary.path().join("paired_user.json"),
        r#"{"user_id":"operator"}"#,
    )
    .unwrap();
    let snap = profiles.path().join("ci");
    std::fs::create_dir_all(&snap).unwrap();
    std::fs::write(snap.join("paired_user.json"), r#"{"user_id":"ci"}"#).unwrap();

    let report = super::apply_spawn_paired_state(
        Some("ci"),
        profiles.path(),
        Some(primary.path()),
        dest.path(),
    )
    .unwrap();
    assert_eq!(report["source"], "paired_profile");
    assert_eq!(report["paired_profile_id"], "ci");
    assert!(
        std::fs::read_to_string(dest.path().join("paired_user.json"))
            .unwrap()
            .contains("\"ci\"")
    );

    let (status, body) = super::apply_spawn_paired_state(
        Some("missing"),
        profiles.path(),
        Some(primary.path()),
        dest.path(),
    )
    .expect_err("a missing profile must not fall back to the primary");
    assert_eq!(status, axum::http::StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "profile_not_found");
}

#[test]
fn coord_credential_is_relayed_or_typed_unknown() {
    let body = serde_json::json!({
        "data": {"coordCredential": {"posture": "live", "state": "live", "canAnswer": true}}
    });
    let got = super::coord_credential_from_health(Some(&body), "unused");
    assert_eq!(got["posture"], "live");
    assert_eq!(got["canAnswer"], true);

    let old = serde_json::json!({"data": {"gitSha": "abc"}});
    let got = super::coord_credential_from_health(Some(&old), "no block");
    assert_eq!(got["posture"], "unknown");
    assert_eq!(got["state"], "unknown");
    assert_eq!(got["reason"], "no block");

    let got = super::coord_credential_from_health(None, "not read");
    assert_eq!(got["posture"], "unknown");
    assert_eq!(got["reason"], "not read");
}

// -------------------------------------------------------------------
// Response field shape — `git_ref` request + provenance fields.
//
// The spawn-test response surfaces a fixed set of provenance fields
// for git_ref builds. These tests pin the wire shape so the agent-
// facing contract is enforced at PR time, not at first-use runtime.
// -------------------------------------------------------------------

#[test]
fn spawn_test_request_git_ref_defaults_none() {
    // Default callers (no git_ref set) must get None so the handler's
    // branch that requires rebuild:true is skipped.
    let req: super::SpawnTestRequest =
        serde_json::from_str("{}").expect("deserialize empty SpawnTestRequest");
    assert!(req.git_ref.is_none(), "git_ref default must be None");
}

#[test]
fn spawn_test_request_git_ref_round_trips() {
    // Verbatim round-trip — the supervisor never normalizes / lowercases
    // the ref; whatever the caller sends is what `prepare_worktree`
    // hands to `git`.
    let req: super::SpawnTestRequest =
        serde_json::from_str(r#"{"git_ref":"origin/main","rebuild":true}"#)
            .expect("deserialize SpawnTestRequest with git_ref");
    assert_eq!(req.git_ref.as_deref(), Some("origin/main"));
    assert!(req.rebuild);
}

/// The 12-char short SHA is a pure-presentational helper: the supervisor
/// keeps the full 40-char `git rev-parse HEAD` value in
/// `git_ref_resolved_sha` and exposes `git_ref_resolved_sha_short` as
/// the first 12 characters. This test pins both halves of that
/// contract so a future "shorten differently" refactor (8-char, last-N,
/// etc.) doesn't silently drift away from what callers compare with
/// `git rev-parse origin/main | head -c 12`.
#[test]
fn git_ref_resolved_sha_short_is_first_twelve_chars() {
    // Real SHA shape: 40 hex chars. The Vec<char>→String roundtrip
    // mirrors what runs inside the handler.
    let full = "0156c6775b18deadbeef0123456789abcdef0011";
    let short: String = full.chars().take(12).collect();
    assert_eq!(short.len(), 12, "short SHA must always be 12 chars");
    assert_eq!(short, "0156c6775b18");
    assert!(
        full.starts_with(&short),
        "short SHA must be a prefix of the full SHA"
    );
}

/// Boundary: shorter-than-12-char input (truncated/odd-shaped SHA from a
/// minimal/fixture repo) must not panic — `take(12)` clamps to len.
/// The handler's `chars().take(12).collect::<String>()` is panic-free,
/// but pinning that here means a future refactor to `[..12]` slicing
/// (which WOULD panic on shorter inputs) gets caught.
#[test]
fn git_ref_resolved_sha_short_handles_underlength_input() {
    let full = "abc123"; // 6 chars — shorter than 12
    let short: String = full.chars().take(12).collect();
    assert_eq!(short, "abc123");
    assert!(short.len() <= 12);
}

// -------------------------------------------------------------------
// Track 2 (UI-Bridge preview-verification) — work-unit ↔ preview binding.
//
// Pins: (1) the new `unit_id`/`attempt_id` passthrough fields default to
// None and round-trip verbatim; (2) the `git_ref requires rebuild:true`
// provenance guard still fires (and only when git_ref is set); (3) the
// `GET /runners/by-unit/{unit_id}` handler resolves bound previews and
// returns `[]` (not 404) for an unknown unit.
// -------------------------------------------------------------------

#[test]
fn spawn_test_request_unit_attempt_default_none() {
    let req: super::SpawnTestRequest =
        serde_json::from_str("{}").expect("deserialize empty SpawnTestRequest");
    assert!(req.unit_id.is_none(), "unit_id default must be None");
    assert!(req.attempt_id.is_none(), "attempt_id default must be None");
}

#[test]
fn spawn_test_request_unit_attempt_round_trip() {
    let req: super::SpawnTestRequest = serde_json::from_str(
        r#"{"rebuild":true,"git_ref":"feat/x","unit_id":"u1","attempt_id":"a1"}"#,
    )
    .expect("deserialize SpawnTestRequest with unit/attempt");
    assert_eq!(req.unit_id.as_deref(), Some("u1"));
    assert_eq!(req.attempt_id.as_deref(), Some("a1"));
    // unit_id present without attempt_id is a valid shape (attempt unknown).
    let req2: super::SpawnTestRequest =
        serde_json::from_str(r#"{"unit_id":"u1"}"#).expect("deserialize unit-only");
    assert_eq!(req2.unit_id.as_deref(), Some("u1"));
    assert!(req2.attempt_id.is_none());
}

#[test]
fn git_ref_rebuild_guard_rejects_ref_without_rebuild() {
    // The no-silent-fallback provenance guard: git_ref + rebuild:false → 400.
    let err = super::provenance_rebuild_guard(Some("feat/x"), None, false, false)
        .expect_err("git_ref without rebuild must be rejected");
    let status = axum::response::IntoResponse::into_response(err).status();
    assert_eq!(status, axum::http::StatusCode::BAD_REQUEST);
}

#[test]
fn git_ref_rebuild_guard_allows_ref_with_rebuild() {
    assert!(super::provenance_rebuild_guard(Some("feat/x"), None, false, true).is_ok());
}

// -------------------------------------------------------------------
// Phase 1 — generalized provenance guard + alias detector.
// -------------------------------------------------------------------

/// Full matrix for `provenance_rebuild_guard`:
/// {none, git_ref, worktree_path, both} × {rebuild false, true}.
#[test]
fn provenance_rebuild_guard_matrix() {
    use super::provenance_rebuild_guard as g;
    use crate::error::SupervisorError;
    // none → always ok regardless of rebuild.
    assert!(g(None, None, false, false).is_ok());
    assert!(g(None, None, false, true).is_ok());

    // git_ref alone → requires rebuild:true.
    let err = g(Some("feat/x"), None, false, false).expect_err("git_ref without rebuild must 400");
    assert_eq!(
        axum::response::IntoResponse::into_response(err).status(),
        axum::http::StatusCode::BAD_REQUEST
    );
    assert!(g(Some("feat/x"), None, false, true).is_ok());

    // worktree_path alone → requires rebuild:true (named in the message).
    let err =
        g(None, Some("D:/wt"), false, false).expect_err("worktree_path without rebuild must 400");
    match &err {
        SupervisorError::Validation(m) => {
            assert!(m.contains("worktree_path requires rebuild:true"), "got {m}");
        }
        other => panic!("expected Validation, got {other:?}"),
    }
    assert!(g(None, Some("D:/wt"), false, true).is_ok());

    // from_working_tree alone → requires rebuild:true (named in the
    // message). Silently ignoring it would hand back a live-tree exe while
    // the caller believed they opted in — the same lie class as git_ref.
    let err = g(None, None, true, false).expect_err("from_working_tree without rebuild must 400");
    match &err {
        SupervisorError::Validation(m) => {
            assert!(
                m.contains("from_working_tree requires rebuild:true"),
                "got {m}"
            );
        }
        other => panic!("expected Validation, got {other:?}"),
    }
    assert!(g(None, None, true, true).is_ok());

    // Any two selectors → provenance_conflict naming BOTH (even with
    // rebuild:true, and regardless of rebuild).
    for (gr, wp, fwt) in [
        (Some("feat/x"), Some("D:/wt"), false),
        (Some("feat/x"), None, true),
        (None, Some("D:/wt"), true),
    ] {
        for rebuild in [true, false] {
            let err =
                g(gr, wp, fwt, rebuild).expect_err("two selectors must 400 regardless of rebuild");
            match &err {
                SupervisorError::Validation(m) => {
                    assert!(m.contains("provenance_conflict"), "got {m}")
                }
                other => panic!("expected Validation, got {other:?}"),
            }
        }
    }
    // All three at once is still a single, fully-named conflict.
    let err = g(Some("feat/x"), Some("D:/wt"), true, true).expect_err("three selectors must 400");
    let msg = err.to_string();
    for sel in ["git_ref", "worktree_path", "from_working_tree"] {
        assert!(msg.contains(sel), "conflict must name {sel}; got {msg}");
    }
}

// -------------------------------------------------------------------
// THE DEFAULT FLIP — spawn-test builds origin/main, not the shared
// working checkout. This is the regression guard for the defect where a
// `{rebuild:true}` spawn silently compiled whatever branch a peer had
// parked the shared checkout on (72 commits behind origin/main), making a
// landed fix read as a regression.
// -------------------------------------------------------------------

#[test]
fn default_spawn_build_source_is_origin_main_not_the_shared_checkout() {
    use super::{resolve_spawn_build_source as r, SpawnBuildSource};
    assert_eq!(
        r(None, None, false, true),
        SpawnBuildSource::DefaultOriginMain,
        "a plain {{rebuild:true}} spawn MUST build origin/main, never the shared checkout"
    );
    assert_eq!(
        r(None, None, false, true).managed_ref(),
        Some(crate::git_provenance::ORIGIN_MAIN_REF),
        "the default must materialize a worktree at the canonical main ref"
    );
}

#[test]
fn resolve_spawn_build_source_matrix() {
    use super::{resolve_spawn_build_source as r, SpawnBuildSource};
    // Explicit selectors win and are reported verbatim.
    assert_eq!(
        r(Some("feat/x"), None, false, true),
        SpawnBuildSource::ExplicitRef("feat/x".into())
    );
    assert_eq!(
        r(None, Some("D:/wt"), false, true),
        SpawnBuildSource::WorktreePath("D:/wt".into())
    );
    // The shared checkout is reachable ONLY by explicit opt-in...
    assert_eq!(r(None, None, true, true), SpawnBuildSource::LiveTree);
    // ...or when no build happens at all (the exe comes from a slot/LKG),
    // where materializing an origin/main worktree would be pure waste.
    assert_eq!(r(None, None, false, false), SpawnBuildSource::LiveTree);

    // Labels are the response `source` vocabulary.
    assert_eq!(r(None, None, false, true).label(), "origin_main");
    assert_eq!(r(Some("feat/x"), None, false, true).label(), "worktree");
    assert_eq!(r(None, Some("D:/wt"), false, true).label(), "worktree_path");
    assert_eq!(r(None, None, true, true).label(), "live_tree");

    // Only the managed-worktree variants get a ref to prepare.
    assert_eq!(
        r(Some("feat/x"), None, false, true).managed_ref(),
        Some("feat/x")
    );
    assert_eq!(r(None, Some("D:/wt"), false, true).managed_ref(), None);
    assert_eq!(r(None, None, true, true).managed_ref(), None);
}

/// Provenance classification is graded by WHAT WAS COMPILED, not by how the
/// caller spelled the request: an explicit `git_ref: "origin/main"` yields
/// the same vouched `OriginMain` class as the default, because the binary
/// genuinely is merged truth. Vouched ⇒ LKG-promotable, which is the deep
/// fix for an LKG that used to be advanced by whatever branch the shared
/// checkout was parked on.
#[test]
fn build_source_kind_grades_by_compiled_tree_not_request_spelling() {
    use super::SpawnBuildSource;
    use crate::build_monitor::BuildSourceKind;
    use crate::process::manager::BuildSource;

    let sha = "a".repeat(40);

    let default_kind = SpawnBuildSource::DefaultOriginMain.build_source_kind(Some(&sha));
    assert!(matches!(default_kind, BuildSourceKind::OriginMain { .. }));
    assert!(default_kind.build_source().is_vouched());

    let explicit_main =
        SpawnBuildSource::ExplicitRef("origin/main".into()).build_source_kind(Some(&sha));
    assert!(matches!(explicit_main, BuildSourceKind::OriginMain { .. }));

    // A non-canonical ref is a foreign tree: Override, NOT LKG-promotable.
    let feature = SpawnBuildSource::ExplicitRef("feat/x".into()).build_source_kind(Some(&sha));
    assert_eq!(feature.build_source(), BuildSource::Override);
    assert!(!feature.build_source().is_vouched());

    // A LOCAL `main` is deliberately NOT canonical — it can lag or carry
    // unpushed commits, so vouching for it would re-open the hole.
    let local_main = SpawnBuildSource::ExplicitRef("main".into()).build_source_kind(Some(&sha));
    assert_eq!(local_main.build_source(), BuildSource::Override);

    // Caller-owned checkout is always foreign.
    assert_eq!(
        SpawnBuildSource::WorktreePath("D:/wt".into())
            .build_source_kind(Some(&sha))
            .build_source(),
        BuildSource::Override
    );

    // Explicit opt-in to the shared checkout stays LiveTree.
    assert_eq!(
        SpawnBuildSource::LiveTree
            .build_source_kind(None)
            .build_source(),
        BuildSource::LiveTree
    );

    // Canonical-main WITHOUT a resolved sha must not claim merged-truth
    // provenance it never observed.
    assert_eq!(
        SpawnBuildSource::DefaultOriginMain
            .build_source_kind(None)
            .build_source(),
        BuildSource::Override,
        "no resolved sha ⇒ cannot vouch"
    );
}

/// The same contract on `POST /runners/{id}/restart`. This is the whole of
/// the 2026-09-09 defect: the wire default decides the PRIMARY's build
/// source, and it used to be hardcoded `true` at the call site where no
/// body could reach it. A body that omits the flag must get origin/main.
///
/// Asserted on the deserialized request rather than on the literal at the
/// call site deliberately — the bug was a false premise ("this route only
/// serves named/temp runners"), so pinning the spelling would not have
/// caught it. Plan
/// `2026-09-13-supervisor-per-runner-restart-hardcodes-from-working-tree`.
#[test]
fn restart_runner_request_defaults_from_working_tree_to_false() {
    let omitted: super::RestartRunnerRequest =
        serde_json::from_str(r#"{"rebuild":true}"#).expect("deserialize");
    assert!(
        !omitted.from_working_tree,
        "a primary rebuild that does not ask for the working tree must get origin/main"
    );
}

/// The escape hatch stays reachable: an operator who deliberately wants the
/// primary to run uncommitted local changes can still say so.
#[test]
fn restart_runner_request_honours_explicit_from_working_tree() {
    let opted: super::RestartRunnerRequest =
        serde_json::from_str(r#"{"rebuild":true,"from_working_tree":true}"#).expect("deserialize");
    assert!(opted.from_working_tree);
}

/// `handoff` on the per-runner restart (plan
/// `2026-10-21-graceful-runner-restart-detaches-holder-panes-instead-of-killing-them`,
/// D7): omitted means today's kill-every-pane restart; `true` selects the
/// handoff intent. Same on `rebuild-and-restart`, whose body is lenient.
#[test]
fn restart_runner_request_handoff_defaults_off_and_selects_the_intent() {
    let omitted: super::RestartRunnerRequest =
        serde_json::from_str(r#"{"rebuild":false}"#).expect("deserialize");
    assert!(!omitted.handoff);
    assert_eq!(
        omitted.close_intent(),
        crate::process::manager::CloseIntent::Kill
    );

    let opted: super::RestartRunnerRequest =
        serde_json::from_str(r#"{"handoff":true,"force":false}"#).expect("deserialize");
    assert_eq!(
        opted.close_intent(),
        crate::process::manager::CloseIntent::HandoffHolders
    );
    assert!(!opted.force, "handoff must not imply force");

    // The route keeps `deny_unknown_fields`: a misspelled handoff is a 422,
    // never a silent kill-every-pane restart.
    assert!(serde_json::from_str::<super::RestartRunnerRequest>(r#"{"hand_off":true}"#).is_err());

    let rr: super::RebuildAndRestartRequest =
        serde_json::from_str(r#"{"handoff":true}"#).expect("deserialize");
    assert_eq!(
        rr.close_intent(),
        crate::process::manager::CloseIntent::HandoffHolders
    );
    assert_eq!(
        super::RebuildAndRestartRequest::default().close_intent(),
        crate::process::manager::CloseIntent::Kill
    );
}

/// `from_working_tree` must round-trip through serde and default to
/// `false` — a body that omits it gets the safe origin/main default.
#[test]
fn from_working_tree_defaults_false_and_deserializes() {
    let omitted: super::SpawnTestRequest =
        serde_json::from_str(r#"{"rebuild":true}"#).expect("deserialize");
    assert!(
        !omitted.from_working_tree,
        "omitting the flag must NOT opt into the shared checkout"
    );
    let opted: super::SpawnTestRequest =
        serde_json::from_str(r#"{"rebuild":true,"from_working_tree":true}"#).expect("deserialize");
    assert!(opted.from_working_tree);
}

#[test]
fn reject_known_provenance_aliases_flags_each_alias() {
    use super::reject_known_provenance_aliases as r;
    for (alias, correct) in [
        ("branch", "git_ref"),
        ("ref", "git_ref"),
        ("worktree", "worktree_path"),
    ] {
        let body = serde_json::json!({ alias: "value", "rebuild": true });
        let err = r(&body).expect_err("alias must be rejected");
        let s = err.to_string();
        assert!(
            s.contains(alias) && s.contains(correct),
            "alias `{alias}` 400 must name both the alias and the correct field `{correct}`; got: {s}"
        );
        assert_eq!(
            axum::response::IntoResponse::into_response(err).status(),
            axum::http::StatusCode::BAD_REQUEST
        );
    }
}

#[test]
fn reject_known_provenance_aliases_allows_real_fields() {
    use super::reject_known_provenance_aliases as r;
    // The real fields must pass the alias check.
    assert!(r(&serde_json::json!({"git_ref": "origin/main", "rebuild": true})).is_ok());
    assert!(r(&serde_json::json!({"worktree_path": "D:/wt", "rebuild": true})).is_ok());
    assert!(r(&serde_json::json!({})).is_ok());
    // A non-object body short-circuits ok (typed deserialize handles it).
    assert!(r(&serde_json::json!("not-an-object")).is_ok());
}

// -------------------------------------------------------------------
// S3 — `/build/{id}/status` must report the build's ACTUAL source root,
// not the supervisor's live `project_dir`.
// -------------------------------------------------------------------

#[test]
fn resolve_spawn_source_live_tree_when_no_selector() {
    let project_dir = std::path::Path::new("D:/ws/qontinui-runner/src-tauri");
    let (source, root) =
        super::resolve_spawn_source(project_dir, &super::SpawnBuildSource::LiveTree);
    assert_eq!(source, "live_tree");
    assert_eq!(root, project_dir);
}

#[test]
fn resolve_spawn_source_git_ref_reports_spawn_container_not_project_dir() {
    // The misleading-field regression: a git_ref build previously reported
    // `project_dir`, making a worktree-spawned build look like it came from
    // the live tree. It must report its own `.spawn-<ref>` container.
    //
    // `derive_workspace_root` probes the FS for the
    // `qontinui-runner/` + `qontinui-schemas/` sibling pair, so the fixture
    // is a real workspace-shaped tempdir.
    let tmp = TempDir::new().expect("tempdir");
    let ws = tmp.path();
    std::fs::create_dir_all(ws.join("qontinui-runner").join("src-tauri")).expect("mkdir runner");
    std::fs::create_dir_all(ws.join("qontinui-schemas")).expect("mkdir schemas");
    let project_dir = ws.join("qontinui-runner").join("src-tauri");

    let (source, root) = super::resolve_spawn_source(
        &project_dir,
        &super::SpawnBuildSource::ExplicitRef("origin/main".into()),
    );

    assert_eq!(
        source, "worktree",
        "must reuse the existing source vocabulary"
    );
    let root_s = root.to_string_lossy().replace('\\', "/");
    assert!(
        root_s.contains("/.spawn-"),
        "a git_ref build must report its .spawn-<ref> container; got: {root_s}"
    );
    assert!(
        root_s.ends_with("qontinui-runner/src-tauri"),
        "the reported root must be the cargo source root inside the container; got: {root_s}"
    );
    assert_ne!(
        root, project_dir,
        "must NOT report the supervisor's live project_dir"
    );

    // And it must agree byte-for-byte with the path prepare_worktree
    // materializes (same helper, single source of truth).
    let expected = crate::spawn_worktree::runner_worktree_path_for_ref(&project_dir, "origin/main")
        .expect("derive container")
        .join("src-tauri");
    assert_eq!(root, expected);
}

#[test]
fn resolve_spawn_source_git_ref_degrades_to_project_dir_on_malformed_layout() {
    // A workspace root that can't be derived must not fail the spawn — the
    // build itself surfaces the real error. Degrade to project_dir.
    let tmp = TempDir::new().expect("tempdir");
    let project_dir = crate::spawn_worktree::beyond_walk_cap(tmp.path()).join("not-a-workspace");
    let (source, root) = super::resolve_spawn_source(
        &project_dir,
        &super::SpawnBuildSource::ExplicitRef("origin/main".into()),
    );
    assert_eq!(source, "worktree");
    assert_eq!(root, project_dir);
}

#[test]
fn resolve_spawn_source_worktree_path_reports_caller_checkout() {
    let project_dir = std::path::Path::new("D:/ws/qontinui-runner/src-tauri");
    let (source, root) = super::resolve_spawn_source(
        project_dir,
        &super::SpawnBuildSource::WorktreePath("D:/ws/.spawn-pr370/qontinui-runner".into()),
    );
    assert_eq!(source, "worktree_path");
    assert_eq!(
        root,
        std::path::Path::new("D:/ws/.spawn-pr370/qontinui-runner/src-tauri")
    );
    assert_ne!(root, project_dir);
}

// -------------------------------------------------------------------
// Phase 2/3 — new request-field wire shapes.
// -------------------------------------------------------------------

#[test]
fn spawn_test_request_worktree_path_defaults_none() {
    let req: super::SpawnTestRequest =
        serde_json::from_str("{}").expect("deserialize empty SpawnTestRequest");
    assert!(
        req.worktree_path.is_none(),
        "worktree_path default must be None"
    );
}

#[test]
fn spawn_test_request_worktree_path_round_trips() {
    let req: super::SpawnTestRequest =
        serde_json::from_str(r#"{"worktree_path":"D:/qontinui-root/.spawn-pr370","rebuild":true}"#)
            .expect("deserialize SpawnTestRequest with worktree_path");
    assert_eq!(
        req.worktree_path.as_deref(),
        Some("D:/qontinui-root/.spawn-pr370")
    );
    assert!(req.rebuild);
}

#[test]
fn spawn_test_request_frontend_only_defaults_false() {
    let req: super::SpawnTestRequest =
        serde_json::from_str("{}").expect("deserialize empty SpawnTestRequest");
    assert!(!req.frontend_only, "frontend_only default must be false");
}

#[test]
fn spawn_test_request_frontend_only_round_trips() {
    let req: super::SpawnTestRequest =
        serde_json::from_str(r#"{"worktree_path":"D:/wt","frontend_only":true,"rebuild":true}"#)
            .expect("deserialize SpawnTestRequest with frontend_only");
    assert!(req.frontend_only);
}

#[test]
fn git_ref_rebuild_guard_allows_no_ref() {
    // No selector: guard is a no-op regardless of rebuild.
    assert!(super::provenance_rebuild_guard(None, None, false, false).is_ok());
    assert!(super::provenance_rebuild_guard(None, None, false, true).is_ok());
}

/// Helper: insert a runner with an optional preview binding into a state's
/// registry, mirroring the spawn-test path (config + binding on the
/// ManagedRunner). Returns the runner id.
async fn insert_runner_with_binding(
    state: &crate::state::SharedState,
    port: u16,
    binding: Option<crate::state::PreviewBinding>,
) -> String {
    let id = format!("test-{}", port);
    let mut config = crate::config::RunnerConfig::test_primary();
    config.id = id.clone();
    config.name = id.clone();
    config.port = port;
    config.kind = super::RunnerKind::Temp { id: id.clone() };
    let managed = std::sync::Arc::new(crate::state::ManagedRunner::new_with_log_dir(
        config, false, None,
    ));
    if let Some(b) = binding {
        *managed.preview_binding.write().await = Some(b);
    }
    state.runners.write().await.insert(id.clone(), managed);
    id
}

/// Like [`make_state`] but rooted at `root`, so `project_dir`
/// (`<root>/src-tauri`) has a real repo at `<root>` for the git-provenance
/// probes to run against.
fn make_state_at(root: &std::path::Path) -> crate::state::SharedState {
    use crate::config::{BuildPoolConfig, RunnerConfig, SupervisorConfig};
    let config = SupervisorConfig {
        primary_build_profile: Default::default(),
        project_dir: root.join("src-tauri"),
        watchdog_enabled_at_start: false,
        auto_start: false,
        auto_debug: false,
        log_file: None,
        log_dir: None,
        port: 9875,
        dev_logs_dir: root.join(".dev-logs"),
        cli_args: vec![],
        expo_dir: None,
        expo_port: 19000,
        runners: vec![RunnerConfig::test_primary()],
        build_pool: BuildPoolConfig::fixed(1),
        no_prewarm: true,
        no_webview: true,
        temp_runner_display: None,
        ambient_target_dir: crate::config::AmbientTargetDir::Ignore,
        ambient_coord: crate::config::AmbientCoord::Ignore,
        ambient_user_dirs: crate::config::AmbientUserDirs::Ignore,
    };
    std::sync::Arc::new(crate::state::SupervisorState::new(config))
}

/// Run `git <args>` in `cwd`, asserting success.
fn git_in(cwd: &std::path::Path, args: &[&str]) {
    let out = std::process::Command::new("git")
        .args(args)
        .current_dir(cwd)
        .output()
        .expect("spawn git");
    assert!(out.status.success(), "git {args:?} failed in {cwd:?}");
}

/// Commit `name` on the current branch, returning the new HEAD sha.
fn commit_file(dir: &std::path::Path, name: &str) -> String {
    std::fs::write(dir.join(name), name).expect("write file");
    git_in(dir, &["add", "-A"]);
    git_in(dir, &["commit", "-q", "-m", name]);
    let out = std::process::Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(dir)
        .output()
        .expect("spawn git");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// Seed `state.build_pool.last_known_good` with an LKG carrying `sha`.
async fn seed_lkg(state: &crate::state::SharedState, sha: Option<String>) {
    *state.build_pool.last_known_good.write().await = Some(crate::state::LkgInfo {
        built_at: chrono::Utc::now(),
        source_slot: 0,
        exe_size: 1234,
        sha,
        source: crate::process::manager::BuildSource::LiveTree,
        profile: crate::build_profile::RunnerBuildProfile::Dev,
    });
}

/// Item 8 — the motivating trap: the checkout `spawn-test {rebuild:true}`
/// would compile sits BEHIND the LKG, so the response must warn with the
/// LKG sha and a behind-count instead of silently building stale code.
#[tokio::test]
async fn build_older_than_lkg_warns_with_behind_count() {
    let tmp = tempfile::TempDir::new().unwrap();
    let root = tmp.path();
    std::fs::create_dir_all(root.join("src-tauri")).unwrap();
    git_in(root, &["init", "-q", "-b", "main"]);
    git_in(root, &["config", "user.email", "test@example.com"]);
    git_in(root, &["config", "user.name", "test"]);

    // The tree that would be built is two commits behind the LKG's sha.
    let built = commit_file(root, "seed.txt");
    commit_file(root, "a.txt");
    let lkg_sha = commit_file(root, "b.txt");

    let state = make_state_at(root);
    seed_lkg(&state, Some(lkg_sha.clone())).await;

    let out = super::build_older_than_lkg_json(&state, Some(&built), None).await;
    assert_eq!(out["older"], serde_json::json!(true), "got {out}");
    assert_eq!(out["behind_count"], serde_json::json!(2));
    assert_eq!(out["lkg_sha"], serde_json::json!(lkg_sha));
    assert_eq!(out["built_sha"], serde_json::json!(built));
    assert_eq!(out["diverged"], serde_json::json!(false));
    assert!(
        out["message"]
            .as_str()
            .unwrap()
            .contains("build_older_than_lkg"),
        "message must name the signal: {out}"
    );
}

/// A build that already contains the LKG's commit is not older ⇒ no alarm.
#[tokio::test]
async fn build_not_older_than_lkg_is_silent() {
    let tmp = tempfile::TempDir::new().unwrap();
    let root = tmp.path();
    std::fs::create_dir_all(root.join("src-tauri")).unwrap();
    git_in(root, &["init", "-q", "-b", "main"]);
    git_in(root, &["config", "user.email", "test@example.com"]);
    git_in(root, &["config", "user.name", "test"]);

    let lkg_sha = commit_file(root, "seed.txt");
    let built = commit_file(root, "newer.txt");

    let state = make_state_at(root);
    seed_lkg(&state, Some(lkg_sha)).await;

    let out = super::build_older_than_lkg_json(&state, Some(&built), None).await;
    assert_eq!(out["older"], serde_json::json!(false), "got {out}");
    assert!(out.get("behind_count").is_none());
}

/// REGRESSION (iteration-2): the spawn-response vintage compare must run in
/// the tree that was ACTUALLY compiled, not in the canonical checkout.
///
/// Two UNRELATED repos: the canonical checkout (whose HEAD is the LKG sha)
/// and a caller-supplied `worktree_path` override. The override's sha does
/// not exist in the canonical object db at all, so a compare run there is
/// not computable — while the same compare run in the override tree
/// resolves. Threading `built_root` is what makes the difference, and that
/// thread-through is exactly what silently regresses.
#[tokio::test]
async fn build_older_than_lkg_compares_in_the_override_tree_not_the_canonical_checkout() {
    let canonical_tmp = tempfile::TempDir::new().unwrap();
    let canonical = canonical_tmp.path();
    std::fs::create_dir_all(canonical.join("src-tauri")).unwrap();
    git_in(canonical, &["init", "-q", "-b", "main"]);
    git_in(canonical, &["config", "user.email", "test@example.com"]);
    git_in(canonical, &["config", "user.name", "test"]);
    let canonical_head = commit_file(canonical, "canonical.txt");

    // A SEPARATE repo standing in for a caller-owned `worktree_path`. Its
    // history is disjoint from the canonical checkout's.
    let over_tmp = tempfile::TempDir::new().unwrap();
    let over = over_tmp.path();
    std::fs::create_dir_all(over.join("src-tauri")).unwrap();
    git_in(over, &["init", "-q", "-b", "feature"]);
    git_in(over, &["config", "user.email", "test@example.com"]);
    git_in(over, &["config", "user.name", "test"]);
    let over_built = commit_file(over, "seed.txt");
    commit_file(over, "a.txt");
    let over_lkg = commit_file(over, "b.txt");

    let state = make_state_at(canonical);
    seed_lkg(&state, Some(over_lkg.clone())).await;

    // WITH the override root: both shas live in that repo, so the compare
    // resolves and reports the override tree's real two-commit gap.
    let out = super::build_older_than_lkg_json(&state, Some(&over_built), Some(over)).await;
    assert_eq!(
        out["older"],
        serde_json::json!(true),
        "the override tree's own history must be compared: {out}"
    );
    assert_eq!(out["behind_count"], serde_json::json!(2), "got {out}");
    assert_eq!(out["built_sha"], serde_json::json!(over_built));

    // WITHOUT it (the pre-fix behavior) the canonical checkout is probed,
    // where the override's history does not exist. `git rev-parse` echoes a
    // raw 40-hex sha verbatim even for an absent object, so the compare
    // does not even fail loudly — it silently answers "not older". That
    // false negative is precisely what threading `built_root` removes.
    let wrong = super::build_older_than_lkg_json(&state, Some(&over_built), None).await;
    assert_ne!(
        wrong["older"],
        serde_json::json!(true),
        "fixture sanity: the canonical checkout cannot see the override tree's gap, which              is exactly why built_root must be threaded: {wrong}"
    );
    assert_ne!(
        canonical_head, over_built,
        "fixture sanity: the two trees must have different HEADs"
    );
}

/// A managed `.spawn-<ref>` container's provenance compare runs in the RUNNER
/// REPO, which shares the container worktree's object store and refs and
/// outlives it (plan
/// `2026-11-13-spawn-test-opportunistic-prune-deletes-the-container-it-just-built`,
/// D4). These compares run after the spawn has released the container's lock,
/// when a sweep may already have deleted it; run in the deleted tree, the
/// compare failed quietly as `not_computable` and the stale-build warning was
/// dropped.
#[tokio::test]
async fn build_older_than_lkg_compares_a_deleted_managed_container_in_the_runner_repo() {
    let tmp = tempfile::TempDir::new().unwrap();
    let workspace = tmp.path();
    let runner = workspace.join("qontinui-runner");
    std::fs::create_dir_all(runner.join("src-tauri")).unwrap();
    std::fs::create_dir_all(workspace.join("qontinui-schemas")).unwrap();
    git_in(&runner, &["init", "-q", "-b", "main"]);
    git_in(&runner, &["config", "user.email", "test@example.com"]);
    git_in(&runner, &["config", "user.name", "test"]);
    let built = commit_file(&runner, "seed.txt");
    commit_file(&runner, "a.txt");
    let lkg_sha = commit_file(&runner, "b.txt");

    let state = make_state_at(&runner);
    seed_lkg(&state, Some(lkg_sha.clone())).await;
    // The spawn's managed worktree, a linked worktree of the runner repo at
    // the commit it built...
    let built_root = crate::spawn_worktree::runner_worktree_path_for_ref(
        &state.config.project_dir,
        "origin/main",
    )
    .expect("a managed worktree path");
    git_in(
        &runner,
        &[
            "worktree",
            "add",
            "--detach",
            built_root.to_str().expect("a utf-8 path"),
            &built,
        ],
    );
    // ...whose container a sweep then deleted.
    std::fs::remove_dir_all(built_root.parent().expect("its container")).unwrap();

    let out = super::build_older_than_lkg_json(&state, Some(&built), Some(&built_root)).await;
    assert_eq!(
        out["older"],
        serde_json::json!(true),
        "the compare must run in the runner repo, which still holds the deleted tree's history: \
         {out}"
    );
    assert_eq!(out["behind_count"], serde_json::json!(2), "{out}");
    assert_eq!(out["lkg_sha"], serde_json::json!(lkg_sha));
}

/// Best-effort: an LKG with no recorded sha (legacy sidecar / failed git
/// probe) reports a reason, never a false staleness alarm.
#[tokio::test]
async fn build_older_than_lkg_without_lkg_sha_is_not_computable() {
    let tmp = tempfile::TempDir::new().unwrap();
    let state = make_state_at(tmp.path());
    seed_lkg(&state, None).await;

    let out = super::build_older_than_lkg_json(&state, Some("deadbeef"), None).await;
    assert_eq!(out["older"], serde_json::json!(false));
    assert_eq!(out["reason"], serde_json::json!("lkg_sha_unknown"));
}

fn make_state() -> crate::state::SharedState {
    use crate::config::{BuildPoolConfig, RunnerConfig, SupervisorConfig};
    use std::path::PathBuf;
    let config = SupervisorConfig {
        primary_build_profile: Default::default(),
        project_dir: PathBuf::from("/tmp/test/src-tauri"),
        watchdog_enabled_at_start: false,
        auto_start: false,
        auto_debug: false,
        log_file: None,
        log_dir: None,
        port: 9875,
        dev_logs_dir: PathBuf::from("/tmp/.dev-logs"),
        cli_args: vec![],
        expo_dir: None,
        expo_port: 19000,
        runners: vec![RunnerConfig::test_primary()],
        build_pool: BuildPoolConfig::fixed(1),
        no_prewarm: false,
        no_webview: true,
        temp_runner_display: None,
        ambient_target_dir: crate::config::AmbientTargetDir::Ignore,
        ambient_coord: crate::config::AmbientCoord::Ignore,
        ambient_user_dirs: crate::config::AmbientUserDirs::Ignore,
    };
    std::sync::Arc::new(crate::state::SupervisorState::new(config))
}

#[tokio::test]
async fn runners_by_unit_resolves_bound_previews() {
    use axum::extract::{Path, State};
    let state = make_state();
    // u1 has two attempts' previews on distinct ports; u2 has one.
    insert_runner_with_binding(
        &state,
        9877,
        Some(crate::state::PreviewBinding {
            unit_id: "u1".into(),
            attempt_id: Some("a1".into()),
            git_sha: Some("0156c6775b18".into()),
        }),
    )
    .await;
    insert_runner_with_binding(
        &state,
        9878,
        Some(crate::state::PreviewBinding {
            unit_id: "u1".into(),
            attempt_id: Some("a2".into()),
            git_sha: None,
        }),
    )
    .await;
    insert_runner_with_binding(
        &state,
        9879,
        Some(crate::state::PreviewBinding {
            unit_id: "u2".into(),
            attempt_id: None,
            git_sha: None,
        }),
    )
    .await;
    // An unbound runner must never appear in any unit's handle list.
    insert_runner_with_binding(&state, 9880, None).await;

    let resp = super::runners_by_unit(State(state.clone()), Path("u1".to_string()))
        .await
        .expect("by-unit must succeed");
    let arr = resp.0.as_array().expect("array body").clone();
    assert_eq!(arr.len(), 2, "u1 has exactly two bound previews");
    let ports: std::collections::HashSet<u64> =
        arr.iter().map(|h| h["port"].as_u64().unwrap()).collect();
    assert_eq!(
        ports,
        std::collections::HashSet::from([9877, 9878]),
        "only u1's ports, not u2's or the unbound runner's"
    );
    // Handle shape: runner_id, port, ui_bridge_url, git_sha, attempt_id.
    let a1 = arr
        .iter()
        .find(|h| h["attempt_id"] == "a1")
        .expect("a1 present");
    assert_eq!(a1["port"], 9877);
    assert_eq!(a1["ui_bridge_url"], "http://127.0.0.1:9877/ui-bridge");
    assert_eq!(a1["git_sha"], "0156c6775b18");
    assert_eq!(a1["runner_id"], "test-9877");
    let a2 = arr
        .iter()
        .find(|h| h["attempt_id"] == "a2")
        .expect("a2 present");
    assert!(a2["git_sha"].is_null(), "a2 sha not yet probed → null");
}

#[tokio::test]
async fn runners_by_unit_unknown_unit_returns_empty_not_404() {
    use axum::extract::{Path, State};
    let state = make_state();
    insert_runner_with_binding(
        &state,
        9877,
        Some(crate::state::PreviewBinding {
            unit_id: "u1".into(),
            attempt_id: Some("a1".into()),
            git_sha: None,
        }),
    )
    .await;
    let resp = super::runners_by_unit(State(state.clone()), Path("nope".to_string()))
        .await
        .expect("unknown unit must be 200, not an error/404");
    assert_eq!(
        resp.0.as_array().expect("array body").len(),
        0,
        "unknown unit returns [] (a queryable answer), never 404"
    );
}

// ----- friction-1: per-requester pinning + requester-scoped reaping -----

/// Insert a temp-runner placeholder owned by `requester` (or unowned when
/// `None`). Mirrors the spawn-test registry-insert + requester stamp. The
/// runner is left `running=false` so the reaper treats it as a reapable
/// placeholder (the spawn-test pre-build state).
async fn insert_temp_runner_owned(
    state: &crate::state::SharedState,
    port: u16,
    requester: Option<&str>,
) -> String {
    let id = format!("test-{}", port);
    let mut config = crate::config::RunnerConfig::test_primary();
    config.id = id.clone();
    config.name = id.clone();
    config.port = port;
    config.kind = super::RunnerKind::Temp { id: id.clone() };
    let managed = std::sync::Arc::new(crate::state::ManagedRunner::new_with_log_dir(
        config, false, None,
    ));
    if let Some(r) = requester {
        *managed.requester_id.write().await = Some(r.to_string());
    }
    state.runners.write().await.insert(id.clone(), managed);
    id
}

#[tokio::test]
async fn get_runners_surfaces_requester_id() {
    use axum::extract::State;
    let state = make_state();
    insert_temp_runner_owned(&state, 9877, Some("session-A")).await;
    insert_temp_runner_owned(&state, 9878, None).await;

    let resp = super::list_runners(State(state.clone()))
        .await
        .expect("list must succeed");
    let arr = resp.0.as_array().expect("array body").clone();

    let r_a = arr
        .iter()
        .find(|r| r["port"] == 9877)
        .expect("9877 present");
    assert_eq!(
        r_a["requester_id"], "session-A",
        "owner must be surfaced so a session can pin by id, not port"
    );
    let r_b = arr
        .iter()
        .find(|r| r["port"] == 9878)
        .expect("9878 present");
    assert!(
        r_b["requester_id"].is_null(),
        "an unowned runner reports requester_id: null"
    );
}

// ------------------------------------------------------------------
// S1 — a deaf-but-listening runner must not report healthy.
//
// The wedge that motivated this: the primary alive ~14h with 26178s of
// CPU, holding :9876, accepting TCP connections and answering none of
// them. `RunnerState::liveness` already classified it and the health
// refresher already escalated it (`RUNNER WEDGED`), but `GET /runners`
// rendered neither, so every liveness check on the box read `running`
// and called it healthy.
// ------------------------------------------------------------------

/// Put a runner into the exact wedge shape: the supervisor believes the
/// process is up (`running: true`, a pid), the listener probe says the
/// port is held, and the API probe says nothing answered.
async fn insert_wedged_runner(
    state: &crate::state::SharedState,
    port: u16,
    last_seen: chrono::DateTime<chrono::Utc>,
) -> String {
    let id = format!("wedged-{port}");
    let mut config = crate::config::RunnerConfig::test_primary();
    config.id = id.clone();
    config.name = id.clone();
    config.port = port;
    let managed = std::sync::Arc::new(crate::state::ManagedRunner::new_with_log_dir(
        config, false, None,
    ));
    {
        let mut r = managed.runner.write().await;
        r.running = true;
        r.pid = Some(148320);
        r.last_seen_responding_at = Some(last_seen);
    }
    {
        let mut c = managed.cached_health.write().await;
        c.runner_port_open = true;
        c.runner_responding = false;
    }
    state.runners.write().await.insert(id.clone(), managed);
    id
}

#[tokio::test]
async fn list_runners_reports_a_deaf_but_listening_runner_as_wedged() {
    use axum::extract::State;
    let state = make_state();
    let last_seen = chrono::Utc::now() - chrono::Duration::hours(14);
    let id = insert_wedged_runner(&state, crate::test_ports::unheld_port(), last_seen).await;

    let resp = super::list_runners(State(state.clone()))
        .await
        .expect("list must succeed");
    let arr = resp.0.as_array().expect("array body").clone();
    let row = arr
        .iter()
        .find(|r| r["id"] == id.as_str())
        .expect("the wedged runner is listed");

    assert_eq!(
        row["liveness"]["state"], "wedged",
        "a held port with a silent API is the wedge state, not health: {row}"
    );
    assert_eq!(
        row["liveness"]["unresponsive_since"],
        last_seen.to_rfc3339(),
        "the wedge must carry the T behind \"unresponsive since T\""
    );
    assert_eq!(
        row["running"], true,
        "the supervisor still believes the process is up — `running` alone              is exactly why the wedge was invisible, and it keeps its value"
    );
    assert_eq!(row["api_responding"], false);
    assert_eq!(row["port_open"], true);
    assert_eq!(row["last_seen_responding_at"], last_seen.to_rfc3339());
}

/// The additive contract: every row carries `liveness` as an object with
/// a `state` string, whatever the runner's condition — a consumer never
/// has to branch on the JSON type before reading the verdict, and an
/// un-probed runner says `unknown` rather than going missing.
#[tokio::test]
async fn every_runner_row_carries_a_liveness_object_with_a_state_string() {
    use axum::extract::State;
    let state = make_state(); // already seeds the configured primary
    let wedged_id =
        insert_wedged_runner(&state, crate::test_ports::unheld_port(), chrono::Utc::now()).await;
    let temp_id = insert_temp_runner_owned(&state, 9877, None).await;

    let resp = super::list_runners(State(state.clone()))
        .await
        .expect("list must succeed");
    let arr = resp.0.as_array().expect("array body").clone();
    assert!(
        arr.len() >= 3,
        "the seeded primary plus both inserts are listed: {arr:?}"
    );
    assert!(arr.iter().any(|r| r["id"] == wedged_id.as_str()));

    for row in &arr {
        let state_field = row["liveness"]["state"]
            .as_str()
            .unwrap_or_else(|| panic!("liveness.state must be a string: {row}"));
        assert!(
            matches!(state_field, "responding" | "wedged" | "stopped" | "unknown"),
            "unexpected liveness state {state_field:?}: {row}"
        );
        assert!(
            row["liveness"].get("unresponsive_since").is_some(),
            "unresponsive_since is always present (null when N/A): {row}"
        );
        // The pre-existing fields are untouched by this addition.
        assert!(row.get("running").is_some());
        assert!(row.get("api_responding").is_some());
    }

    let unprobed = arr
        .iter()
        .find(|r| r["id"] == temp_id.as_str())
        .expect("the never-probed temp runner is present");
    assert_eq!(
        unprobed["liveness"]["state"], "unknown",
        "a runner the refresher has not reached is UNKNOWN, never `stopped`"
    );
}

/// The dashboard's runner rows come from `GET /runners`, so the profile the
/// runner reports has to be on this row and not only on `GET /health`'s.
#[tokio::test]
async fn every_runner_row_carries_build_profile_null_until_reported() {
    use axum::extract::State;
    let state = make_state();
    let reporting = insert_temp_runner_owned(&state, 9877, None).await;
    let silent = insert_temp_runner_owned(&state, 9878, None).await;
    // The profile arrives with the refresher's snapshot, as `ui_error` does.
    state
        .cached_runner_health
        .write()
        .await
        .push(crate::health_cache::CachedRunnerHealth {
            id: reporting.clone(),
            name: reporting.clone(),
            port: 9877,
            kind: crate::config::RunnerKind::Temp {
                id: reporting.clone(),
            },
            running: true,
            pid: None,
            api_responding: true,
            ui_error: None,
            recent_crash: None,
            derived_status: Default::default(),
            watchdog: crate::routes::health::WatchdogHealth::unavailable(),
            liveness: crate::state::RunnerLiveness::Responding,
            answered_this_boot: None,
            last_seen_responding_at: None,
            port_open: true,
            spawn_up: false,
            frontend_ready: None,
            frontend_state: None,
            frontend_not_ready_since: None,
            build_profile: Some("release-checked".to_string()),
        });

    let resp = super::list_runners(State(state.clone()))
        .await
        .expect("list must succeed");
    let arr = resp.0.as_array().expect("array body").clone();
    let row = |id: &str| {
        arr.iter()
            .find(|r| r["id"] == id)
            .unwrap_or_else(|| panic!("runner {id} is listed: {arr:?}"))
            .clone()
    };
    assert_eq!(row(&reporting)["build_profile"], "release-checked");
    assert_eq!(
        row(&silent).get("build_profile"),
        Some(&serde_json::Value::Null),
        "an unreported profile is a present null, never absent or `debug`"
    );
}

// ---------------------------------------------------------------------
// Wire shape `GET /builds` owes the Phase 3 verification harness.
//
// `scripts/verify-scoped-cleanup.ps1` is Windows-only and CI is
// `ubuntu-latest`, so the harness can never run on the merge gate — the
// same reason the sibling pins exist in `crate::diagnostics` and
// `crate::process::slot_territory`. This is the pin for the field it reads
// off THIS route.
// ---------------------------------------------------------------------

/// `pool_size` must stay on the `GET /builds` body, as a positive number.
///
/// The harness's `Resolve-PoolSize` reads `$builds.pool_size` and feeds it
/// to `Get-SlotTargetDirs`, which decides how many slot territories get a
/// probe — so this one field bounds what assertion V2-3 ("orphans in the
/// OTHER pool slots are still ALIVE") can even see.
///
/// This field used to be a SOFT dependency: a rename degraded to a
/// hardcoded `$PoolSize = 3`, and the run continued while quietly checking
/// the wrong number of slots. PR #139 deleted that default precisely
/// because the silent-undersize case manufactures a false PASS — which
/// makes the dependency HARD: rename or drop `pool_size` now and every
/// harness run aborts at preflight with "could not establish the build pool
/// size", on a fleet where the Rust suite stays entirely green. Escalating
/// the consumer's failure mode is what makes this pin necessary, not
/// optional.
#[tokio::test]
async fn list_builds_emits_the_pool_size_the_harness_refuses_to_run_without() {
    use axum::extract::{Query, State};
    use axum::response::IntoResponse;
    let state = make_state(); // BuildPoolConfig::fixed(1)

    let resp = super::list_builds(State(state.clone()), Query(Default::default()))
        .await
        .into_response();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("read /builds body");
    let body: serde_json::Value = serde_json::from_slice(&bytes).expect("/builds is JSON");

    let pool_size = body
        .get("pool_size")
        .expect("`pool_size` is a hard dependency of verify-scoped-cleanup.ps1");
    assert!(
        pool_size.is_u64(),
        "the harness casts this with [int]; a string or null is a contract miss: {body}"
    );
    assert_eq!(
        pool_size.as_u64(),
        Some(state.build_pool.slots.len() as u64),
        "pool_size must report the REAL slot count — the harness plants one \
             probe per slot and an undersized value silently narrows V2-3"
    );
    assert!(
        pool_size.as_u64().unwrap_or(0) > 0,
        "the harness treats a non-positive pool_size as an unusable answer \
             and aborts; a live pool is never zero-sized"
    );
}

/// A never-computed drift reading must not serialize as "no drift".
///
/// `origin_main_drift` is `null` both when the LKG is up to date and when
/// nothing has been computed yet — indistinguishable to a reader, which is
/// the confident-looking default `verification-and-evidence` /
/// `unknown-must-not-render-as-a-default` forbids. `origin_main_drift_probe`
/// is what separates them, so it has to be present on a fresh state.
#[tokio::test]
async fn list_builds_reports_an_uncomputed_drift_as_pending_not_as_no_drift() {
    use axum::extract::{Query, State};
    use axum::response::IntoResponse;
    let state = make_state();
    assert!(
        state.origin_drift.read().await.is_none(),
        "a fresh state has no drift reading yet"
    );

    let resp = super::list_builds(State(state.clone()), Query(Default::default()))
        .await
        .into_response();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("read /builds body");
    let body: serde_json::Value = serde_json::from_slice(&bytes).expect("/builds is JSON");

    assert!(
        body["origin_main_drift"].is_null(),
        "nothing computed yet, so there is no drift to report"
    );
    let probe = body
        .get("origin_main_drift_probe")
        .expect("the probe field is what makes `null` readable");
    assert_eq!(
        probe["state"], "pending",
        "never-computed must be distinguishable from up-to-date: {body}"
    );
    assert!(
        probe["computed_at"].is_null() && probe["age_secs"].is_null(),
        "a pending reading has no timestamp to report: {probe}"
    );
}

/// A cached reading computed for a SUPERSEDED LKG sha must say so.
///
/// The drift cache is refreshed on a timer, so the LKG can move between
/// refreshes. Serving the old reading as current would answer a question
/// nobody asked — about a build that is no longer the LKG.
#[tokio::test]
async fn list_builds_marks_a_drift_reading_superseded_when_the_lkg_moved() {
    use axum::extract::{Query, State};
    use axum::response::IntoResponse;
    let state = make_state();

    use crate::build_profile::RunnerBuildProfile;
    let lkg = |sha: &str, profile| crate::state::LkgInfo {
        built_at: chrono::Utc::now(),
        source_slot: 0,
        exe_size: 1,
        sha: Some(sha.to_string()),
        source: crate::process::manager::BuildSource::OriginMain,
        profile,
    };
    // The drift is about the PRIMARY's LKG (release-checked by default). The
    // dev LKG still matches the reading: temp-runner builds move it, and it
    // must not make the reading look current.
    *state.build_pool.release_checked_lkg.write().await =
        Some(lkg("bbbbbbbb", RunnerBuildProfile::ReleaseChecked));
    *state.build_pool.last_known_good.write().await =
        Some(lkg("aaaaaaaa", RunnerBuildProfile::Dev));
    // Reading was computed for a DIFFERENT sha than the LKG now records.
    *state.origin_drift.write().await = Some(crate::state::OriginDriftSnapshot {
        built_sha: "aaaaaaaa".to_string(),
        drift: crate::git_provenance::OriginMainDrift {
            built_sha: "aaaaaaaa".to_string(),
            origin_main_sha: "cccccccc".to_string(),
            behind_count: 7,
            is_ancestor: true,
            fetched: true,
        },
        computed_at: chrono::Utc::now(),
    });

    let resp = super::list_builds(State(state.clone()), Query(Default::default()))
        .await
        .into_response();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("read /builds body");
    let body: serde_json::Value = serde_json::from_slice(&bytes).expect("/builds is JSON");

    let probe = &body["origin_main_drift_probe"];
    assert_eq!(
        probe["state"], "superseded_lkg_moved",
        "a reading for a stale sha must not read as current: {body}"
    );
    assert_eq!(
        probe["computed_for_sha"], "aaaaaaaa",
        "say WHICH sha the reading answers for, so the gap is checkable"
    );
    assert!(
        body["origin_main_drift"].is_null(),
        "a superseded reading must not be published as the drift itself"
    );
}

#[tokio::test]
async fn scoped_purge_never_evicts_another_requesters_runner() {
    // Two sessions each own a placeholder; both look dead (running=false).
    // Session-A purges scoped to itself — only A's runner is reaped, B's
    // (and an unowned third) survive untouched.
    let state = make_state();
    let id_a =
        insert_temp_runner_owned(&state, crate::test_ports::unheld_port(), Some("session-A")).await;
    let id_b =
        insert_temp_runner_owned(&state, crate::test_ports::unheld_port(), Some("session-B")).await;
    let id_unowned = insert_temp_runner_owned(&state, crate::test_ports::unheld_port(), None).await;

    let purged = super::purge_stale_test_runners_core(&state, false, Some("session-A")).await;

    let purged_ids: std::collections::HashSet<String> =
        purged.into_iter().map(|(id, _, _)| id).collect();
    assert!(
        purged_ids.contains(&id_a),
        "session-A's own stale runner must be reaped"
    );
    assert!(
        !purged_ids.contains(&id_b),
        "session-B's runner must NOT be reaped by session-A's scoped purge"
    );
    assert!(
        !purged_ids.contains(&id_unowned),
        "an unowned runner is not 'this requester's' and must not be reaped under a scoped purge"
    );

    let registry = state.runners.read().await;
    assert!(!registry.contains_key(&id_a), "A removed from registry");
    assert!(registry.contains_key(&id_b), "B survives in registry");
    assert!(
        registry.contains_key(&id_unowned),
        "unowned survives in registry"
    );
}

#[tokio::test]
async fn unscoped_purge_reaps_all_stale_runners() {
    // The periodic sweep / body-less purge-stale passes None and reaps
    // every stale test runner regardless of owner (legacy behavior).
    let state = make_state();
    let id_a =
        insert_temp_runner_owned(&state, crate::test_ports::unheld_port(), Some("session-A")).await;
    let id_b =
        insert_temp_runner_owned(&state, crate::test_ports::unheld_port(), Some("session-B")).await;
    let id_unowned = insert_temp_runner_owned(&state, crate::test_ports::unheld_port(), None).await;

    let purged = super::purge_stale_test_runners_core(&state, false, None).await;
    let purged_ids: std::collections::HashSet<String> =
        purged.into_iter().map(|(id, _, _)| id).collect();

    for id in [&id_a, &id_b, &id_unowned] {
        assert!(purged_ids.contains(id), "unscoped purge reaps {id}");
    }
}

/// Mark a registered runner running (or not) with the given start time and
/// spawn-in-flight marker.
async fn set_runner_phase(
    state: &crate::state::SharedState,
    id: &str,
    running: bool,
    started_at: Option<chrono::DateTime<chrono::Utc>>,
    marker: Option<std::time::Duration>,
) {
    let managed = state.get_runner(id).await.expect("registered");
    {
        let mut r = managed.runner.write().await;
        r.running = running;
        r.started_at = started_at;
    }
    managed.set_spawn_in_flight(marker);
}

/// REGRESSION (plan 2026-09-19-supervisor-reaper-purges-an-in-flight-spawn-test):
/// a runner started ~now by an in-flight spawn handler has not bound its
/// port yet. The sweep used to read "running=true, port free" as a crash
/// and delete the record out from under the starting process.
#[tokio::test]
async fn purge_spares_a_runner_inside_its_spawn_startup_window() {
    let state = make_state();
    let port = crate::test_ports::unheld_port();
    let id = insert_temp_runner_owned(&state, port, None).await;
    set_runner_phase(
        &state,
        &id,
        true,
        Some(chrono::Utc::now()),
        Some(std::time::Duration::from_secs(240)),
    )
    .await;

    let purged = super::purge_stale_test_runners_core(&state, true, None).await;

    assert!(
        purged.iter().all(|(pid, _, _)| pid != &id),
        "a starting runner inside its spawn window must not be purged: {purged:?}"
    );
    assert!(
        state.runners.read().await.contains_key(&id),
        "the starting runner must still be registered"
    );
}

/// Companion: the crash arm still works for a runner long past its window.
#[tokio::test]
async fn purge_still_reaps_a_crashed_runner_past_its_startup_window() {
    let state = make_state();
    let port = crate::test_ports::unheld_port();
    let id = insert_temp_runner_owned(&state, port, None).await;
    set_runner_phase(
        &state,
        &id,
        true,
        Some(chrono::Utc::now() - chrono::Duration::hours(1)),
        None,
    )
    .await;

    let purged = super::purge_stale_test_runners_core(&state, true, None).await;

    assert!(
        purged.iter().any(|(pid, _, _)| pid == &id),
        "a runner started an hour ago with a dead port is crashed and must be purged"
    );
    assert!(!state.runners.read().await.contains_key(&id));
}

/// The crash arm's other branch: a runner past its startup window whose port IS
/// listening is alive, and the purge spares it. Its port is held by a listener
/// this test keeps past the purge, which is the state a released "dead" port is
/// in once a concurrent bind takes it (plan
/// `2026-11-05-supervisor-test-flakes-dead-ports-etxtbsy`), reached on purpose.
#[tokio::test]
async fn purge_spares_a_runner_past_its_window_whose_port_is_listening() {
    let state = make_state();
    let (listener, port) = crate::test_ports::held_ephemeral_listener();
    let id = insert_temp_runner_owned(&state, port, None).await;
    set_runner_phase(
        &state,
        &id,
        true,
        Some(chrono::Utc::now() - chrono::Duration::hours(1)),
        None,
    )
    .await;

    let purged = super::purge_stale_test_runners_core(&state, true, None).await;

    assert!(
        purged.iter().all(|(pid, _, _)| pid != &id),
        "a runner whose port is listening is alive and must be spared: {purged:?}"
    );
    assert!(
        state.runners.read().await.contains_key(&id),
        "the live runner must still be registered"
    );
    drop(listener);
}

/// Post-build / pre-start window: the placeholder is still running=false,
/// no build is active, but the spawn handler owns it. Even the operator
/// path (`respect_active_builds=false`) must spare it.
#[tokio::test]
async fn operator_purge_spares_a_placeholder_whose_spawn_is_in_flight() {
    let state = make_state();
    let port = crate::test_ports::unheld_port();
    let id = insert_temp_runner_owned(&state, port, None).await;
    set_runner_phase(
        &state,
        &id,
        false,
        None,
        Some(std::time::Duration::from_secs(240)),
    )
    .await;

    let purged = super::purge_stale_test_runners_core(&state, false, None).await;

    assert!(
        purged.iter().all(|(pid, _, _)| pid != &id),
        "an in-flight spawn's placeholder must not be purged by the operator path"
    );
    assert!(state.runners.read().await.contains_key(&id));
}

/// No marker (restart route / watchdog restart): the generic floor still
/// gives a just-started runner time to bind.
#[tokio::test]
async fn purge_spares_a_just_started_runner_without_a_marker() {
    let state = make_state();
    let port = crate::test_ports::unheld_port();
    let id = insert_temp_runner_owned(&state, port, None).await;
    set_runner_phase(&state, &id, true, Some(chrono::Utc::now()), None).await;

    let purged = super::purge_stale_test_runners_core(&state, true, None).await;

    assert!(
        purged.iter().all(|(pid, _, _)| pid != &id),
        "a runner started moments ago must get the startup floor"
    );
    assert!(state.runners.read().await.contains_key(&id));
}

/// Between the 60 s floor and the marker's budget: the marker alone decides.
/// Started 120 s ago with a dead port — spared with a 240 s marker, purged
/// without one.
#[tokio::test]
async fn purge_marker_protects_past_the_floor_but_within_the_budget() {
    let state = make_state();
    let started = chrono::Utc::now() - chrono::Duration::seconds(120);

    let marked = insert_temp_runner_owned(&state, crate::test_ports::unheld_port(), None).await;
    set_runner_phase(
        &state,
        &marked,
        true,
        Some(started),
        Some(std::time::Duration::from_secs(240)),
    )
    .await;
    // A distinct id, since ids are derived from the port: no two unheld ports
    // are the same.
    let unmarked = insert_temp_runner_owned(&state, crate::test_ports::unheld_port(), None).await;
    set_runner_phase(&state, &unmarked, true, Some(started), None).await;

    let purged = super::purge_stale_test_runners_core(&state, true, None).await;
    let ids: std::collections::HashSet<String> = purged.into_iter().map(|(id, _, _)| id).collect();

    assert!(
        !ids.contains(&marked),
        "a runner past the floor but inside its spawn budget must be spared"
    );
    assert!(state.runners.read().await.contains_key(&marked));
    assert!(
        ids.contains(&unmarked),
        "the same runner with no marker is past the floor and must be purged"
    );
}

/// `wait_timeout_secs` is unclamped: the budget must saturate, not panic.
#[test]
fn spawn_in_flight_budget_saturates_on_huge_wait() {
    let body: super::SpawnTestRequest = serde_json::from_value(serde_json::json!({
        "wait": true,
        "wait_timeout_secs": u64::MAX,
        "health_probe_timeout_ms": u64::MAX,
    }))
    .expect("parse");
    assert_eq!(
        super::spawn_in_flight_budget(&body),
        std::time::Duration::MAX
    );
}

/// The marker is armed at the placeholder insert in `spawn_test` (so the
/// mint/submit gap is covered) and moved into the exec future; the inner
/// build fn must not arm a second guard that would clear it early.
#[test]
fn spawn_in_flight_guard_is_armed_once_at_the_placeholder_insert() {
    let spawn = fn_source("pub async fn spawn_test(");
    let arm = spawn
        .find("SpawnInFlightGuard::arm(")
        .expect("spawn_test must arm the spawn-in-flight guard");
    let insert = spawn
        .find("runners.insert(id.clone(), managed.clone())")
        .expect("spawn_test placeholder insert");
    assert!(
        arm < insert,
        "the marker must be armed before the placeholder is visible"
    );
    assert!(
        spawn.contains("let _in_flight = in_flight_guard;"),
        "the guard must be moved into the exec future"
    );
    assert!(
        !fn_source("async fn execute_spawn_build(").contains("SpawnInFlightGuard::arm("),
        "execute_spawn_build must not arm its own guard"
    );
}

/// The RAII guard sets the marker and clears it on drop.
#[test]
fn spawn_in_flight_guard_clears_the_marker_on_drop() {
    let mut config = crate::config::RunnerConfig::test_primary();
    config.id = "test-guard".to_string();
    let managed = std::sync::Arc::new(crate::state::ManagedRunner::new_with_log_dir(
        config, false, None,
    ));
    assert_eq!(managed.spawn_in_flight(), None);
    let guard = super::SpawnInFlightGuard::arm(&managed, std::time::Duration::from_secs(240));
    assert_eq!(
        managed.spawn_in_flight(),
        Some(std::time::Duration::from_secs(240))
    );
    drop(guard);
    assert_eq!(managed.spawn_in_flight(), None);
}

/// Budget = probe window + wait (only when waiting) + margin.
#[test]
fn spawn_in_flight_budget_sums_probe_wait_and_margin() {
    let mut body: super::SpawnTestRequest =
        serde_json::from_value(serde_json::json!({})).expect("defaults");
    assert_eq!(
        super::spawn_in_flight_budget(&body),
        std::time::Duration::from_secs(60 + 60)
    );
    body.wait = true;
    assert_eq!(
        super::spawn_in_flight_budget(&body),
        std::time::Duration::from_secs(60 + 120 + 60)
    );
}

#[tokio::test]
async fn temp_runner_port_is_stable_for_its_lifetime() {
    // A runner's port lives on its immutable RunnerConfig and the allocator
    // only ever picks ports NOT already held by a runner in the registry —
    // so no concurrent spawn can be handed a live runner's port, and a
    // runner's own port never changes while it is registered.
    let state = make_state();
    let id = insert_temp_runner_owned(&state, 9877, Some("session-A")).await;

    // The allocator's used-port set (the exact expression spawn_test uses).
    let used_ports: std::collections::HashSet<u16> = {
        let runners = state.runners.read().await;
        runners.values().map(|r| r.config.port).collect()
    };
    let next = (9877..=9899)
        .find(|p| !used_ports.contains(p))
        .expect("a free port exists");
    assert_ne!(
        next, 9877,
        "the next allocation must skip the live runner's port"
    );

    // The live runner's port is unchanged after the (hypothetical) sibling
    // allocation — config.port is set once at insert and never reassigned.
    let port_now = {
        let runners = state.runners.read().await;
        runners.get(&id).expect("still registered").config.port
    };
    assert_eq!(port_now, 9877, "a live runner's port is immutable");
}
// -------------------------------------------------------------------
// spawn-test single flight, keyed by (requester_id, build target).
//
// Three pool slots is the scarce resource: a retry of a `curl` that looked
// like it returned nothing must JOIN the build already running for that
// key, not claim a second slot to compile the identical tree.
// -------------------------------------------------------------------

/// Anonymous requests never join — not each other, and not a keyed build.
/// With no requester there is no way to tell one caller retrying from two
/// unrelated callers, and collapsing the latter hands a caller someone
/// else's runner.
#[test]
fn spawn_dedup_key_is_none_for_anonymous_requests() {
    use super::{spawn_dedup_key as k, SpawnBuildSource};
    assert!(k(None, true, false, &SpawnBuildSource::DefaultOriginMain).is_none());
    assert!(k(Some(""), true, false, &SpawnBuildSource::DefaultOriginMain).is_none());
    assert!(
        k(
            Some("   "),
            true,
            false,
            &SpawnBuildSource::DefaultOriginMain
        )
        .is_none(),
        "a whitespace-only requester is anonymous, not an identity"
    );
}

/// A request that claims no build-pool slot is not worth single-flighting:
/// `rebuild:false` spawns from an existing slot exe / the LKG, and two such
/// callers legitimately want two runners.
#[test]
fn spawn_dedup_key_is_none_without_rebuild() {
    use super::{spawn_dedup_key as k, SpawnBuildSource};
    assert!(k(Some("agent-1"), false, false, &SpawnBuildSource::LiveTree).is_none());
}

/// Every distinct build target is its own single flight: the four sources,
/// the operands of the two that carry one, and the `frontend_only` variant
/// of a tree (which would otherwise be handed the stale dist it asked to
/// have replaced).
#[test]
fn spawn_dedup_key_distinguishes_every_build_target() {
    use super::{spawn_dedup_key as k, SpawnBuildSource};
    let key = |rebuild, frontend_only, source: &SpawnBuildSource| {
        k(Some("agent-1"), rebuild, frontend_only, source).expect("keyed")
    };
    let targets: Vec<String> = vec![
        key(true, false, &SpawnBuildSource::DefaultOriginMain),
        key(true, false, &SpawnBuildSource::LiveTree),
        key(true, false, &SpawnBuildSource::ExplicitRef("feat/x".into())),
        key(true, false, &SpawnBuildSource::ExplicitRef("feat/y".into())),
        key(true, false, &SpawnBuildSource::WorktreePath("D:/a".into())),
        key(true, false, &SpawnBuildSource::WorktreePath("D:/b".into())),
        key(true, true, &SpawnBuildSource::DefaultOriginMain),
    ]
    .into_iter()
    .map(|k| k.build_target)
    .collect();

    let unique: std::collections::HashSet<&String> = targets.iter().collect();
    assert_eq!(
        unique.len(),
        targets.len(),
        "every distinct build target must be its own single flight: {targets:?}"
    );

    // ...while the SAME request twice is the same key — that is the join.
    assert_eq!(
        key(true, false, &SpawnBuildSource::DefaultOriginMain),
        key(true, false, &SpawnBuildSource::DefaultOriginMain)
    );
    // A different requester on the same target is a different key.
    assert_ne!(
        k(
            Some("agent-1"),
            true,
            false,
            &SpawnBuildSource::DefaultOriginMain
        ),
        k(
            Some("agent-2"),
            true,
            false,
            &SpawnBuildSource::DefaultOriginMain
        )
    );
}

/// The spawn mint reads the coord its config names, and its `risk` reads every
/// row that coord served before the ACK cuts `predicted` to five. For a spawn
/// `route_lkg` is advice only. The empty runner tree has no exe, so the detached
/// spawn behind the 202 ends without starting anything.
#[tokio::test]
async fn spawn_202_risk_reads_every_planted_row() {
    use crate::dev_action::test_support::{
        assert_the_ack_read_every_planted_row, five_rows_and_a_sixth_boot_row,
        serve_planted_expectations,
    };
    use axum::extract::State;
    use axum::response::IntoResponse;
    let coord = serve_planted_expectations(five_rows_and_a_sixth_boot_row()).await;
    let (mut config, _root) = crate::config::config_over_an_empty_runner_tree();
    config.ambient_coord = crate::config::AmbientCoord::At(coord.base.clone());
    config.temp_runner_display = Some(":99".to_string());
    let state = Arc::new(crate::state::SupervisorState::new(config));

    let resp = super::spawn_test(
        State(state.clone()),
        axum::http::HeaderMap::new(),
        axum::Json(serde_json::json!({
            "requester_id": "t2-5",
            "rebuild": false,
            "async": true,
        })),
    )
    .await
    .expect("handler ok")
    .into_response();

    let status = resp.status().as_u16();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("collect body");
    let body: serde_json::Value = serde_json::from_slice(&bytes).expect("JSON body");
    assert_eq!(status, 202, "{body}");
    assert_the_ack_read_every_planted_row(&coord, "spawn", &body);
}

/// End-to-end through the handler: a second `spawn-test` for a key whose
/// build is still running returns 202 + `deduplicated: true` carrying the
/// EXISTING `build_id`, runner id and port — and starts no build, so the
/// test is deterministic (this path returns before any port reservation).
#[tokio::test]
async fn spawn_test_joins_an_in_flight_build_instead_of_claiming_a_second_slot() {
    use axum::extract::State;
    use axum::response::IntoResponse;
    let state = make_state();

    // A live build for (agent-1, origin_main) — what a plain
    // `{requester_id, rebuild:true}` request resolves to.
    let existing_id = uuid::Uuid::new_v4();
    let action = crate::dev_action::test_support::minted_action();
    state
        .build_submissions
        .insert(crate::build_submissions::BuildSubmission {
            id: existing_id,
            worktree_path: std::path::PathBuf::from("/tmp/test/src-tauri"),
            source: None,
            build_kind: crate::build_submissions::BuildKind::Build,
            agent_id: Some("agent-1".to_string()),
            package: None,
            features: vec![],
            base_ref: None,
            submitted_at: chrono::Utc::now(),
            status: crate::build_submissions::BuildStatus::Running {
                started_at: chrono::Utc::now(),
            },
            cache_key: None,
            cache_outcome: None,
            cache_hit: false,
            stdout_tail: vec![],
            stderr_tail: vec![],
            spawn: None,
            detached: None,
        })
        .await;
    state.spawn_test_inflight.write().await.insert(
        crate::state::SpawnDedupKey {
            requester_id: "agent-1".to_string(),
            build_target: "origin_main".to_string(),
        },
        crate::state::SpawnInflight {
            submission_id: existing_id,
            runner_id: "test-abc".to_string(),
            port: 9880,
            action: action.clone(),
        },
    );

    let resp = super::spawn_test(
        State(state.clone()),
        axum::http::HeaderMap::new(),
        axum::Json(serde_json::json!({"requester_id": "agent-1", "rebuild": true})),
    )
    .await
    .expect("handler ok")
    .into_response();

    let status = resp.status().as_u16();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("collect body");
    let body: serde_json::Value = serde_json::from_slice(&bytes).expect("JSON body");

    assert_eq!(
        status, 202,
        "a joined request is an accept, not a new build"
    );
    assert_eq!(body["deduplicated"], true);
    assert_eq!(
        body["build_id"], body["submission_id"],
        "build_id IS the submission id — one build identity"
    );
    assert_eq!(
        body["build_id"],
        existing_id.to_string(),
        "the joiner must be handed the EXISTING build_id, not a fresh one"
    );
    assert_eq!(body["id"], "test-abc", "and the existing runner");
    assert_eq!(body["port"], 9880);
    // The joiner minted nothing, and names the action it joined: it is usually a
    // retry whose caller never read the first answer.
    crate::dev_action::test_support::assert_the_ack_carries_its_action_fields(&body);
    assert_eq!(
        body["action_id"],
        action.record.action_id.to_string(),
        "and the existing action"
    );
    assert!(
        state.dev_actions.read().await.recent(10).is_empty(),
        "joining must not mint a second trial"
    );

    // No second runner was reserved: the registry still holds only the
    // configured primary, and the index still points at the one build.
    assert_eq!(
        state.spawn_test_inflight.read().await.len(),
        1,
        "joining must not record a second in-flight build"
    );
}

/// The recovery surface names each running build's action as well as its runner:
/// a caller who lost the answer lost both ids.
#[tokio::test]
async fn spawn_test_in_flight_names_each_builds_action() {
    use axum::extract::{Query, State};
    let state = make_state();
    let action = crate::dev_action::test_support::minted_action();
    state.spawn_test_inflight.write().await.insert(
        crate::state::SpawnDedupKey {
            requester_id: "agent-1".to_string(),
            build_target: "origin_main".to_string(),
        },
        crate::state::SpawnInflight {
            submission_id: uuid::Uuid::new_v4(),
            runner_id: "test-abc".to_string(),
            port: 9880,
            action: action.clone(),
        },
    );

    let axum::Json(body) = super::spawn_test_in_flight(
        State(state.clone()),
        Query(super::SpawnInflightQuery { requester_id: None }),
    )
    .await;

    assert_eq!(body["count"], 1, "{body}");
    let spawn = &body["spawns"][0];
    assert_eq!(spawn["id"], "test-abc", "{body}");
    crate::dev_action::test_support::assert_the_ack_carries_its_action_fields(spawn);
    assert_eq!(spawn["action_id"], action.record.action_id.to_string());
}

// ── `build_source` echoed in the `POST /runners/{id}/restart` 202 ──────────

/// Drive the rebuild branch of the per-runner restart route and return its
/// 202 body. The build pool is closed so the detached task fails fast instead
/// of spawning cargo.
async fn restart_202_body(
    state: &crate::state::SharedState,
    id: &str,
    from_working_tree: bool,
) -> serde_json::Value {
    use axum::extract::{Path, State};
    use axum::response::IntoResponse;
    state.build_pool.permits.close();
    let request: super::RestartRunnerRequest = serde_json::from_value(serde_json::json!({
        "rebuild": true,
        "from_working_tree": from_working_tree,
    }))
    .expect("request");
    let resp = super::restart_runner(
        State(state.clone()),
        Path(id.to_string()),
        axum::Json(request),
    )
    .await
    .expect("handler ok")
    .into_response();
    assert_eq!(resp.status().as_u16(), 202);
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("collect body");
    serde_json::from_slice(&bytes).expect("JSON body")
}

#[tokio::test]
async fn restart_202_names_origin_main_for_the_primary_and_live_tree_with_the_escape_hatch() {
    let tmp = TempDir::new().expect("tempdir");
    let state = make_state_at(tmp.path());
    let primary_id = state
        .get_primary()
        .await
        .expect("primary")
        .config
        .id
        .clone();

    let default_body = restart_202_body(&state, &primary_id, false).await;
    assert_eq!(default_body["build_source"], "origin_main");
    let hatch_body = restart_202_body(&state, &primary_id, true).await;
    assert_eq!(hatch_body["build_source"], "live_tree");
}

#[tokio::test]
async fn restart_202_names_live_tree_for_a_non_primary_runner() {
    let tmp = TempDir::new().expect("tempdir");
    let state = make_state_at(tmp.path());
    let config = crate::config::RunnerConfig {
        id: "named-9999-test".to_string(),
        name: "Named test".to_string(),
        port: 9999,
        kind: qontinui_types::wire::runner_kind::RunnerKind::Named {
            name: "Named test".to_string(),
        },
        ..crate::config::RunnerConfig::test_primary()
    };
    state.runners.write().await.insert(
        config.id.clone(),
        Arc::new(crate::state::ManagedRunner::new(config, false)),
    );

    // The default asks for origin/main, but that build is gated on
    // `is_primary()`, so the ACK must say live_tree for a named runner.
    let body = restart_202_body(&state, "named-9999-test", false).await;
    assert_eq!(body["build_source"], "live_tree");
}

#[tokio::test]
async fn restart_202_build_source_is_null_for_an_unknown_runner() {
    let tmp = TempDir::new().expect("tempdir");
    let state = make_state_at(tmp.path());
    let body = restart_202_body(&state, "no-such-runner", false).await;
    assert!(
        body["build_source"].is_null(),
        "no runner to build for, so no label: {body}"
    );
}

// ── `build_source` echoed in the `POST /runners/{id}/rebuild-and-restart` 202 ─

/// Drive the rebuild-and-restart route and return its 202 body. Nothing here
/// yields after `submit_detached`, so on the current-thread test runtime the
/// detached build → stop → start never runs; the closed pool is a second
/// guard against a cargo spawn should it ever be polled. Do not add an
/// `.await` after the handler returns: for a named runner the task's first
/// step is a real stop against that runner's port.
async fn rebuild_and_restart_202_body(
    state: &crate::state::SharedState,
    id: &str,
) -> serde_json::Value {
    use axum::extract::{Path, State};
    use axum::response::IntoResponse;
    state.build_pool.permits.close();
    let resp = super::rebuild_and_restart_runner(
        State(state.clone()),
        Path(id.to_string()),
        axum::Json(super::RebuildAndRestartRequest::default()),
    )
    .await
    .expect("handler ok")
    .into_response();
    assert_eq!(resp.status().as_u16(), 202);
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("collect body");
    serde_json::from_slice(&bytes).expect("JSON body")
}

#[tokio::test]
async fn rebuild_and_restart_202_names_live_tree_for_a_non_primary_runner() {
    let tmp = TempDir::new().expect("tempdir");
    let state = make_state_at(tmp.path());
    let config = crate::config::RunnerConfig {
        id: "named-9998-test".to_string(),
        name: "Named test".to_string(),
        port: 9998,
        kind: qontinui_types::wire::runner_kind::RunnerKind::Named {
            name: "Named test".to_string(),
        },
        ..crate::config::RunnerConfig::test_primary()
    };
    state.runners.write().await.insert(
        config.id.clone(),
        Arc::new(crate::state::ManagedRunner::new(config, false)),
    );

    let body = rebuild_and_restart_202_body(&state, "named-9998-test").await;
    assert_eq!(body["build_source"], "live_tree", "{body}");
}

#[tokio::test]
async fn rebuild_and_restart_202_build_source_is_null_when_no_build_can_run() {
    let tmp = TempDir::new().expect("tempdir");
    let state = make_state_at(tmp.path());
    let primary_id = state
        .get_primary()
        .await
        .expect("primary")
        .config
        .id
        .clone();

    // The detached task refuses the primary and an unknown id, so neither
    // 202 may name a tree.
    let primary_body = rebuild_and_restart_202_body(&state, &primary_id).await;
    assert!(primary_body["build_source"].is_null(), "{primary_body}");
    let unknown_body = rebuild_and_restart_202_body(&state, "no-such-runner").await;
    assert!(unknown_body["build_source"].is_null(), "{unknown_body}");
}

/// The rustdoc on `SpawnTestRequest::health_probe_timeout_ms` is the sentence a
/// caller actually reads: nobody opens `default_health_probe_timeout()` to learn
/// the default. It said 6000 after the function moved to 60000 (a 6s probe
/// killed runners that were still inside their 30s-per-stage PG bootstrap), and
/// the stale number was copied into the fleet's temp-runner docs. Pin the
/// sentence to the function, so changing either one alone fails here.
#[test]
fn health_probe_timeout_rustdoc_states_the_coded_default() {
    let src = include_str!("../runners.rs");
    let lines: Vec<&str> = src.lines().collect();
    let field = lines
        .iter()
        .position(|l| l.trim() == "pub health_probe_timeout_ms: u64,")
        .expect("SpawnTestRequest must still declare `pub health_probe_timeout_ms: u64,`");

    // The field's doc comment: the contiguous `///` lines above it, stepping
    // over its `#[serde(...)]` attribute.
    let mut doc: Vec<&str> = Vec::new();
    for line in lines[..field].iter().rev() {
        let t = line.trim();
        if t.starts_with("#[") {
            continue;
        }
        match t.strip_prefix("///") {
            Some(text) => doc.push(text.trim()),
            None => break,
        }
    }
    doc.reverse();
    let doc = doc.join(" ");

    let coded = super::default_health_probe_timeout();
    // What a caller who omits the field actually gets is its serde default, not
    // the helper. `#[serde(default)]` without the helper would make it 0, which
    // skips the probe, while the helper and the doc still agreed on 60000.
    let effective = serde_json::from_str::<super::SpawnTestRequest>("{}")
        .expect("deserialize empty SpawnTestRequest")
        .health_probe_timeout_ms;
    assert_eq!(
        effective, coded,
        "an omitted health_probe_timeout_ms must take default_health_probe_timeout() \
         ({coded}), got {effective}: the field's #[serde(default = ...)] no longer names it"
    );

    let stated = stated_defaults(&doc);
    assert_eq!(
        stated.len(),
        1,
        "the health_probe_timeout_ms doc must state its default exactly once, as \
         `Defaults to <ms>`; found {stated:?} in: {doc}"
    );
    let (ms, secs) = stated[0];
    assert_eq!(
        ms,
        Some(coded),
        "the health_probe_timeout_ms doc states a default of {ms:?} ms, but \
         default_health_probe_timeout() returns {coded}; update the doc with the code: {doc}"
    );
    if let Some(secs) = secs {
        assert_eq!(
            secs * 1000,
            coded,
            "the doc's `({secs} seconds)` disagrees with its own {coded} ms: {doc}"
        );
    }
}

/// Every `Defaults to <ms>` a rustdoc sentence states, each with the
/// `(<s> seconds)` that may follow it (optionally after a ` ms` unit). A number
/// may carry `_` separators, the code's own spelling (`60_000`).
fn stated_defaults(doc: &str) -> Vec<(Option<u64>, Option<u64>)> {
    // The number at the start of `s` and how many bytes it spans.
    fn leading_u64(s: &str) -> Option<(u64, usize)> {
        let len: usize = s
            .chars()
            .take_while(|c| c.is_ascii_digit() || *c == '_')
            .map(char::len_utf8)
            .sum();
        let digits: String = s[..len].chars().filter(char::is_ascii_digit).collect();
        digits.parse().ok().map(|value| (value, len))
    }
    doc.match_indices("Defaults to ")
        .map(|(at, marker)| {
            let tail = &doc[at + marker.len()..];
            match leading_u64(tail) {
                None => (None, None),
                Some((ms, used)) => {
                    let rest = &tail[used..];
                    let rest = rest.strip_prefix(" ms").unwrap_or(rest);
                    let secs = rest
                        .strip_prefix(" (")
                        .and_then(leading_u64)
                        .map(|(secs, _)| secs);
                    (Some(ms), secs)
                }
            }
        })
        .collect()
}

/// The parser above is a bespoke verifier, so it is shown working on the
/// spellings it must handle and the mismatches it must surface.
#[test]
fn stated_defaults_reads_each_doc_spelling() {
    assert_eq!(
        stated_defaults("window. Defaults to 60000 (60 seconds)."),
        vec![(Some(60000), Some(60))]
    );
    assert_eq!(
        stated_defaults("Defaults to 60_000 (60 seconds)."),
        vec![(Some(60000), Some(60))],
        "`_` separators are the code's own spelling"
    );
    assert_eq!(
        stated_defaults("Defaults to 60000 ms (6 seconds)."),
        vec![(Some(60000), Some(6))],
        "a ` ms` unit must not hide a disagreeing `(6 seconds)`"
    );
    assert_eq!(
        stated_defaults("Defaults to 6000 (6 seconds)."),
        vec![(Some(6000), Some(6))]
    );
    assert_eq!(stated_defaults("Defaults to sixty."), vec![(None, None)]);
    assert_eq!(stated_defaults("no default stated"), vec![]);
}

// ── Handoff restart through the route (plan
//    2026-10-21-graceful-runner-restart-detaches-holder-panes-instead-of-killing-them, D7)

/// A fake runner: serves `/restart-readiness` with `readiness`, records every
/// close-request body, and — like a real runner finishing its teardown — on
/// the close-request kills `child` (the runner's stand-in process) and stops
/// listening, so the stop's PID wait and port reap both resolve without
/// any kill landing on this test process.
///
/// It listens on [`crate::test_ports::unheld_port`], bound here, not on a port the
/// kernel picked. The stop probes the port after the fake has stopped listening
/// (`wait_for_port_free`) and can go on to kill whatever listens there, and axum's
/// graceful shutdown drops its listener as soon as the close-request signals it. A
/// kernel-picked port is then free for any `bind(0)` or `connect()` on the box to be
/// handed; no kernel allocation hands out an unheld one.
#[cfg(unix)]
async fn spawn_fake_runner(
    readiness: &'static str,
    child: Option<tokio::process::Child>,
) -> (u16, Arc<tokio::sync::Mutex<Vec<Vec<u8>>>>) {
    use axum::routing::{get, post};
    let seen = Arc::new(tokio::sync::Mutex::new(Vec::<Vec<u8>>::new()));
    let child = Arc::new(tokio::sync::Mutex::new(child));
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let sink = seen.clone();
    let app = axum::Router::new()
        .route(
            crate::restart_readiness::READINESS_PATH,
            get(move || async move {
                (
                    [(axum::http::header::CONTENT_TYPE, "application/json")],
                    readiness,
                )
            }),
        )
        .route(
            crate::process::manager::CLOSE_REQUEST_PATH,
            post(move |body: axum::body::Bytes| {
                let sink = sink.clone();
                let child = child.clone();
                let stop_tx = stop_tx.clone();
                async move {
                    sink.lock().await.push(body.to_vec());
                    if let Some(mut c) = child.lock().await.take() {
                        let _ = c.kill().await; // kill + reap
                    }
                    let _ = stop_tx.send(true);
                    axum::http::StatusCode::OK
                }
            }),
        );
    let port = crate::test_ports::unheld_port();
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port))
        .await
        .expect("listen on the fake runner's unheld port");
    tokio::spawn(async move {
        let mut rx = stop_rx;
        let _ = axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                let _ = rx.wait_for(|v| *v).await;
            })
            .await;
    });
    (port, seen)
}

/// A registered, protected, responding named runner on `port`, with `pid` as
/// its registry PID.
#[cfg(unix)]
async fn register_live_named_runner(
    state: &crate::state::SharedState,
    id: &str,
    port: u16,
    pid: Option<u32>,
) {
    let config = crate::config::RunnerConfig {
        id: id.to_string(),
        name: format!("Runner {id}"),
        port,
        kind: qontinui_types::wire::runner_kind::RunnerKind::Named {
            name: id.to_string(),
        },
        protected: true,
        server_mode: false,
        restate_ingress_port: None,
        restate_admin_port: None,
        restate_service_port: None,
        external_restate_admin_url: None,
        external_restate_ingress_url: None,
        extra_env: Default::default(),
        fresh_device_identity: false,
    };
    let managed = Arc::new(crate::state::ManagedRunner::new(config, false));
    {
        let mut h = managed.cached_health.write().await;
        h.runner_port_open = true;
        h.runner_responding = true;
    }
    {
        let mut r = managed.runner.write().await;
        r.running = true;
        r.pid = pid;
        r.last_seen_responding_at = Some(chrono::Utc::now());
    }
    state.runners.write().await.insert(id.to_string(), managed);
}

/// `probe_runner_health` over a port nothing answers on reads death from the
/// spawn ring entry THIS action started, never the registry pid (which the
/// health cache and the stale-runner sweep clear, or which can name another
/// spawn). A live ring pid is alive, so spawn-test answers 502
/// `runner_started_but_unresponsive`. Only a stamped exit or a dead ring pid
/// is exited (500 `runner_died_during_startup`), and a later spawn (a crash
/// restart) does not hide it. No entry of this action is unknown (502, stated
/// as `unknown`, with no pid).
#[tokio::test]
async fn a_live_process_that_never_answers_reaches_the_unresponsive_arm() {
    let mut exited = std::process::Command::new(if cfg!(windows) { "cmd" } else { "true" })
        .args(if cfg!(windows) {
            &["/C", "exit 0"][..]
        } else {
            &[][..]
        })
        .spawn()
        .expect("spawn a child that exits");
    let exited_pid = exited.id();
    exited.wait().expect("reap it");

    let (config, _root) = crate::config::config_over_an_empty_runner_tree();
    let state: crate::state::SharedState = Arc::new(crate::state::SupervisorState::new(config));
    let dead_port = crate::test_ports::reserve_refused_port();
    let id = "named-never-answers";
    let action = uuid::Uuid::new_v4();
    let other_action = uuid::Uuid::new_v4();

    // Each ring entry: (pid, initiator, exit stamped), oldest first.
    type Entry = (Option<u32>, Option<uuid::Uuid>, bool);
    struct Case {
        what: &'static str,
        ring: Vec<Entry>,
        expected: &'static str,
        pid: Option<u32>,
        status: axum::http::StatusCode,
    }
    let me = Some(std::process::id());
    let cases = [
        Case {
            what: "live ring pid",
            ring: vec![(me, Some(action), false)],
            expected: "alive",
            pid: me,
            status: axum::http::StatusCode::BAD_GATEWAY,
        },
        Case {
            what: "exit stamped by the exit monitor",
            ring: vec![(me, Some(action), true)],
            expected: "exited",
            pid: me,
            status: axum::http::StatusCode::INTERNAL_SERVER_ERROR,
        },
        Case {
            what: "ring pid no longer alive",
            ring: vec![(Some(exited_pid), Some(action), false)],
            expected: "exited",
            pid: Some(exited_pid),
            status: axum::http::StatusCode::INTERNAL_SERVER_ERROR,
        },
        Case {
            what: "own exit stamped, then a crash-watchdog respawn that is alive",
            ring: vec![
                (Some(exited_pid), Some(action), true),
                (me, Some(other_action), false),
            ],
            expected: "exited",
            pid: Some(exited_pid),
            status: axum::http::StatusCode::INTERNAL_SERVER_ERROR,
        },
        Case {
            what: "no ring entry",
            ring: vec![],
            expected: "unknown",
            pid: None,
            status: axum::http::StatusCode::BAD_GATEWAY,
        },
        Case {
            what: "only another action's spawn, which is alive",
            ring: vec![(me, Some(other_action), false)],
            expected: "unknown",
            pid: None,
            status: axum::http::StatusCode::BAD_GATEWAY,
        },
    ];

    for case in cases {
        let mut config = crate::config::RunnerConfig::test_primary();
        config.id = id.to_string();
        config.port = dead_port;
        let managed = Arc::new(crate::state::ManagedRunner::new(config, false));
        {
            let mut ring = managed.recent_spawns.write().await;
            let base = chrono::Utc::now();
            for (i, (pid, initiated_by, exit_stamped)) in case.ring.iter().enumerate() {
                let spawned_at = base + chrono::Duration::milliseconds(i as i64 * 10);
                ring.push(crate::state::SpawnMarker::new(
                    spawned_at,
                    *pid,
                    None,
                    *initiated_by,
                ));
                if *exit_stamped {
                    assert!(ring.stamp_exit(spawned_at, spawned_at, None));
                }
            }
        }
        // The registry pid names the LIVE process in every case: it must
        // decide neither the verdict nor the reported pid.
        managed.runner.write().await.pid = me;
        state
            .runners
            .write()
            .await
            .insert(id.to_string(), managed.clone());

        match probe_runner_health(&state, id, dead_port, 0, Some(action)).await {
            ProbeOutcome::Failed { liveness, pid, .. } => {
                assert_eq!(liveness.label(), case.expected, "{}", case.what);
                assert_eq!(
                    probe_failure_status(&liveness).0,
                    case.status,
                    "{}",
                    case.what
                );
                assert_eq!(pid, case.pid, "{}", case.what);
            }
            ProbeOutcome::Healthy { .. } => panic!("nothing answers on port {dead_port}"),
        }
    }
}

/// A `/health` stub on an unheld loopback port that answers 200 after `delay`,
/// or never answers when `delay` is `None` (the connection is accepted and
/// held). Returns its port.
async fn slow_health_stub(delay: Option<std::time::Duration>) -> u16 {
    let app = axum::Router::new().route(
        "/health",
        axum::routing::get(move || async move {
            match delay {
                Some(d) => tokio::time::sleep(d).await,
                None => std::future::pending::<()>().await,
            }
            axum::Json(serde_json::json!({"success": true, "data": {"gitSha": "stub"}}))
        }),
    );
    let port = crate::test_ports::unheld_port();
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port))
        .await
        .expect("listen on the stub's unheld port");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    port
}

/// Regression for plan
/// `2026-12-13-supervisor-spawn-test-health-probe-times-out-each-request-at-500ms`:
/// a runner whose `/health` answers slower than the old 500 ms per-request
/// bound, inside the probe window, is Healthy. On 77d62b0 every such request
/// was discarded and the probe returned Failed after the whole window.
#[tokio::test]
async fn a_health_answer_slower_than_half_a_second_inside_the_window_is_healthy() {
    let port = slow_health_stub(Some(std::time::Duration::from_millis(800))).await;
    let (config, _root) = crate::config::config_over_an_empty_runner_tree();
    let state: crate::state::SharedState = Arc::new(crate::state::SupervisorState::new(config));
    match probe_runner_health(&state, "test-slow-health", port, 5000, None).await {
        ProbeOutcome::Healthy {
            elapsed_ms,
            git_sha,
            ..
        } => {
            assert!(
                elapsed_ms >= 700,
                "answered after the stub's delay: {elapsed_ms}ms"
            );
            assert_eq!(git_sha.as_deref(), Some("stub"));
        }
        ProbeOutcome::Failed { elapsed_ms, .. } => {
            panic!("an 800 ms /health inside a 5000 ms window failed after {elapsed_ms}ms")
        }
    }
}

/// Guard: the window still bounds the probe. A runner that accepts the
/// connection and never answers fails within the window plus one floor-sized
/// last request, not after the 15 s per-request cap.
#[tokio::test]
async fn a_health_endpoint_that_never_answers_fails_within_the_window() {
    let port = slow_health_stub(None).await;
    let (config, _root) = crate::config::config_over_an_empty_runner_tree();
    let state: crate::state::SharedState = Arc::new(crate::state::SupervisorState::new(config));
    let started = std::time::Instant::now();
    match probe_runner_health(&state, "test-never-answers", port, 1500, None).await {
        ProbeOutcome::Failed { liveness, .. } => {
            assert_eq!(liveness.label(), "unknown", "no registered runner, no ring");
        }
        ProbeOutcome::Healthy { .. } => panic!("the stub never answers"),
    }
    let took = started.elapsed();
    let bound = std::time::Duration::from_millis(
        1500 + crate::config::RUNNER_HEALTH_PROBE_MIN_REQUEST_MS + 1000,
    );
    assert!(took <= bound, "probe took {took:?}, bound {bound:?}");
}

/// The per-request bound is the window left, capped and floored.
#[test]
fn each_probe_request_is_bounded_by_the_window_left() {
    use std::time::Duration;
    let cap = Duration::from_millis(crate::config::RUNNER_HEALTH_WAIT_REQUEST_TIMEOUT_MS);
    let floor = Duration::from_millis(crate::config::RUNNER_HEALTH_PROBE_MIN_REQUEST_MS);
    assert_eq!(
        probe_request_timeout(Duration::from_secs(60), Duration::ZERO),
        cap
    );
    assert_eq!(
        probe_request_timeout(Duration::from_secs(5), Duration::from_secs(1)),
        Duration::from_secs(4)
    );
    assert_eq!(
        probe_request_timeout(Duration::from_secs(5), Duration::from_secs(6)),
        floor
    );
    assert!(
        cap.as_millis() > 10_120,
        "the cap sits above the measured /health tail"
    );
}

/// Guard: no `/health` reader keeps a literal per-request timeout. The 500 ms
/// literal in the post-spawn probe is what discarded answering runners; every
/// reader now names its bound in `config`.
#[test]
fn no_health_reader_keeps_a_literal_per_request_timeout() {
    let readers: [(&str, &str, &str); 6] = [
        (
            "routes/runners.rs",
            include_str!("../runners.rs"),
            "async fn probe_runner_health(",
        ),
        (
            "routes/runners.rs",
            include_str!("../runners.rs"),
            "async fn execute_spawn_build_inner(",
        ),
        (
            "routes/runners.rs",
            include_str!("../runners.rs"),
            "async fn spawn_named_inner(",
        ),
        (
            "process/port.rs",
            include_str!("../../process/port.rs"),
            "pub async fn check_http_health(",
        ),
        (
            "health_cache.rs",
            include_str!("../../health_cache.rs"),
            "async fn fetch_runner_health_body(",
        ),
        (
            "process/manager.rs",
            include_str!("../../process/manager.rs"),
            "async fn rebuild_and_restart_latched(",
        ),
    ];
    for (file, src, signature) in readers {
        let body = crate::source_scan::fn_body(src, signature)
            .unwrap_or_else(|| panic!("{file}: `{signature}` not found"));
        for literal in ["from_millis(500)", "from_secs(3)"] {
            assert!(
                !body.contains(literal),
                "{file} `{signature}` keeps a literal /health timeout `{literal}`"
            );
        }
    }
}

/// `DELETE /runners/{id}` and the purge-stale sweep never wait for a runner's
/// lifecycle lock. Mid-start the entry reads as a stopped placeholder, so
/// removing it would leave the start to spawn a process absent from the
/// registry. Both leave it alone; once nothing holds the lock, both remove it.
#[tokio::test]
async fn a_runner_a_start_holds_is_neither_deleted_nor_purged() {
    use axum::response::IntoResponse;

    for (id, kind) in [
        (
            "named-held",
            qontinui_types::wire::runner_kind::RunnerKind::Named {
                name: "named-held".to_string(),
            },
        ),
        (
            "test-held",
            qontinui_types::wire::runner_kind::RunnerKind::Temp {
                id: "test-held".to_string(),
            },
        ),
    ] {
        let (config, _root) = crate::config::config_over_an_empty_runner_tree();
        let state: crate::state::SharedState = Arc::new(crate::state::SupervisorState::new(config));
        let mut runner = crate::config::RunnerConfig::test_primary();
        runner.id = id.to_string();
        runner.name = id.to_string();
        runner.port = crate::test_ports::reserve_refused_port();
        runner.kind = kind;
        let managed = Arc::new(crate::state::ManagedRunner::new(runner, false));
        state
            .runners
            .write()
            .await
            .insert(id.to_string(), managed.clone());

        let remove = || {
            super::remove_runner(
                axum::extract::State(state.clone()),
                axum::extract::Path(id.to_string()),
            )
        };
        let start = managed.lifecycle.lock().await;
        let err = match remove().await {
            Ok(_) => panic!("{id}: DELETE removed a runner a start holds"),
            Err(err) => err,
        };
        assert_eq!(
            err.into_response().status(),
            axum::http::StatusCode::CONFLICT,
            "{id}"
        );
        assert!(
            super::purge_stale_test_runners_core(&state, false, None)
                .await
                .is_empty(),
            "{id}: the purge removed a runner a start holds"
        );
        assert!(state.get_runner(id).await.is_some(), "{id}: it was removed");
        drop(start);

        if id.starts_with("test-") {
            let purged = super::purge_stale_test_runners_core(&state, false, None).await;
            assert_eq!(purged.len(), 1, "{id}: nothing holds it now");
        } else {
            assert!(remove().await.is_ok(), "{id}: nothing holds it now");
        }
        assert!(state.get_runner(id).await.is_none(), "{id}: it stayed");
    }
}

/// A supervisor state over an empty runner tree
/// ([`crate::config::config_over_an_empty_runner_tree`]), so the restart route
/// fails at the start half wherever the test process runs. Hold the returned
/// `TempDir` for the test's lifetime.
#[cfg(unix)]
fn handoff_route_state() -> (crate::state::SharedState, TempDir) {
    let (config, root) = crate::config::config_over_an_empty_runner_tree();
    (Arc::new(crate::state::SupervisorState::new(config)), root)
}

#[cfg(unix)]
async fn call_restart_route(
    state: crate::state::SharedState,
    id: &str,
    body: serde_json::Value,
) -> axum::http::StatusCode {
    use axum::response::IntoResponse;
    let req: super::RestartRunnerRequest = serde_json::from_value(body).expect("request");
    match super::restart_runner(
        axum::extract::State(state),
        axum::extract::Path(id.to_string()),
        axum::Json(req),
    )
    .await
    {
        Ok(resp) => resp.status(),
        Err(e) => e.into_response().status(),
    }
}

/// Entry-level: `POST /runners/{id}/restart {"handoff":true}` against a runner
/// reporting `safe_with_handoff: true` passes the gate and the runner receives
/// `{"handoff":"holders"}` on its close-request. Enters through the route
/// handler `routes::runners::restart_runner` (no rebuild); the restart then
/// fails at the START half, since this state has no runner exe — which is
/// past everything this test asserts.
#[cfg(unix)]
#[tokio::test]
async fn handoff_restart_route_forwards_the_intent_to_the_runner() {
    // The stand-in waits on its stdin, which the handle holds, so it lives until
    // the fake runner kills it, or the test drops it, however long the test takes.
    let child = tokio::process::Command::new("sh")
        .args(["-c", "read unused"])
        .stdin(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn stand-in runner process");
    let child_pid = child.id().expect("pid");
    let (port, seen) = spawn_fake_runner(
        r#"{"safe_to_restart": false, "safe_with_handoff": true,
            "terminal_sessions": {"count": 2}}"#,
        Some(child),
    )
    .await;
    let (state, _root) = handoff_route_state();
    register_live_named_runner(&state, "named-handoff-route", port, Some(child_pid)).await;

    let started = std::time::Instant::now();
    let status = call_restart_route(
        state,
        "named-handoff-route",
        serde_json::json!({ "handoff": true }),
    )
    .await;

    assert_ne!(
        status,
        axum::http::StatusCode::CONFLICT,
        "the gate admitted it"
    );
    let seen = seen.lock().await;
    assert_eq!(seen.len(), 1, "exactly one close-request");
    let body: serde_json::Value = serde_json::from_slice(&seen[0]).expect("JSON body");
    assert_eq!(body, serde_json::json!({ "handoff": "holders" }));
    // The stand-in exited on the close-request, so the PID wait ended well
    // inside the 30 s handoff window rather than timing out.
    assert!(
        started.elapsed() < Duration::from_secs(25),
        "took {:?}",
        started.elapsed()
    );
    assert!(!crate::process::proc_kill::pid_alive(child_pid));
}

/// Entry-level: the same request against a runner reporting
/// `safe_with_handoff: false` is refused 409, and no close-request is sent.
#[cfg(unix)]
#[tokio::test]
async fn handoff_restart_route_refuses_when_the_runner_says_unsafe() {
    let (port, seen) = spawn_fake_runner(
        r#"{"safe_to_restart": false, "safe_with_handoff": false,
            "terminal_sessions": {"count": 2}}"#,
        None,
    )
    .await;
    let (state, _root) = handoff_route_state();
    register_live_named_runner(&state, "named-handoff-refused", port, None).await;

    let status = call_restart_route(
        state,
        "named-handoff-refused",
        serde_json::json!({ "handoff": true }),
    )
    .await;

    assert_eq!(status, axum::http::StatusCode::CONFLICT);
    assert!(seen.lock().await.is_empty(), "no close-request may be sent");
}

// ---- Phase 8b: fresh_device_identity -------------------------------------

/// A fresh-identity spawn projects NO paired state: with a paired primary
/// AND a matching profile on disk, the destination stays empty and the report
/// says `fresh_device_identity`. The harness arm still copies.
#[test]
fn fresh_identity_spawn_projects_no_paired_state() {
    use crate::process::instance_root::DeviceIdentity;
    let profiles = tempfile::tempdir().unwrap();
    let primary = tempfile::tempdir().unwrap();
    std::fs::write(
        primary.path().join("paired_user.json"),
        r#"{"user_id":"op"}"#,
    )
    .unwrap();
    std::fs::write(primary.path().join("auth_tokens.enc"), b"\x01").unwrap();
    let snap = profiles.path().join("ci");
    std::fs::create_dir_all(&snap).unwrap();
    std::fs::write(snap.join("paired_user.json"), r#"{"user_id":"ci"}"#).unwrap();

    for profile in [None, Some("ci")] {
        let dest = tempfile::tempdir().unwrap();
        let report = super::apply_spawn_paired_state_for_identity(
            DeviceIdentity::Fresh,
            profile,
            profiles.path(),
            Some(primary.path()),
            dest.path(),
        )
        .expect("fresh identity never fails on paired state");
        assert_eq!(report["status"], "fresh_device_identity", "{profile:?}");
        assert_eq!(report["applied"], serde_json::json!([]));
        assert!(
            !dest.path().join("paired_user.json").exists(),
            "{profile:?}"
        );
        assert!(!dest.path().join("auth_tokens.enc").exists(), "{profile:?}");
    }

    let dest = tempfile::tempdir().unwrap();
    let report = super::apply_spawn_paired_state_for_identity(
        DeviceIdentity::Harness,
        None,
        profiles.path(),
        Some(primary.path()),
        dest.path(),
    )
    .unwrap();
    assert_eq!(report["status"], "paired");
    assert!(dest.path().join("paired_user.json").is_file());
    assert!(dest.path().join("auth_tokens.enc").is_file());
}

/// Every arm of the contradiction guard: unflagged never refuses; flagged
/// refuses a `paired_profile_id`, an `extra_env` `QONTINUI_MACHINE_ID`, and
/// names both when both are present; any other `extra_env` is fine.
#[test]
fn fresh_identity_contradictions_are_refused_with_a_typed_body() {
    use std::collections::HashMap;
    let none: HashMap<String, String> = HashMap::new();
    let mut machine = HashMap::new();
    machine.insert("QONTINUI_MACHINE_ID".to_string(), "x".to_string());
    let mut other = HashMap::new();
    other.insert("QONTINUI_API_URL".to_string(), "https://api".to_string());

    assert!(super::fresh_device_identity_conflict(false, Some("ci"), &machine).is_none());
    assert!(super::fresh_device_identity_conflict(true, None, &none).is_none());
    assert!(super::fresh_device_identity_conflict(true, None, &other).is_none());

    let body = super::fresh_device_identity_conflict(true, Some("ci"), &none).expect("refused");
    assert_eq!(body["error"], "fresh_device_identity_conflict");
    assert_eq!(
        body["conflicts_with"],
        serde_json::json!(["paired_profile_id"])
    );

    let body = super::fresh_device_identity_conflict(true, None, &machine).expect("refused");
    assert_eq!(
        body["conflicts_with"],
        serde_json::json!(["extra_env.QONTINUI_MACHINE_ID"])
    );

    let body = super::fresh_device_identity_conflict(true, Some("ci"), &machine).expect("refused");
    assert_eq!(
        body["conflicts_with"],
        serde_json::json!(["paired_profile_id", "extra_env.QONTINUI_MACHINE_ID"])
    );
    assert!(body["message"]
        .as_str()
        .unwrap()
        .contains("paired_profile_id"));

    // Case-insensitively: Windows env names are, so a lowercase key would
    // still reach the runner's `QONTINUI_MACHINE_ID` read there.
    let mut lower = HashMap::new();
    lower.insert("qontinui_machine_id".to_string(), "x".to_string());
    let body = super::fresh_device_identity_conflict(true, None, &lower).expect("refused");
    assert_eq!(
        body["conflicts_with"],
        serde_json::json!(["extra_env.qontinui_machine_id"])
    );
}

/// Both spawn bodies default the flag to false (and spawn-named's new
/// `extra_env` to empty), and accept it set.
#[test]
fn spawn_bodies_default_fresh_device_identity_to_false() {
    let t: super::SpawnTestRequest = serde_json::from_value(serde_json::json!({})).unwrap();
    assert!(!t.fresh_device_identity);
    let t: super::SpawnTestRequest =
        serde_json::from_value(serde_json::json!({"fresh_device_identity": true})).unwrap();
    assert!(t.fresh_device_identity);

    let n: super::SpawnNamedRequest =
        serde_json::from_value(serde_json::json!({"name": "v"})).unwrap();
    assert!(!n.fresh_device_identity);
    assert!(n.extra_env.is_empty());
    let n: super::SpawnNamedRequest = serde_json::from_value(serde_json::json!({
        "name": "v",
        "fresh_device_identity": true,
        "extra_env": {"QONTINUI_API_URL": "https://api.qontinui.io"},
    }))
    .unwrap();
    assert!(n.fresh_device_identity);
    assert_eq!(n.extra_env["QONTINUI_API_URL"], "https://api.qontinui.io");
}

/// An unflagged runner config serializes WITHOUT the new key, so a named
/// runner's settings entry is byte-for-byte what it was; a flagged one keeps
/// the flag across a settings round-trip (a restart re-projects nothing).
#[test]
fn runner_config_persists_the_flag_only_when_set() {
    let mut cfg = crate::config::RunnerConfig::test_primary();
    let unflagged = serde_json::to_value(&cfg).unwrap();
    assert!(
        unflagged.get("fresh_device_identity").is_none(),
        "{unflagged}"
    );
    let back: crate::config::RunnerConfig = serde_json::from_value(unflagged).unwrap();
    assert!(!back.fresh_device_identity);

    cfg.fresh_device_identity = true;
    let flagged = serde_json::to_value(&cfg).unwrap();
    assert_eq!(flagged["fresh_device_identity"], true);
    let back: crate::config::RunnerConfig = serde_json::from_value(flagged).unwrap();
    assert!(back.fresh_device_identity);
}

/// The handlers themselves need a live `SharedState`, so their wiring is
/// pinned by source: each spawn route guards the contradiction BEFORE it
/// reserves anything, threads the request flag into the `RunnerConfig` it
/// builds (the only thing the env block and the paired-state decision read),
/// and reports `device_identity`; spawn-named forwards its `extra_env`; and
/// `GET /runners` re-reads the id for a flagged runner.
#[test]
fn spawn_routes_wire_fresh_device_identity_end_to_end() {
    for sig in ["pub async fn spawn_test(", "pub async fn spawn_named("] {
        let body = fn_source(sig);
        let guard = body
            .find("fresh_device_identity_conflict(")
            .unwrap_or_else(|| panic!("{sig} must refuse the contradiction"));
        let reserve = body
            .find("state.runners.write().await")
            .unwrap_or_else(|| panic!("{sig} reserves a port under the registry lock"));
        assert!(
            guard < reserve,
            "{sig}: the guard must run before a port is reserved"
        );
        assert!(
            body.contains("fresh_device_identity: body.fresh_device_identity,"),
            "{sig} must thread the request flag into the RunnerConfig it builds"
        );
    }
    let named = fn_source("pub async fn spawn_named(");
    assert!(named.contains("extra_env: body.extra_env.clone(),"));
    let named_inner = fn_source("async fn spawn_named_inner(");
    // Whitespace removed, so the pin is the call and not rustfmt's line break.
    let sq = |text: &str| text.split_whitespace().collect::<String>();
    let dirs = "&state.config.ambient_user_dirs";
    assert!(sq(&named_inner).contains(&sq(&format!(
        "resp[\"device_identity\"] = device_identity_report({dirs}, &id)"
    ))));
    let exec = fn_source("async fn execute_spawn_build_inner(");
    assert!(sq(&exec).contains(&sq(&format!(
        "resp[\"device_identity\"] = device_identity_report({dirs}, id)"
    ))));
    assert!(exec.contains("managed.config.fresh_device_identity"));
    let list = fn_source("pub async fn list_runners(");
    assert!(sq(&list).contains(&sq(&format!(
        "entry[\"device_identity\"] = device_identity_report({dirs}, &managed.config.id)"
    ))));
}

// ── Plan `2026-10-29-supervisor-spawn-attribution-window-and-hermetic-dev-action-
//    coord` Phase 2 (PR-B): a spawn records its terminal result ────────────────

/// A state over an empty runner tree (so no runner exe resolves anywhere and no
/// test can start one), with `AmbientCoord::Ignore` from `from_args` under
/// `cfg(test)`, and a display so a Linux spawn passes its preflight.
fn state_over_an_empty_runner_tree() -> (crate::state::SharedState, TempDir) {
    let (mut config, root) = crate::config::config_over_an_empty_runner_tree();
    assert!(matches!(
        config.ambient_coord,
        crate::config::AmbientCoord::Ignore
    ));
    config.temp_runner_display = Some(":99".to_string());
    (Arc::new(crate::state::SupervisorState::new(config)), root)
}

/// Wait on the action store for `action_id`'s terminal result, as the
/// restart route tests do.
async fn await_action_result(
    state: &crate::state::SharedState,
    action_id: uuid::Uuid,
) -> crate::dev_action::ActionRunResult {
    let budget = crate::test_clock::poll_budget(Duration::from_secs(30));
    let deadline = std::time::Instant::now() + budget;
    loop {
        if let Some(rec) = state.dev_actions.read().await.get(&action_id) {
            if let Some(r) = rec.run_result() {
                return r;
            }
        }
        assert!(
            std::time::Instant::now() < deadline,
            "no terminal result was recorded for action {action_id} within {budget:?}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

use crate::dev_action::test_support::response_json as json_body;

/// T1-4. spawn-test's chokepoint records the spawn's own failure on its
/// action: a `rebuild: false` spawn over a tree with no runner exe.
#[tokio::test]
async fn spawn_test_records_a_failure_run_result_on_the_action() {
    use axum::response::IntoResponse;
    let (state, _root) = state_over_an_empty_runner_tree();
    let resp = super::spawn_test(
        axum::extract::State(state.clone()),
        axum::http::HeaderMap::new(),
        axum::Json(serde_json::json!({"async": true, "rebuild": false})),
    )
    .await
    .expect("the async path answers 202")
    .into_response();
    let (status, body) = json_body(resp).await;
    assert_eq!(status, 202, "{body}");
    let action_id: uuid::Uuid = body["action_id"]
        .as_str()
        .expect("the 202 names its action")
        .parse()
        .expect("a uuid");

    let run = await_action_result(&state, action_id).await;
    assert!(run.is_failure(), "{run:?}");
    assert!(
        run.reason()
            .is_some_and(|r| r.contains("Runner binary not found")),
        "{run:?}"
    );
}

/// The synchronous spawn-test answers with the outcome the exec future stored,
/// not the async 202's body, so it is pinned apart from that 202: the failed
/// spawn's body still names the action and carries what the mint said about
/// coord's answer.
#[tokio::test]
async fn synchronous_spawn_test_failure_carries_its_action_fields() {
    use axum::response::IntoResponse;
    let (state, _root) = state_over_an_empty_runner_tree();
    let resp = super::spawn_test(
        axum::extract::State(state.clone()),
        axum::http::HeaderMap::new(),
        axum::Json(serde_json::json!({"rebuild": false})),
    )
    .await
    .expect("the synchronous path renders the stored outcome")
    .into_response();
    let (status, body) = json_body(resp).await;
    assert!(status >= 400, "{status} {body}");
    crate::dev_action::test_support::assert_the_ack_carries_its_action_fields(&body);
    assert_eq!(
        body["action_id"],
        only_action(&state).await.action_id.to_string()
    );
}

/// `GET /build/{id}/status` serves the body the synchronous call would have
/// returned, so the outcome an async spawn-test stored carries the action fields
/// its 202 did.
#[tokio::test]
async fn async_spawn_test_stored_outcome_carries_its_action_fields() {
    use axum::response::IntoResponse;
    let (state, _root) = state_over_an_empty_runner_tree();
    let resp = super::spawn_test(
        axum::extract::State(state.clone()),
        axum::http::HeaderMap::new(),
        axum::Json(serde_json::json!({"async": true, "rebuild": false})),
    )
    .await
    .expect("the async path answers 202")
    .into_response();
    let (status, ack) = json_body(resp).await;
    assert_eq!(status, 202, "{ack}");
    let submission_id: uuid::Uuid = ack["submission_id"]
        .as_str()
        .expect("the 202 names its submission")
        .parse()
        .expect("a uuid");

    let submission = state
        .build_submissions
        .get(&submission_id)
        .await
        .expect("the submission is stored");
    // `await_terminal` never gives up on its own.
    let budget = crate::test_clock::poll_budget(Duration::from_secs(30));
    tokio::time::timeout(
        budget,
        crate::build_submissions::await_terminal(&submission),
    )
    .await
    .unwrap_or_else(|_| panic!("the spawn did not reach a terminal state within {budget:?}"));
    let outcome = submission
        .read()
        .await
        .spawn
        .clone()
        .expect("a terminal spawn submission stores its outcome");

    assert!(outcome.http_status >= 400, "{}", outcome.body);
    crate::dev_action::test_support::assert_the_ack_carries_its_action_fields(&outcome.body);
    assert_eq!(outcome.body["action_id"], ack["action_id"]);
    assert_eq!(outcome.body["outcome_url"], ack["outcome_url"]);
}

/// T1-5. spawn-named records its failure on its action too, and its failed
/// response now names that action so the caller can reach the verdict.
#[tokio::test]
async fn spawn_named_records_a_failure_run_result_on_the_action() {
    let (state, _root) = state_over_an_empty_runner_tree();
    let request: super::SpawnNamedRequest =
        serde_json::from_value(serde_json::json!({"name": "pr-b", "rebuild": false}))
            .expect("a spawn-named body");
    let resp = super::spawn_named(
        axum::extract::State(state.clone()),
        axum::http::HeaderMap::new(),
        axum::Json(request),
    )
    .await
    .expect("spawn-named renders its failure");
    let (status, body) = json_body(resp).await;
    assert!(status >= 400, "{status} {body}");
    crate::dev_action::test_support::assert_the_ack_carries_its_action_fields(&body);
    let action_id = body["action_id"]
        .as_str()
        .expect("the failed response names its action");

    let recent = state.dev_actions.read().await.recent(10);
    let record = recent
        .first()
        .cloned()
        .expect("spawn-named mints a dev-action");
    assert_eq!(record.action_id.to_string(), action_id);
    let run = record
        .run_result()
        .expect("the failure is recorded before the response");
    assert!(run.is_failure(), "{run:?}");
    assert!(
        run.reason()
            .is_some_and(|r| r.contains("Runner binary not found")),
        "{run:?}"
    );
    assert!(
        state
            .runners
            .read()
            .await
            .keys()
            .all(|id| !id.starts_with("named-")),
        "the failed spawn left its reservation behind"
    );
}

/// T1-10 (D4). The probe stores a startup panic of the runner's newest spawn
/// however long the probe ran, by its pid, and not another process's.
#[tokio::test]
async fn probe_stores_a_panic_from_this_spawn_however_long_the_probe_ran() {
    for (header_pid, stored) in [(4242u32, true), (4343u32, false)] {
        let (state, root) = state_over_an_empty_runner_tree();
        let dead_port = crate::test_ports::reserve_refused_port();
        let id = "test-probe-panic";
        let mut config = crate::config::RunnerConfig::test_primary();
        config.id = id.to_string();
        config.port = dead_port;
        config.kind = super::RunnerKind::Temp { id: id.to_string() };
        let managed = Arc::new(crate::state::ManagedRunner::new(config, false));
        state
            .runners
            .write()
            .await
            .insert(id.to_string(), managed.clone());

        let now = chrono::Utc::now();
        managed
            .recent_spawns
            .write()
            .await
            .push(crate::state::SpawnMarker::new(
                now - chrono::Duration::seconds(95),
                Some(4242),
                None,
                None,
            ));
        let dir = root.path().join("instance-logs");
        fs::create_dir_all(&dir).unwrap();
        let stamp = (now - chrono::Duration::seconds(90))
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, false);
        fs::write(
            crate::process::panic_log::resolve_panic_log_path(Some(&dir)),
            format!(
                "[{stamp}] PANIC runner-id={id} pid={header_pid} version=1.0.0\n\
                 location: src/main.rs:10:5\n\
                 thread: main\n\
                 payload:\n\
                 the boot panicked before its API bound\n\
                 \n\
                 backtrace:\n\
                 0: qontinui_runner::main\n"
            ),
        )
        .unwrap();
        *managed.panic_log_dir.write().await = Some(dir);

        match probe_runner_health(&state, id, dead_port, 50, None).await {
            ProbeOutcome::Failed { recent_panic, .. } => {
                assert_eq!(
                    recent_panic.is_some(),
                    stored,
                    "header pid {header_pid}: {recent_panic:?}"
                );
            }
            ProbeOutcome::Healthy { .. } => panic!("nothing answers on {dead_port}"),
        }
        assert_eq!(
            managed.recent_panic.read().await.is_some(),
            stored,
            "header pid {header_pid}"
        );
    }
}

// ── Plan `2026-10-29-supervisor-spawn-attribution-window-and-hermetic-dev-action-
//    coord` Phase 4 (PR-D): a spawn keeps its evidence until its window closes ──

/// Write `<dir>/runner-panic.log` in the runner's format, its header naming
/// `pid` and dated `at`, and return the panic as the supervisor parses it.
fn write_runner_panic(
    dir: &std::path::Path,
    runner_id: &str,
    pid: u32,
    at: chrono::DateTime<chrono::Utc>,
    payload: &str,
) -> crate::process::panic_log::RecentPanic {
    fs::create_dir_all(dir).unwrap();
    let path = crate::process::panic_log::resolve_panic_log_path(Some(dir));
    let stamp = at.to_rfc3339_opts(chrono::SecondsFormat::Millis, false);
    fs::write(
        &path,
        format!(
            "[{stamp}] PANIC runner-id={runner_id} pid={pid} version=1.0.0\n\
             location: src/main.rs:10:5\n\
             thread: main\n\
             payload:\n\
             {payload}\n\
             \n\
             backtrace:\n\
             0: qontinui_runner::main\n"
        ),
    )
    .unwrap();
    crate::process::panic_log::parse_panic_file(&path).expect("the fixture parses")
}

/// T4-1 (D14). spawn-test's probe fails and stores the boot panic of pid P,
/// dated before the stop request; the stop is latched; the child exits non-zero
/// with a teardown panic of pid P in the file, dated after the request, which
/// the exit monitor also stores and attaches. With no run result the watcher
/// still attributes `DEV-PANIC-STARTUP` with the BOOT panic's excerpt: the probe
/// attached it to the spawn's ring entry, and the watcher reads that first.
#[tokio::test]
async fn a_boot_panic_survives_the_teardown_panic_that_overwrote_the_log() {
    use crate::dev_action::attribution::{
        spawn_attribution_watcher_with_timing, AttributionTargets, WindowTiming,
    };
    use crate::dev_action::{ActionKind, ActionRecord};

    const P: u32 = 4242;
    let (state, root) = state_over_an_empty_runner_tree();
    let dead_port = crate::test_ports::reserve_refused_port();
    let id = "test-boot-panic-kept";
    let mut config = crate::config::RunnerConfig::test_primary();
    config.id = id.to_string();
    config.port = dead_port;
    config.kind = super::RunnerKind::Temp { id: id.to_string() };
    let managed = Arc::new(crate::state::ManagedRunner::new(config, false));
    state
        .runners
        .write()
        .await
        .insert(id.to_string(), managed.clone());

    let record = Arc::new(ActionRecord::new(
        ActionKind::Build,
        None,
        "test".to_string(),
        &[],
    ));
    let spawned_at = record.started_at + chrono::Duration::milliseconds(1);
    managed
        .recent_spawns
        .write()
        .await
        .push(crate::state::SpawnMarker::new(
            spawned_at,
            Some(P),
            None,
            Some(record.action_id),
        ));
    let dir = root.path().join("instance-logs");
    *managed.panic_log_dir.write().await = Some(dir.clone());
    write_runner_panic(
        &dir,
        id,
        P,
        record.started_at + chrono::Duration::milliseconds(2),
        "the boot panicked before its API bound",
    );

    match probe_runner_health(&state, id, dead_port, 50, None).await {
        ProbeOutcome::Failed { recent_panic, .. } => {
            assert!(recent_panic.is_some(), "the probe stored no boot panic")
        }
        ProbeOutcome::Healthy { .. } => panic!("nothing answers on {dead_port}"),
    }

    // The stop is latched, then the child exits non-zero with a teardown
    // panic, which overwrites the file and, as the exit monitor does on an
    // exit that is not clean, the stored and exit-attached copies.
    let requested_at = chrono::Utc::now();
    let teardown = write_runner_panic(
        &dir,
        id,
        P,
        requested_at + chrono::Duration::milliseconds(1),
        "cannot move state from Destroyed",
    );
    let exited_at = requested_at + chrono::Duration::milliseconds(2);
    {
        let mut ring = managed.recent_spawns.write().await;
        assert!(ring.stamp_exit(spawned_at, exited_at, Some(requested_at)));
        assert!(ring.attach_exit_panic(spawned_at, teardown.clone()));
    }
    *managed.recent_panic.write().await = Some(teardown);

    spawn_attribution_watcher_with_timing(
        state.clone(),
        record.clone(),
        AttributionTargets {
            managed: Some(managed.clone()),
            runner_id: None,
        },
        WindowTiming {
            tail: Duration::from_millis(10),
            backstop: Duration::from_millis(300),
        },
    );
    let budget = crate::test_clock::poll_budget(Duration::from_secs(30));
    let deadline = std::time::Instant::now() + budget;
    let outcome = loop {
        if let Some(o) = record.outcome.read().ok().and_then(|g| g.clone()) {
            break o;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the watcher folded no outcome in within {budget:?}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    assert!(
        record.run_result().is_none(),
        "the action recorded a result"
    );
    assert_eq!(outcome.signatures, ["DEV-PANIC-STARTUP"]);
    assert_eq!(
        outcome.evidence_ref.as_deref(),
        Some("panic: the boot panicked before its API bound")
    );
}

/// T4-2 (D15). `POST /runners/{id}/stop` keeps the stopped spawn's early-log
/// file, and the max-age sweep's prune keeps a file younger than the longest
/// attribution backstop (2 h) and removes one older than that plus its margin.
#[tokio::test]
async fn a_stopped_spawns_early_log_outlives_the_longest_window() {
    let (state, root) = state_over_an_empty_runner_tree();
    let id = "named-early-log-kept";
    // A port nothing holds, so the stop confirms at once.
    let port = crate::test_ports::unheld_port();
    let config = crate::config::RunnerConfig {
        id: id.to_string(),
        name: format!("Runner {id}"),
        port,
        kind: super::RunnerKind::Named {
            name: id.to_string(),
        },
        protected: false,
        server_mode: false,
        restate_ingress_port: None,
        restate_admin_port: None,
        restate_service_port: None,
        external_restate_admin_url: None,
        external_restate_ingress_url: None,
        extra_env: Default::default(),
        fresh_device_identity: false,
    };
    let managed = Arc::new(crate::state::ManagedRunner::new(config, false));
    state
        .runners
        .write()
        .await
        .insert(id.to_string(), managed.clone());
    let early_log = root.path().join("named-early-log-kept-spawn.log");
    fs::write(&early_log, "INFO early boot output\n").unwrap();
    *managed.early_log_path.write().await = Some(early_log.clone());

    if let Err(e) = super::stop_runner(
        axum::extract::State(state.clone()),
        axum::extract::Path(id.to_string()),
        crate::routes::optional_json::OptionalJson(None),
    )
    .await
    {
        panic!("a dead, unprotected runner stops: {e:?}");
    }
    assert!(
        early_log.exists(),
        "the stop deleted the stopped spawn's early log"
    );

    let dir = root.path().join("spawn-logs");
    fs::create_dir_all(&dir).unwrap();
    let now = std::time::SystemTime::now();
    let aged = |name: &str, age: Duration| {
        let path = dir.join(name);
        fs::write(&path, "INFO a line\n").unwrap();
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(now - age)
            .unwrap();
        path
    };
    let young = aged("test-young.log", Duration::from_secs(119 * 60));
    // Past the 2 h backstop but inside its 30 min margin: kept.
    let in_margin = aged("test-in-margin.log", Duration::from_secs(140 * 60));
    let old = aged("test-old.log", Duration::from_secs(3 * 60 * 60));
    assert_eq!(
        crate::process::early_log::prune_stale_early_logs(
            &dir,
            now,
            &std::collections::HashSet::new()
        ),
        1
    );
    assert!(
        young.exists(),
        "a file inside the longest window was pruned"
    );
    assert!(
        in_margin.exists(),
        "a file past the backstop but inside the retention margin was pruned"
    );
    assert!(!old.exists(), "a file past the retention was kept");

    // The sweep loop cannot be driven from a test: pin that it prunes.
    let manager = fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("src")
            .join("process")
            .join("manager.rs"),
    )
    .unwrap()
    .replace("\r\n", "\n");
    let sweep = crate::source_scan::fn_body(
        production_span(&manager),
        "pub async fn reap_stale_test_runners(",
    )
    .expect("the sweep exists");
    assert!(sweep.contains("prune_early_logs(&state,"));
    assert!(sweep.contains("early_log_dir_path()"));
    // And the spawn writes where the sweep prunes: the start funnel's body, which
    // `start_managed_runner` runs on its own task.
    let writer = crate::source_scan::fn_body(
        production_span(&manager),
        "async fn start_holding_the_lifecycle_lock(",
    )
    .expect("the start funnel exists");
    assert!(writer.contains("early_log::early_log_dir()"));
    let prune =
        crate::source_scan::fn_body(production_span(&manager), "async fn prune_early_logs(")
            .expect("the sweep's prune exists");
    assert!(prune.contains("prune_stale_early_logs("));
}

/// A spawn-test build that panics still names the runner it reserved, so a
/// caller can follow or stop a process that may already be running, and frees
/// its dedup key, so `GET /runners/spawn-test/in-flight` stops listing it and the
/// next request starts a fresh build. Every other outcome passes through
/// untouched and frees the key too.
#[tokio::test]
async fn a_panicked_spawn_build_names_its_runner_and_frees_its_key() {
    let root = tempfile::tempdir().unwrap();
    let state = make_state_at(root.path());
    let key = crate::state::SpawnDedupKey {
        requester_id: "agent-1".to_string(),
        build_target: "origin_main".to_string(),
    };
    let claim_in_flight = |submission_id: uuid::Uuid| {
        let (state, key) = (state.clone(), key.clone());
        async move {
            match state.claim_spawn_build(Some(key)).await {
                crate::state::SpawnTicket::Claim(claim) => {
                    claim.commit(crate::state::SpawnInflight {
                        submission_id,
                        runner_id: "test-abc".to_string(),
                        port: 9877,
                        action: crate::dev_action::test_support::minted_action(),
                    })
                }
                crate::state::SpawnTicket::Join(_) => panic!("the key was still held"),
            }
            assert_eq!(state.spawn_inflight_snapshot(None).await.len(), 1);
            let release_id = std::sync::OnceLock::new();
            release_id.set(submission_id).unwrap();
            release_id
        }
    };

    // Both builds read the index, so a key freed before the build finished
    // fails them: as a panic with another message, or as a 500 for the 502.
    let held_during_the_build = || {
        let state = state.clone();
        async move { assert_eq!(state.spawn_inflight_snapshot(None).await.len(), 1) }
    };

    let release_id = claim_in_flight(uuid::Uuid::new_v4()).await;
    let (status, body, stderr_tail) = super::finish_spawn_build(
        &state,
        async {
            held_during_the_build().await;
            if true {
                panic!("the build blew up");
            }
            (
                axum::http::StatusCode::OK,
                serde_json::json!({}),
                Vec::new(),
            )
        },
        "test-abc",
        9877,
        Some(key.clone()),
        &release_id,
    )
    .await;
    assert!(
        state.spawn_inflight_snapshot(None).await.is_empty(),
        "a panicked build is still listed in flight"
    );
    assert_eq!(status, 500);
    assert_eq!(body["status"], "panicked");
    assert_eq!(
        body["error"],
        "the submission's task panicked: the build blew up"
    );
    assert_eq!(body["id"], "test-abc");
    assert_eq!(body["port"], 9877);
    assert_eq!(body["logs_url"], "/runners/test-abc/logs");
    assert_eq!(body["stop_url"], "/runners/test-abc/stop");
    let obj = body.as_object().expect("the body is an object");
    assert!(obj.contains_key("build_slot_id"), "{body}");
    assert_eq!(obj["build_slot_id"], serde_json::Value::Null);
    assert!(stderr_tail.is_empty());

    let release_id = claim_in_flight(uuid::Uuid::new_v4()).await;
    let (status, body, stderr_tail) = super::finish_spawn_build(
        &state,
        async {
            held_during_the_build().await;
            (
                axum::http::StatusCode::BAD_GATEWAY,
                serde_json::json!({"error": "cargo failed"}),
                vec!["error[E0277]".to_string()],
            )
        },
        "test-abc",
        9877,
        Some(key.clone()),
        &release_id,
    )
    .await;
    assert!(state.spawn_inflight_snapshot(None).await.is_empty());
    assert_eq!(status, 502);
    assert_eq!(body, serde_json::json!({"error": "cargo failed"}));
    assert_eq!(stderr_tail, ["error[E0277]"]);

    let handler = crate::source_scan::fn_body(
        production_span(include_str!("../runners.rs")),
        "pub async fn spawn_test(",
    )
    .expect("spawn_test exists");
    for wiring in [
        "finish_spawn_build(",
        "release_key,",
        "&exec_release_id,",
        "release_id.set(submission_id)",
    ] {
        assert!(
            handler.contains(wiring),
            "spawn_test's exec future must finish through the catch and the release: {wiring}"
        );
    }
    // Inverted, a fast build would miss its release: the claim publishes the entry.
    assert!(
        handler.find("release_id.set(submission_id)") < handler.find("spawn_claim.commit("),
        "the id must be in its cell before the claim publishes the entry"
    );
}

// ── Plan `2026-11-03-supervisor-dev-action-residuals-coord-resolvers-restart-
//    door-and-pre-fix-ledger-rows` Phase 1 (D2): every lifecycle door mints ──

/// An unprotected named runner on a port nothing holds, registered in a state
/// over an empty runner tree: the readiness gate skips it
/// (`runner_not_protected`), nothing is listening to stop, and every start fails
/// at exe resolution, so a door driven against it runs to its failure without
/// touching a process. An unheld port and not a refused one, because a start's
/// port guard bind-probes it.
async fn register_dead_unprotected_named_runner(
    state: &crate::state::SharedState,
    id: &str,
) -> Arc<crate::state::ManagedRunner> {
    let config = crate::config::RunnerConfig {
        id: id.to_string(),
        name: format!("Runner {id}"),
        port: crate::test_ports::unheld_port(),
        kind: qontinui_types::wire::runner_kind::RunnerKind::Named {
            name: id.to_string(),
        },
        protected: false,
        ..crate::config::RunnerConfig::test_primary()
    };
    let managed = Arc::new(crate::state::ManagedRunner::new(config, false));
    state
        .runners
        .write()
        .await
        .insert(id.to_string(), managed.clone());
    managed
}

/// The one action a door minted: the only record in the store.
async fn only_action(state: &crate::state::SharedState) -> Arc<crate::dev_action::ActionRecord> {
    let recent = state.dev_actions.read().await.recent(10);
    assert_eq!(
        recent.len(),
        1,
        "exactly one action is minted per door call"
    );
    recent[0].clone()
}

/// `POST /runners/{id}/restart` without a rebuild mints a `restart` trial on
/// the named runner, the restart's failure lands on it as `Errored` with the
/// start's own error rather than closing `Confirmed`, and the failed response
/// names the action. An id naming no runner mints nothing, so its 404 has no
/// action to name.
#[tokio::test]
async fn per_runner_restart_mints_restart_and_records_errored_on_failure() {
    use axum::response::IntoResponse;
    let (state, _root) = state_over_an_empty_runner_tree();
    let id = "named-d2-restart";
    register_dead_unprotected_named_runner(&state, id).await;
    let request = || -> super::RestartRunnerRequest {
        serde_json::from_value(serde_json::json!({ "rebuild": false })).expect("request")
    };

    let resp = super::restart_runner(
        axum::extract::State(state.clone()),
        axum::extract::Path(id.to_string()),
        axum::Json(request()),
    )
    .await
    .expect("the failed restart renders its action")
    .into_response();
    let (status, body) = json_body(resp).await;
    assert!(status >= 400, "{status} {body}");
    crate::dev_action::test_support::assert_the_ack_carries_its_action_fields(&body);

    let record = only_action(&state).await;
    assert_eq!(body["action_id"], record.action_id.to_string());
    assert_eq!(record.kind(), crate::dev_action::ActionKind::Restart);
    assert!(
        record.params_digest.contains(&format!("runner={id}")),
        "{}",
        record.params_digest
    );
    match record.run_result() {
        Some(crate::dev_action::ActionRunResult::Errored { reason }) => {
            assert_eq!(body["error"], reason, "the restart's own error")
        }
        other => panic!("expected Errored, got {other:?}"),
    }

    let missing = super::restart_runner(
        axum::extract::State(state.clone()),
        axum::extract::Path("no-such-runner".to_string()),
        axum::Json(request()),
    )
    .await
    .expect_err("no such runner");
    assert!(
        matches!(missing, crate::error::SupervisorError::RunnerNotFound(_)),
        "{missing}"
    );
    assert_eq!(state.dev_actions.read().await.recent(10).len(), 1);
}

/// `POST /runners/{id}/restart {"rebuild": true}` mints a `build` trial before
/// it submits the detached build, names it in the 202, and the detached task
/// records the build's failure on it. An id naming no runner mints nothing and
/// says so with a `null`.
#[tokio::test]
async fn per_runner_restart_rebuild_202_carries_action_id() {
    let (state, _root) = state_over_an_empty_runner_tree();
    let id = "named-d2-rebuild";
    register_dead_unprotected_named_runner(&state, id).await;

    let body = restart_202_body(&state, id, false).await;
    let action_id: uuid::Uuid = body["action_id"]
        .as_str()
        .unwrap_or_else(|| panic!("the 202 names its action: {body}"))
        .parse()
        .expect("a uuid");
    assert_eq!(body["outcome_url"], format!("/actions/{action_id}/outcome"));
    crate::dev_action::test_support::assert_the_ack_carries_its_action_fields(&body);
    let record = only_action(&state).await;
    assert_eq!(record.action_id, action_id);
    assert_eq!(record.kind(), crate::dev_action::ActionKind::Build);

    // The closed pool fails the detached build; that reaches the action as the
    // build's own error, not as the guard's drop record (also `Errored`).
    let run = await_action_result(&state, action_id).await;
    assert!(run.is_failure(), "{run:?}");
    match &run {
        crate::dev_action::ActionRunResult::Errored { reason } => assert!(
            !reason.starts_with(crate::dev_action::record::ACTION_ABANDONED),
            "the trial carries the abandoned-guard record, not the build's error: {reason}"
        ),
        other => panic!("expected the build's Errored, got {other:?}"),
    }

    let unknown = restart_202_body(&state, "no-such-runner", false).await;
    assert!(unknown["action_id"].is_null(), "{unknown}");
    assert_eq!(
        state.dev_actions.read().await.recent(10).len(),
        1,
        "an unknown id mints nothing"
    );
}

/// `POST /runners/{id}/start` mints a `spawn` trial on the named runner,
/// records the start's failure on it, and names it in the failed response.
#[tokio::test]
async fn per_runner_start_mints_spawn() {
    use axum::response::IntoResponse;
    let (state, _root) = state_over_an_empty_runner_tree();
    let id = "named-d2-start";
    register_dead_unprotected_named_runner(&state, id).await;

    let resp = super::start_runner(
        axum::extract::State(state.clone()),
        axum::extract::Path(id.to_string()),
        axum::extract::Query(crate::routes::runner::StartWaitQuery { wait: false }),
    )
    .await
    .expect("the failed start renders its action")
    .into_response();
    let (status, body) = json_body(resp).await;
    assert!(status >= 400, "{status} {body}");
    crate::dev_action::test_support::assert_the_ack_carries_its_action_fields(&body);

    let record = only_action(&state).await;
    assert_eq!(body["action_id"], record.action_id.to_string());
    assert_eq!(record.kind(), crate::dev_action::ActionKind::Spawn);
    match record.run_result() {
        Some(crate::dev_action::ActionRunResult::Errored { reason }) => {
            assert_eq!(body["error"], reason, "the start's own error")
        }
        other => panic!("expected Errored, got {other:?}"),
    }

    // An unknown id is a 404 before anything is minted.
    let missing = super::start_runner(
        axum::extract::State(state.clone()),
        axum::extract::Path("no-such-runner".to_string()),
        axum::extract::Query(crate::routes::runner::StartWaitQuery { wait: false }),
    )
    .await
    .expect_err("no such runner");
    assert!(
        matches!(missing, crate::error::SupervisorError::RunnerNotFound(_)),
        "{missing}"
    );
    assert_eq!(state.dev_actions.read().await.recent(10).len(), 1);
}

/// `POST /runners/{id}/start` on a runner that is already up records its
/// `spawn` trial `Refused`: the start refused before it touched anything, so
/// the trial is a refusal and not a failed start. The 409 names the trial.
#[tokio::test]
async fn per_runner_start_on_a_running_runner_records_refused() {
    use axum::response::IntoResponse;
    let (state, _root) = state_over_an_empty_runner_tree();
    let id = "named-d2-start-running";
    let managed = register_dead_unprotected_named_runner(&state, id).await;
    managed.runner.write().await.running = true;

    let resp = super::start_runner(
        axum::extract::State(state.clone()),
        axum::extract::Path(id.to_string()),
        axum::extract::Query(crate::routes::runner::StartWaitQuery { wait: false }),
    )
    .await
    .expect("the refused start renders its action")
    .into_response();
    let (status, body) = json_body(resp).await;
    let refusal = crate::error::SupervisorError::RunnerAlreadyRunning.to_string();
    assert_eq!(status, 409, "{body}");
    assert_eq!(body["error"], refusal, "{body}");
    crate::dev_action::test_support::assert_the_ack_carries_its_action_fields(&body);

    let record = only_action(&state).await;
    assert_eq!(body["action_id"], record.action_id.to_string());
    assert_eq!(record.kind(), crate::dev_action::ActionKind::Spawn);
    assert_eq!(
        record.run_result(),
        Some(crate::dev_action::ActionRunResult::Refused { reason: refusal })
    );
}

/// A runner that started and never bound its port is a 503 from a door that
/// minted, and that action's watcher is what reads why. The two doors share this
/// response; reaching it through either needs a real runner start.
#[tokio::test]
async fn unhealthy_after_start_response_names_its_action() {
    let (state, _root) = state_over_an_empty_runner_tree();
    let id = "named-unhealthy-after-start";
    let managed = register_dead_unprotected_named_runner(&state, id).await;
    let minted = crate::dev_action::mint_action(
        &state,
        crate::dev_action::ActionKind::Spawn,
        "unhealthy".to_string(),
        None,
        crate::dev_action::AttributionTargets::for_runner(managed),
        None,
    )
    .await;

    let resp = crate::routes::runner::unhealthy_after_start_response(
        id,
        crate::process::health_probe::HealthProbeFailure {
            elapsed_ms: 1234,
            ended: crate::process::health_probe::HealthWaitEnd::BudgetSpent,
            recent_logs: vec!["ERROR boot failed".to_string()],
        },
        &minted,
    );
    let (status, body) = json_body(resp).await;

    assert_eq!(status, 503, "{body}");
    assert_eq!(body["error"], "runner_unhealthy_after_start", "{body}");
    assert_eq!(body["runner_id"], id, "{body}");
    assert_eq!(body["elapsed_ms"], 1234, "{body}");
    assert_eq!(body["ended"], "budget_spent", "{body}");
    crate::dev_action::test_support::assert_the_ack_carries_its_action_fields(&body);
    assert_eq!(body["action_id"], minted.record.action_id.to_string());
}

/// A rebuild-and-restart of a non-primary runner names its `build` trial in
/// the 202; the primary and an unknown id, which the detached task refuses,
/// mint nothing. The handler is not awaited past its return (see
/// [`rebuild_and_restart_202_body`]).
#[tokio::test]
async fn rebuild_and_restart_202_carries_action_id_only_when_a_build_can_run() {
    let tmp = TempDir::new().expect("tempdir");
    let state = make_state_at(tmp.path());
    let id = "named-d2-rar";
    register_dead_unprotected_named_runner(&state, id).await;

    let body = rebuild_and_restart_202_body(&state, id).await;
    crate::dev_action::test_support::assert_the_ack_carries_its_action_fields(&body);
    let action_id = body["action_id"]
        .as_str()
        .unwrap_or_else(|| panic!("the 202 names its action: {body}"))
        .to_string();
    let record = only_action(&state).await;
    assert_eq!(record.action_id.to_string(), action_id);
    assert_eq!(record.kind(), crate::dev_action::ActionKind::Build);

    let primary_id = state
        .get_primary()
        .await
        .expect("primary")
        .config
        .id
        .clone();
    for refused in [primary_id.as_str(), "no-such-runner"] {
        let body = rebuild_and_restart_202_body(&state, refused).await;
        assert!(body["action_id"].is_null(), "{refused}: {body}");
    }
    assert_eq!(state.dev_actions.read().await.recent(10).len(), 1);
}

/// `GET /runners/{id}/early-log` answers each of its outcomes with its own
/// shape. The file-not-found 404 is the one #266 changed: since the max-age
/// sweep prunes early logs, it names that retention (`retention_secs`) so a
/// pruned file is distinguishable from a lost one. Pinned beside it: an
/// unknown id, a registered runner with no captured path, and a file under
/// the tail cap. The other arms are in
/// [`early_log_route_reads_the_stopped_cache_and_survives_bad_files`].
#[tokio::test]
async fn early_log_route_names_each_outcome() {
    let call = early_log_call;

    let state = make_state();
    let primary = crate::config::RunnerConfig::test_primary().id;
    let managed = state
        .get_runner(&primary)
        .await
        .expect("primary registered");

    // Unknown id: neither live nor in the stopped cache.
    let (status, body) = call(&state, "no-such-runner").await;
    assert_eq!(status, 404);
    assert_eq!(body["error"], "runner_not_found");

    // Registered, but no early log was ever captured: no retention claim.
    *managed.early_log_path.write().await = None;
    let (status, body) = call(&state, &primary).await;
    assert_eq!(status, 404);
    assert_eq!(body["error"], "early_log_unavailable");
    assert!(body.get("retention_secs").is_none());

    // A captured path whose file is gone: names the prune and its retention.
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("early.log");
    *managed.early_log_path.write().await = Some(path.clone());
    let (status, body) = call(&state, &primary).await;
    assert_eq!(status, 404);
    assert_eq!(body["error"], "early_log_unavailable");
    let retention = crate::process::early_log::EARLY_LOG_RETENTION.as_secs();
    assert_eq!(body["retention_secs"], serde_json::json!(retention));
    let reason = body["reason"].as_str().expect("reason is a string");
    assert!(reason.contains("max-age sweep prunes"), "{reason}");
    assert!(reason.contains(&format!("{retention} s")), "{reason}");

    // The file exists: 200 with its content, untruncated.
    fs::write(&path, "boot line\n").unwrap();
    let (status, body) = call(&state, &primary).await;
    assert_eq!(status, 200);
    assert_eq!(body["content"], "boot line\n");
    assert_eq!(body["size_bytes"], 10);
    assert_eq!(body["truncated"], false);
}

/// Call `GET /runners/{id}/early-log` and return its status and JSON body.
async fn early_log_call(state: &crate::state::SharedState, id: &str) -> (u16, serde_json::Value) {
    use axum::extract::{Path, State};
    let resp = super::runner_early_log(State(state.clone()), Path(id.to_string())).await;
    let status = resp.status().as_u16();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("collect body");
    (status, serde_json::from_slice(&bytes).expect("JSON body"))
}

/// The arms of `GET /runners/{id}/early-log` that
/// [`early_log_route_names_each_outcome`] leaves out: a runner found only in
/// the stopped cache, a read error other than NotFound, a file that does not
/// decode as UTF-8, and a file past the 1 MB response cap whose cut lands
/// inside a multi-byte character.
#[tokio::test]
async fn early_log_route_reads_the_stopped_cache_and_survives_bad_files() {
    let state = make_state();
    let primary = crate::config::RunnerConfig::test_primary().id;
    let managed = state
        .get_runner(&primary)
        .await
        .expect("primary registered");
    let tmp = TempDir::new().unwrap();

    // A runner gone from the registry is served from the stopped cache.
    let stopped_id = "named-early-log-stopped";
    let stopped_log = tmp.path().join("stopped-early.log");
    fs::write(&stopped_log, "stopped boot\n").unwrap();
    let mut snapshot = crate::process::stopped_cache::snapshot_from_managed(
        &state.config.ambient_user_dirs,
        &managed,
        Some(1),
        crate::process::stopped_cache::StopReason::GracefulStop,
    )
    .await;
    snapshot.id = stopped_id.to_string();
    snapshot.early_log_path = Some(stopped_log.clone());
    state
        .stopped_runners
        .write()
        .await
        .insert(stopped_id.to_string(), snapshot);
    assert!(state.get_runner(stopped_id).await.is_none());
    let (status, body) = early_log_call(&state, stopped_id).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["runner_id"], stopped_id);
    assert_eq!(body["content"], "stopped boot\n");

    // A read that fails for any reason but NotFound: 404 with the error, and
    // no retention claim, since nothing was pruned. A directory fails the read
    // on every platform without being NotFound.
    let dir_path = tmp.path().join("a-directory");
    fs::create_dir(&dir_path).unwrap();
    *managed.early_log_path.write().await = Some(dir_path);
    let (status, body) = early_log_call(&state, &primary).await;
    assert_eq!(status, 404);
    assert_eq!(body["error"], "early_log_unavailable");
    let reason = body["reason"].as_str().expect("reason is a string");
    assert!(reason.starts_with("read failed: "), "{reason}");
    assert!(body.get("retention_secs").is_none(), "{body}");

    // A file that starts mid-character (what an older writer's in-place
    // truncation could leave) is served, lossily, rather than refused.
    let path = tmp.path().join("early.log");
    let mut bytes = vec![0x82, 0xAC];
    bytes.extend_from_slice(b"panic line\n");
    fs::write(&path, &bytes).unwrap();
    *managed.early_log_path.write().await = Some(path.clone());
    let (status, body) = early_log_call(&state, &primary).await;
    assert_eq!(status, 200, "{body}");
    let content = body["content"].as_str().expect("content is a string");
    // Each orphaned byte decodes to U+FFFD; `size_bytes` still reports the
    // file on disk (13 bytes), not the longer decoded string (17).
    assert_eq!(content, "\u{FFFD}\u{FFFD}panic line\n");
    assert_eq!(body["size_bytes"], 13);

    // Past the cap: the last cap bytes, snapped forward off a split character.
    // "é" is 2 bytes; with cap - 1 bytes after it, the cut lands between them.
    let cap = super::EARLY_LOG_RESPONSE_BYTE_CAP;
    let big = format!("{}é{}", "a".repeat(10), "b".repeat(cap - 1));
    fs::write(&path, &big).unwrap();
    let (status, body) = early_log_call(&state, &primary).await;
    assert_eq!(status, 200);
    assert_eq!(body["truncated"], true);
    assert_eq!(body["size_bytes"], big.len());
    let content = body["content"].as_str().expect("content is a string");
    assert_eq!(content.len(), cap - 1);
    assert!(content.bytes().all(|b| b == b'b'));
}

// ── A spawn-named client that hangs up must not change what happens to the runner ──

/// Poll `fut` once per step until `ready` holds, then drop it: the client hanging up.
/// Returns `false` when the future finished first, which the caller decides the
/// meaning of; panics when `ready` never holds.
#[cfg(unix)]
async fn hang_up_once<F, R, Fut>(fut: F, mut ready: R, what: &str) -> bool
where
    F: std::future::Future,
    R: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let mut fut = Box::pin(fut);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    loop {
        if futures::poll!(fut.as_mut()).is_ready() {
            return false;
        }
        if ready().await {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "never reached: {what}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    drop(fut);
    true
}

/// Poll `until` for up to `secs` seconds.
#[cfg(unix)]
async fn eventually<R, Fut>(secs: u64, mut until: R) -> bool
where
    R: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(secs);
    while std::time::Instant::now() < deadline {
        if until().await {
            return true;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    until().await
}

/// A client that hangs up while its spawn-named build waits for a slot leaves no
/// placeholder holding the reserved port. The build stays queued behind every permit
/// the test holds; closing the pool then ends it with an error, which the spawn must
/// still clean up after, though nobody is waiting for the response.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_spawn_named_hung_up_during_its_build_leaves_no_placeholder() {
    let (state, _root) = state_over_an_empty_runner_tree();
    // A host under the disk floor refuses the build before it ever queues, so there
    // is nothing to hang up on. Say so rather than fail on a property of the host.
    if let Err(refusal) = crate::build_monitor::check_disk_guard(&state).await {
        eprintln!(
            "SKIPPED: this host is under the build disk floor, so no build queues: {refusal}"
        );
        return;
    }
    let held = state
        .build_pool
        .permits
        .clone()
        .acquire_many_owned(state.build_pool.permits.available_permits() as u32)
        .await
        .expect("take every build permit");
    let request: super::SpawnNamedRequest = serde_json::from_value(serde_json::json!({
        "name": "hangs-up-in-build",
        "rebuild": true,
        "port": crate::test_ports::reserve_refused_port(),
    }))
    .expect("a spawn-named body");
    let handler = super::spawn_named(
        axum::extract::State(state.clone()),
        axum::http::HeaderMap::new(),
        axum::Json(request),
    );
    let queued = || {
        let state = state.clone();
        async move {
            state
                .build_pool
                .queue_depth
                .load(std::sync::atomic::Ordering::Relaxed)
                == 1
        }
    };
    assert!(
        hang_up_once(handler, queued, "the build queued behind the held permits").await,
        "the handler finished before the client hung up"
    );

    // The client is gone and the build is still waiting: the reservation stands, held
    // by a spawn still under way rather than by an abandoned entry.
    assert!(
        state
            .runners
            .read()
            .await
            .keys()
            .any(|id| id.starts_with("named-")),
        "the placeholder went while its build was still queued"
    );
    // Close first, so the queued build fails fast instead of being handed a permit
    // the moment `held` drops and spawning cargo in an empty tree.
    state.build_pool.permits.close();
    drop(held);
    let cleaned = eventually(30, || {
        let state = state.clone();
        async move {
            state
                .runners
                .read()
                .await
                .keys()
                .all(|id| !id.starts_with("named-"))
        }
    })
    .await;
    assert!(
        cleaned,
        "a spawn-named hung up during its build left its placeholder holding the port"
    );
}

/// What a stub runner runs: a builtin wait, so its image stays the stub's own and its
/// process satisfies a stop's image check. It ends itself after a minute.
#[cfg(unix)]
const SPAWN_STUB_SCRIPT: &str = "read -t 60 <> <(:)\nexit 0\n";

/// A client that hangs up during spawn-named's health wait, with `DistMissing` forced
/// (the empty runner tree has no `dist/`), still gets the teardown that response
/// owes: the runner is stopped, and its registry entry and settings row are gone, so
/// it does not come back on the next supervisor restart. The stub never binds a
/// port, so the wait runs its whole timeout.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_spawn_named_hung_up_during_its_health_wait_is_torn_down_on_dist_missing() {
    let (state, root) = state_over_an_empty_runner_tree();
    let slot_exe = state.config.runner_exe_path_for_slot(0);
    std::fs::create_dir_all(slot_exe.parent().expect("a slot debug dir")).expect("mkdir slot");
    std::fs::copy("/bin/bash", &slot_exe).expect("copy bash as the stub exe");
    let script = root.path().join("spawn-stub.env");
    std::fs::write(&script, SPAWN_STUB_SCRIPT).expect("write the stub's script");

    let request_body = serde_json::json!({
        "name": "hangs-up-in-wait",
        "rebuild": false,
        "wait": true,
        "wait_timeout_secs": 1,
        "allow_stale_fallback": true,
        "port": crate::test_ports::unheld_port(),
        "extra_env": {"BASH_ENV": script.display().to_string()},
    });
    let pid: Arc<std::sync::Mutex<Option<u32>>> = Default::default();
    let request: super::SpawnNamedRequest =
        serde_json::from_value(request_body).expect("a spawn-named body");
    let handler = super::spawn_named(
        axum::extract::State(state.clone()),
        axum::http::HeaderMap::new(),
        axum::Json(request),
    );
    let running = || {
        let (state, pid) = (state.clone(), pid.clone());
        async move {
            for managed in state.runners.read().await.values() {
                let runner = managed.runner.read().await;
                if managed.config.id.starts_with("named-") && runner.running && runner.pid.is_some()
                {
                    *pid.lock().unwrap() = runner.pid;
                    return true;
                }
            }
            false
        }
    };
    assert!(
        hang_up_once(handler, running, "the named runner was started").await,
        "the spawn never got as far as a started runner"
    );

    let torn_down = eventually(30, || {
        let state = state.clone();
        async move {
            let settings_path = crate::settings::settings_path(&state.config);
            let row = crate::settings::load_settings(&settings_path)
                .runners
                .iter()
                .any(|r| r.id.starts_with("named-"));
            let entry = state
                .runners
                .read()
                .await
                .keys()
                .any(|id| id.starts_with("named-"));
            !row && !entry
        }
    })
    .await;
    // Whatever the outcome, do not leave the stub for its own minute to end.
    let leftover: Vec<String> = state
        .runners
        .read()
        .await
        .keys()
        .filter(|id| id.starts_with("named-"))
        .cloned()
        .collect();
    for id in leftover {
        let _ = crate::process::manager::stop_runner_by_id(
            &state,
            &id,
            true,
            crate::process::manager::CloseIntent::Kill,
        )
        .await;
    }
    let logs: Vec<String> = state
        .logs
        .history()
        .await
        .iter()
        .map(|entry| entry.message.clone())
        .collect();
    assert!(
        torn_down,
        "a spawn-named hung up during its health wait kept its entry or its settings row; \
         supervisor log: {logs:#?}"
    );
    let pid = pid.lock().unwrap().expect("the stub's pid");
    assert!(
        !crate::process::proc_kill::pid_alive(pid),
        "the torn-down runner's process is still alive"
    );
}

/// A spawn-test placeholder exactly as `spawn_test` reserves one: a temp
/// runner config under a fresh `test-*` id, inserted into the registry before
/// any admission decision. Returns the id, the port and the registered `Arc`.
async fn reserve_spawn_test_placeholder(
    state: &crate::state::SharedState,
    port: u16,
) -> (String, Arc<crate::state::ManagedRunner>) {
    let id = format!("test-{}", super::uuid_simple());
    let mut config = crate::config::RunnerConfig::test_primary();
    config.id = id.clone();
    config.name = crate::process::temp_runner_instance_name(&id);
    config.port = port;
    config.kind = super::RunnerKind::Temp { id: id.clone() };
    config.protected = true;
    let managed = Arc::new(crate::state::ManagedRunner::new_with_log_dir(
        config, false, None,
    ));
    state
        .runners
        .write()
        .await
        .insert(id.clone(), managed.clone());
    (id, managed)
}

/// The run guard `spawn_test` hands `execute_spawn_build`, minted the same way.
async fn spawn_test_run_guard(
    state: &crate::state::SharedState,
    managed: &Arc<crate::state::ManagedRunner>,
) -> crate::dev_action::RunResultGuard {
    let minted = super::mint_spawn_action(state, "test".to_string(), None, managed.clone()).await;
    crate::dev_action::RunResultGuard::arm(minted.record.clone(), "the test future")
}

/// A `rebuild: true` spawn-test under `X-Queue-Mode: no-wait` with every build
/// slot busy answers 503 `build_pool_full` — and gives back the port it
/// reserved. It used to be the one early refusal that skipped the release, so
/// each refused no-wait spawn parked a never-started placeholder on one of the
/// 23 temp ports until a sweep reaped it, and a harness retrying on 503 walked
/// the range to "No available ports" while the pool was merely busy.
#[tokio::test]
async fn a_no_wait_refusal_releases_its_placeholder() {
    let state = make_state();
    let _only_permit = state
        .build_pool
        .permits
        .clone()
        .try_acquire_owned()
        .expect("make_state's pool has one free permit");
    let port = crate::test_ports::unheld_port();
    let (id, managed) = reserve_spawn_test_placeholder(&state, port).await;
    let run_guard = spawn_test_run_guard(&state, &managed).await;
    let body: super::SpawnTestRequest =
        serde_json::from_value(serde_json::json!({"rebuild": true})).expect("a spawn-test body");

    let reservation = super::PlaceholderReservation::new(&state, &id, &managed);
    let (status, body, _stderr) =
        super::execute_spawn_build(state.clone(), body, reservation, port, true, run_guard).await;

    assert_eq!(status.as_u16(), 503, "body: {body}");
    assert_eq!(body["error"], "build_pool_full", "body: {body}");
    assert!(
        !state.runners.read().await.contains_key(&id),
        "a refused no-wait spawn left its never-started placeholder {id} holding port {port}"
    );
}

/// How many spawns the zero-budget test runs. Each one is two coin flips on
/// the unbiased race (the first attempt and its poisoned-slot retry), so a
/// racy `select!` passes all of them with probability 4^-8.
const ZERO_BUDGET_SPAWNS: usize = 8;

/// `queue_timeout_secs: 0` with a free slot is "admit if a slot is free right
/// now": the spawn reaches the build, and is answered by the build — never a
/// 504 "waited 0s for a cargo build slot". Driven through the real
/// `execute_spawn_build`, so the real `run_cargo_build_with_dir_detailed`
/// races the real queue watcher in the real `select!`, for both the first
/// attempt and the poisoned-slot retry. The live tree is an empty temp dir, so
/// the build claims a slot and then fails in its frontend step.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_zero_queue_budget_with_a_free_slot_reaches_the_build() {
    let _floors = crate::test_env::build_guard_floors_off().await;
    for spawn in 0..ZERO_BUDGET_SPAWNS {
        let (state, _root) = state_over_an_empty_runner_tree();
        let port = crate::test_ports::unheld_port();
        let (id, managed) = reserve_spawn_test_placeholder(&state, port).await;
        let run_guard = spawn_test_run_guard(&state, &managed).await;
        let body: super::SpawnTestRequest = serde_json::from_value(serde_json::json!({
            "rebuild": true,
            "from_working_tree": true,
            "queue_timeout_secs": 0,
        }))
        .expect("a spawn-test body");

        let reservation = super::PlaceholderReservation::new(&state, &id, &managed);
        let (status, body, _stderr) =
            super::execute_spawn_build(state.clone(), body, reservation, port, false, run_guard)
                .await;

        assert_ne!(
            status.as_u16(),
            504,
            "spawn {spawn}: a free slot under queue_timeout_secs: 0 was answered with a queue \
             timeout: {body}"
        );
        assert!(
            body["build_slot_id"].is_u64(),
            "spawn {spawn}: the build never claimed a slot: {body}"
        );
    }
}

/// The real build of a worktree that does not exist, with a fresh phase
/// marker: it passes the guards, takes a permit and a slot, and then fails in
/// its frontend prebuild (`pnpm install` in a missing directory).
fn real_build_of_a_missing_worktree<'a>(
    state: &'a crate::state::SharedState,
    root: &std::path::Path,
) -> (
    impl std::future::Future<
            Output = Result<
                crate::build_monitor::BuildAttempt,
                (
                    crate::error::SupervisorError,
                    crate::build_monitor::BuildAttempt,
                ),
            >,
        > + 'a,
    Arc<AtomicU8>,
) {
    let marker = Arc::new(AtomicU8::new(BuildPhase::AwaitingSlot.as_u8()));
    let build = crate::build_monitor::run_cargo_build_with_dir_detailed(
        state,
        None,
        Some(root.join("no-such-worktree").join("src-tauri")),
        false,
        crate::build_monitor::BuildSourceKind::Override,
        marker.clone(),
    );
    (build, marker)
}

/// The marker half of the zero-budget race: polled first (`biased;`), a build
/// that holds its slot parks at its first real yield — here, the worktree
/// frontend prebuild, before any `AwaitingNpmLock` store — and the watcher
/// then reads the marker. If the marker still says `AwaitingSlot` the zero
/// budget fires although the permit is held. The real build through the real
/// race, not a model of it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_zero_budget_does_not_time_out_a_build_that_holds_its_slot() {
    let _floors = crate::test_env::build_guard_floors_off().await;
    for attempt in 0..ZERO_BUDGET_SPAWNS {
        let (state, root) = state_over_an_empty_runner_tree();
        let (build, marker) = real_build_of_a_missing_worktree(&state, root.path());
        let result =
            super::race_build_against_queue_budget(&state, build, marker, Duration::ZERO, 0, None)
                .await;
        match result {
            Err((crate::error::SupervisorError::Timeout(msg), _)) => panic!(
                "attempt {attempt}: a build holding its slot was 504'd on a zero budget: {msg}"
            ),
            Err((_, attempt_detail)) => assert!(
                attempt_detail.slot_id.is_some(),
                "attempt {attempt}: the build never claimed a slot"
            ),
            Ok(_) => panic!("attempt {attempt}: a build of a missing worktree succeeded"),
        }
    }
}

/// A refusal answered `Ok` — the frontend 503, decided before any runner
/// starts — gives the reservation back too. The guard releases on every
/// outcome that started no runner, not only on `Err`. The empty runner tree has
/// no `dist/`, so the verdict is `DistMissing`, which refuses unconditionally;
/// a stub slot exe gets the spawn past the binary check to that verdict.
#[cfg(unix)]
#[tokio::test]
async fn a_frontend_refusal_answered_ok_releases_its_placeholder() {
    let (state, _root) = state_over_an_empty_runner_tree();
    let slot_exe = state.config.runner_exe_path_for_slot(0);
    std::fs::create_dir_all(slot_exe.parent().expect("a slot debug dir")).expect("mkdir slot");
    std::fs::copy("/bin/bash", &slot_exe).expect("copy bash as the stub exe");
    let (id, managed) = reserve_spawn_test_placeholder(&state, 9877).await;
    let run_guard = spawn_test_run_guard(&state, &managed).await;
    let body: super::SpawnTestRequest =
        serde_json::from_value(serde_json::json!({"rebuild": false})).expect("a spawn-test body");
    let reservation = super::PlaceholderReservation::new(&state, &id, &managed);

    let (status, body, _stderr) =
        super::execute_spawn_build(state.clone(), body, reservation, 9877, false, run_guard).await;

    assert_eq!(status.as_u16(), 503, "body: {body}");
    assert_eq!(body["error"], "frontend_dist_missing", "body: {body}");
    assert!(
        !state.runners.read().await.contains_key(&id),
        "a frontend refusal answered Ok left its never-started placeholder {id} registered"
    );
}

/// The guard must not over-release: a spawn whose runner STARTED keeps its
/// registry entry, since its process may be running and the id is the caller's
/// only handle on it. A stub exe (bash, ending itself after a minute) is the
/// runner; the health probe is skipped (`health_probe_timeout_ms: 0`) so the
/// spawn answers as soon as the start returns.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_started_spawn_keeps_its_runner_registered() {
    let (state, root) = state_over_an_empty_runner_tree();
    let runner_root = state.config.runner_npm_dir();
    std::fs::create_dir_all(runner_root.join("dist")).expect("mkdir dist");
    std::fs::write(runner_root.join("dist").join("index.html"), "<html></html>")
        .expect("write dist/index.html");
    let slot_exe = state.config.runner_exe_path_for_slot(0);
    std::fs::create_dir_all(slot_exe.parent().expect("a slot debug dir")).expect("mkdir slot");
    std::fs::copy("/bin/bash", &slot_exe).expect("copy bash as the stub exe");
    let script = root.path().join("spawn-stub.env");
    std::fs::write(&script, SPAWN_STUB_SCRIPT).expect("write the stub's script");

    let port = crate::test_ports::unheld_port();
    let (id, managed) = reserve_spawn_test_placeholder(&state, port).await;
    let run_guard = spawn_test_run_guard(&state, &managed).await;
    let body: super::SpawnTestRequest = serde_json::from_value(serde_json::json!({
        "rebuild": false,
        "allow_stale_fallback": true,
        "health_probe_timeout_ms": 0,
        "extra_env": {"BASH_ENV": script.display().to_string()},
    }))
    .expect("a spawn-test body");
    let reservation = super::PlaceholderReservation::new(&state, &id, &managed);
    let (status, body, _stderr) =
        super::execute_spawn_build(state.clone(), body, reservation, port, false, run_guard).await;
    assert!(status.is_success(), "the stub runner did not start: {body}");
    let registered = state.runners.read().await.contains_key(&id);
    let _ = crate::process::manager::stop_runner_by_id(
        &state,
        &id,
        true,
        crate::process::manager::CloseIntent::Kill,
    )
    .await;
    assert!(
        registered,
        "a spawn whose runner started lost its registry entry to the reservation: {body}"
    );
}

/// The guard's `Drop` is the backstop for a panic or a cancelled future: an
/// armed reservation dropped without `release` still removes its entry, at
/// once when the registry lock is free and through a spawned task when it is
/// held.
#[tokio::test]
async fn a_dropped_reservation_releases_its_placeholder() {
    let state = make_state();
    let (free_id, free) = reserve_spawn_test_placeholder(&state, 9877).await;
    drop(super::PlaceholderReservation::new(&state, &free_id, &free));
    assert!(
        !state.runners.read().await.contains_key(&free_id),
        "a reservation dropped with the lock free kept its placeholder"
    );

    let (held_id, held) = reserve_spawn_test_placeholder(&state, 9878).await;
    let lock = state.runners.write().await;
    drop(super::PlaceholderReservation::new(&state, &held_id, &held));
    assert!(
        lock.contains_key(&held_id),
        "removed while the lock was held"
    );
    drop(lock);
    let mut released = false;
    for _ in 0..200 {
        if !state.runners.read().await.contains_key(&held_id) {
            released = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        released,
        "a reservation dropped while the registry lock was held never released its placeholder"
    );
}

/// A reservation removes its id only while the registry still maps it to the
/// SAME `ManagedRunner`. A different entry registered under that id since is
/// not its to remove, released or dropped.
#[tokio::test]
async fn a_reservation_never_removes_an_entry_it_does_not_own() {
    let state = make_state();
    let (id, original) = reserve_spawn_test_placeholder(&state, 9877).await;
    let mut released = super::PlaceholderReservation::new(&state, &id, &original);
    let dropped = super::PlaceholderReservation::new(&state, &id, &original);
    let replacement = Arc::new(crate::state::ManagedRunner::new_with_log_dir(
        original.config.clone(),
        false,
        None,
    ));
    state
        .runners
        .write()
        .await
        .insert(id.clone(), replacement.clone());

    released.release().await;
    drop(dropped);

    let registry = state.runners.read().await;
    let kept = registry
        .get(&id)
        .expect("the replacement entry was removed");
    assert!(
        Arc::ptr_eq(kept, &replacement),
        "the registry no longer holds the replacement entry"
    );
}

/// The other half of `queue_timeout_secs: 0`: with every permit taken, the
/// spawn is answered 504 naming the slot wait, at once — "a free slot now,
/// else a 504", never a wait.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_zero_queue_budget_on_a_busy_pool_is_a_504_at_once() {
    let _floors = crate::test_env::build_guard_floors_off().await;
    let (state, _root) = state_over_an_empty_runner_tree();
    let _every_permit = state
        .build_pool
        .permits
        .clone()
        .try_acquire_many_owned(state.build_pool.permits.available_permits() as u32)
        .expect("take every build permit");
    let (id, managed) = reserve_spawn_test_placeholder(&state, 9877).await;
    let run_guard = spawn_test_run_guard(&state, &managed).await;
    let body: super::SpawnTestRequest = serde_json::from_value(serde_json::json!({
        "rebuild": true,
        "from_working_tree": true,
        "queue_timeout_secs": 0,
    }))
    .expect("a spawn-test body");
    let reservation = super::PlaceholderReservation::new(&state, &id, &managed);

    let answered = tokio::time::timeout(
        crate::test_clock::poll_budget(Duration::from_secs(10)),
        super::execute_spawn_build(state.clone(), body, reservation, 9877, false, run_guard),
    )
    .await;
    let (status, body, _stderr) =
        answered.expect("a zero budget on a busy pool queued instead of answering at once");

    assert_eq!(status.as_u16(), 504, "body: {body}");
    assert_eq!(
        body["error"], "Timeout: Build queue timeout: waited 0s for a cargo build slot",
        "body: {body}"
    );
    assert!(
        !state.runners.read().await.contains_key(&id),
        "the 504 left its placeholder registered"
    );
}

/// The worktree frontend prebuild waits for the npm lock while holding its
/// slot. That wait is still a queue wait, so a queue budget still 504s it —
/// and the 504 names the frontend lock, not a cargo slot the build already
/// holds. Before the prebuild stored its own phase, the marker read
/// `AwaitingSlot` through the whole prebuild.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_prebuild_npm_lock_wait_is_a_504_naming_the_frontend_lock() {
    let _floors = crate::test_env::build_guard_floors_off().await;
    let (state, root) = state_over_an_empty_runner_tree();
    let _npm_lock = state.build_pool.npm_lock.clone().lock_owned().await;
    let (build, marker) = real_build_of_a_missing_worktree(&state, root.path());

    let result = tokio::time::timeout(
        crate::test_clock::poll_budget(Duration::from_secs(30)),
        super::race_build_against_queue_budget(
            &state,
            build,
            marker,
            Duration::from_millis(500),
            1,
            None,
        ),
    )
    .await
    .expect("a build blocked on the npm lock never timed out of its queue budget");

    match result {
        Err((crate::error::SupervisorError::Timeout(msg), _)) => {
            assert!(
                msg.contains("blocked on the frontend (pnpm) lock"),
                "the prebuild's npm-lock wait was not attributed to the frontend lock: {msg}"
            );
            assert!(
                !msg.contains("cargo build slot"),
                "the 504 claims a slot wait although the slot was held: {msg}"
            );
        }
        Err((other, _)) => panic!("expected a queue timeout, got: {other}"),
        Ok(_) => panic!("a build of a missing worktree succeeded"),
    }
}

/// Only queue time is charged. A build that works under its permit for longer
/// than the whole budget (`SlotHeld`: the prebuild) and only then waits for the
/// frontend lock is not 504'd the moment that wait begins: the lock wait gets
/// the budget the work did not use. A wall-clock watcher charged the work to
/// the wait.
///
/// On a paused clock, so the margins are exact rather than wall-clock bets on
/// a loaded box: the watcher reads `tokio::time::Instant`, and every sleep
/// here advances the clock deterministically.
#[tokio::test(start_paused = true)]
async fn queue_timeout_charges_only_time_spent_queued() {
    let budget = Duration::from_millis(300);
    let marker = Arc::new(AtomicU8::new(BuildPhase::AwaitingSlot.as_u8()));
    // The permit is free: the queue wait ends at once.
    BuildPhase::SlotHeld.store(&marker);
    let watcher = tokio::spawn(wait_out_queue_timeout(budget, marker.clone()));

    // Work for twice the budget.
    tokio::time::sleep(budget * 2).await;
    assert!(!watcher.is_finished(), "the watcher fired during work");

    // Now the frontend-lock wait begins; nothing of the budget is spent yet.
    BuildPhase::AwaitingNpmLock.store(&marker);
    tokio::time::sleep(budget / 3).await;
    assert!(
        !watcher.is_finished(),
        "the watcher charged the work before the lock wait to the lock wait"
    );

    // Give-up budget on "the watcher fires at all", not a speed assertion.
    let phase = tokio::time::timeout(
        crate::test_clock::poll_budget(Duration::from_secs(30)),
        watcher,
    )
    .await
    .expect("a frontend-lock wait past its budget must still time out")
    .expect("the watcher task");
    assert_eq!(phase, BuildPhase::AwaitingNpmLock);
}

/// Both attempts of a spawn — the first and the poisoned-slot retry — reach
/// the build through `run_detailed`, and `run_detailed` bounds a budgeted
/// build only through `race_build_against_queue_budget`, whose `select!` is
/// `biased;` with the build first. One edit covers both attempts; this pins
/// that it stays one.
#[test]
fn both_spawn_attempts_race_their_budget_biased_build_first() {
    let inner = fn_source("async fn execute_spawn_build_inner(");
    let calls = inner.matches("run_detailed(").count();
    assert_eq!(
        calls, 2,
        "expected the first attempt and the poisoned-slot retry to call `run_detailed`, \
         found {calls} call(s)"
    );
    assert_eq!(
        inner.matches("race_build_against_queue_budget(").count(),
        1,
        "`run_detailed` must bound a budgeted build through the one race function"
    );
    assert!(
        !inner.contains("tokio::select!"),
        "a second, unbiased `select!` crept back into the spawn-test build path"
    );

    let race = fn_source("async fn race_build_against_queue_budget<");
    let select = race
        .find("tokio::select!")
        .expect("the race is a `select!`");
    let after = &race[select..];
    let biased = after.find("biased;").expect("the race is `biased;`");
    let build_arm = after.find("r = &mut build").expect("the build arm");
    let watcher_arm = after.find("phase = watcher").expect("the watcher arm");
    assert!(
        biased < build_arm && build_arm < watcher_arm,
        "the race must be `biased;` with the build arm before the watcher arm"
    );
}

/// A release cancelled while it waits for the registry lock must leave the
/// reservation armed, so its `Drop` still gives the port back. Clearing
/// `armed` before the await leaked the placeholder on exactly that path.
#[tokio::test]
async fn a_release_cancelled_on_the_lock_still_releases_on_drop() {
    let state = make_state();
    let (id, managed) = reserve_spawn_test_placeholder(&state, 9877).await;
    let mut reservation = super::PlaceholderReservation::new(&state, &id, &managed);

    let lock = state.runners.write().await;
    let cancelled = tokio::time::timeout(Duration::from_millis(50), reservation.release()).await;
    assert!(
        cancelled.is_err(),
        "the release finished while the lock was held"
    );
    drop(lock);
    drop(reservation);

    assert!(
        !state.runners.read().await.contains_key(&id),
        "a release cancelled on the registry lock leaked its placeholder"
    );
}

/// A panic or cancellation INSIDE the start may abandon a spawned child, so
/// once the start has been entered the reservation's `Drop` keeps the entry:
/// the id is the caller's only handle for stopping that process.
#[tokio::test]
async fn a_reservation_dropped_inside_its_start_keeps_the_entry() {
    let state = make_state();
    let (id, managed) = reserve_spawn_test_placeholder(&state, 9877).await;
    let mut reservation = super::PlaceholderReservation::new(&state, &id, &managed);
    reservation.entering_start();
    drop(reservation);

    assert!(
        state.runners.read().await.contains_key(&id),
        "a reservation dropped inside its start removed a runner whose process may be running"
    );
}

/// A start that RETURNS `Err` started no runner it hands back, so the explicit
/// release still removes the entry even though the start was entered.
#[tokio::test]
async fn a_start_that_returns_err_still_releases_its_placeholder() {
    let state = make_state();
    let (id, managed) = reserve_spawn_test_placeholder(&state, 9877).await;
    let mut reservation = super::PlaceholderReservation::new(&state, &id, &managed);
    reservation.entering_start();
    reservation.release().await;

    assert!(
        !state.runners.read().await.contains_key(&id),
        "a start that returned Err left its placeholder registered"
    );
}

/// A start that returned `Err` leaves a never-started placeholder, so when the
/// caller's release is then cancelled on the registry lock, `Drop` must still
/// remove it rather than keep it as an entered start.
#[tokio::test]
async fn a_release_cancelled_after_a_failed_start_still_releases_on_drop() {
    let state = make_state();
    let (id, managed) = reserve_spawn_test_placeholder(&state, 9877).await;
    let mut reservation = super::PlaceholderReservation::new(&state, &id, &managed);
    reservation.entering_start();
    reservation.start_failed();

    let lock = state.runners.write().await;
    let cancelled = tokio::time::timeout(Duration::from_millis(50), reservation.release()).await;
    assert!(
        cancelled.is_err(),
        "the release finished while the lock was held"
    );
    drop(lock);
    drop(reservation);

    assert!(
        !state.runners.read().await.contains_key(&id),
        "a failed start whose release was cancelled leaked its placeholder"
    );
}

/// The failed-start mark is cleared by the start's `Err` arm, right where the
/// start is called: pinned so a refactor cannot drop it from that path.
#[test]
fn a_failed_start_clears_its_entered_mark_before_returning() {
    let inner: String = fn_source("async fn execute_spawn_build_inner(")
        .lines()
        .filter(|line| !line.trim_start().starts_with("//"))
        .flat_map(str::split_whitespace)
        .collect();
    let entered = inner
        .find("reservation.entering_start();")
        .expect("the start is marked as entered");
    let start = inner[entered..]
        .find("manager::start_managed_runner(")
        .expect("the start follows the mark")
        + entered;
    let failed = inner[start..]
        .find("reservation.start_failed();returnErr(e);")
        .expect("the start's Err arm clears the mark before returning");
    let disarm = inner[start..]
        .find("reservation.disarm();")
        .expect("a started runner disarms the reservation");
    assert!(
        failed < disarm,
        "start_failed must sit in the Err arm, before the disarm"
    );
}

// ---- spawn-named projects the primary's paired state ----------------------
// Plan `2026-12-17-supervisor-temp-runners-refuse-every-http-session-spawn-drain-unreadable`
// Phase 1: a named runner was provisioned an enrolled `machine.json` and no
// credential, so every HTTP session spawn answered `409 drain_unreadable`.

/// The `named-*` instance dirs under `dirs`' instance root.
#[cfg(unix)]
fn named_instance_dirs(dirs: &crate::config::AmbientUserDirs) -> Vec<String> {
    let instances = dirs
        .config_dir()
        .expect("At has a config dir")
        .join("com.qontinui.runner")
        .join("instances");
    std::fs::read_dir(&instances)
        .map(|entries| {
            entries
                .filter_map(|e| e.ok())
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|n| n.starts_with("named-"))
                .collect()
        })
        .unwrap_or_default()
}

/// A stub start script that records what the runner FOUND in its
/// secure-storage dir at start — copies of the two paired-state files plus a
/// `listing` written last — into `side`, outside the instance dir (which the
/// refusal teardown reaps), then waits like [`SPAWN_STUB_SCRIPT`].
#[cfg(unix)]
fn secure_storage_recording_stub(side: &std::path::Path) -> String {
    let side = side.display();
    format!(
        "d=\"$QONTINUI_SECURE_STORAGE_DIR\"\n\
         for f in paired_user.json auth_tokens.enc; do [ -f \"$d/$f\" ] && cp \"$d/$f\" '{side}/'$f; done\n\
         ls -A \"$d\" > '{side}/listing.tmp' 2>&1; mv '{side}/listing.tmp' '{side}/listing'\n\
         {SPAWN_STUB_SCRIPT}"
    )
}

/// Drive `POST /runners/spawn-named` end to end over a stub exe with a paired
/// fake primary. The stub records what it found in its secure-storage dir
/// into a side dir, which is returned with whatever `before_spawn` returned
/// (it runs against the state's user dirs just before the request). The empty
/// runner tree forces the `DistMissing` refusal; the health wait gives the
/// stub time to record before that teardown. Also asserts the teardown reaped
/// the instance dir. The runner is named `paired-state`.
#[cfg(unix)]
async fn spawn_named_over_a_paired_primary<T>(
    extra: serde_json::Value,
    before_spawn: impl FnOnce(&crate::config::AmbientUserDirs) -> T,
) -> (std::path::PathBuf, T, TempDir) {
    let (state, root) = state_over_an_empty_runner_tree();
    let slot_exe = state.config.runner_exe_path_for_slot(0);
    std::fs::create_dir_all(slot_exe.parent().expect("a slot debug dir")).expect("mkdir slot");
    std::fs::copy("/bin/bash", &slot_exe).expect("copy bash as the stub exe");
    let side = root.path().join("stub-saw");
    std::fs::create_dir_all(&side).expect("mkdir side");
    let script = root.path().join("spawn-stub.env");
    std::fs::write(&script, secure_storage_recording_stub(&side)).expect("write the stub's script");

    let dirs = state.config.ambient_user_dirs.clone();
    let primary = crate::process::primary_paired_state_dir(&dirs).expect("At has a data dir");
    std::fs::create_dir_all(&primary).expect("mkdir primary");
    std::fs::write(primary.join("paired_user.json"), r#"{"user_id":"op"}"#).expect("pair");
    std::fs::write(primary.join("auth_tokens.enc"), b"\x01tokens").expect("tokens");

    let planted = before_spawn(&dirs);

    let mut request_body = serde_json::json!({
        "name": "paired-state",
        "rebuild": false,
        "wait": true,
        // Room for the stub to record before the refusal kills it, on a
        // loaded box too: it never binds the port, so the wait runs out.
        "wait_timeout_secs": 5,
        "allow_stale_fallback": true,
        "port": crate::test_ports::unheld_port(),
        "extra_env": {"BASH_ENV": script.display().to_string()},
    });
    for (k, v) in extra.as_object().expect("an object") {
        request_body[k] = v.clone();
    }
    let request: super::SpawnNamedRequest =
        serde_json::from_value(request_body).expect("a spawn-named body");
    let resp = super::spawn_named(
        axum::extract::State(state.clone()),
        axum::http::HeaderMap::new(),
        axum::Json(request),
    )
    .await
    .expect("spawn-named renders its outcome");
    let (status, body) = json_body(resp).await;
    // Never leave a stub behind, whatever the outcome.
    let leftover: Vec<String> = state
        .runners
        .read()
        .await
        .keys()
        .filter(|id| id.starts_with("named-"))
        .cloned()
        .collect();
    for id in leftover {
        let _ = crate::process::manager::stop_runner_by_id(
            &state,
            &id,
            true,
            crate::process::manager::CloseIntent::Kill,
        )
        .await;
    }
    assert_eq!(status, 503, "the empty tree forces DistMissing: {body}");
    // The refusal reaps the instance dir, so no copy of the operator's
    // paired state is stranded.
    assert_eq!(
        named_instance_dirs(&dirs),
        Vec::<String>::new(),
        "a refused spawn-named left its instance dir behind"
    );
    let recorded = eventually(10, || {
        let listing = side.join("listing");
        async move { listing.exists() }
    })
    .await;
    assert!(recorded, "the stub never recorded its secure-storage dir");
    (side, planted, root)
}

/// A default (Harness-identity) spawn-named copies the primary's
/// `paired_user.json` + `auth_tokens.enc` into the runner's own secure-storage
/// dir before it starts — the runner finds both there at start.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn spawn_named_projects_the_primarys_paired_state() {
    let (saw, (), _root) = spawn_named_over_a_paired_primary(serde_json::json!({}), |_| ()).await;
    let listing = std::fs::read_to_string(saw.join("listing")).unwrap_or_default();
    assert_eq!(
        std::fs::read(saw.join("paired_user.json")).ok().as_deref(),
        Some(&br#"{"user_id":"op"}"#[..]),
        "the runner found no paired_user.json at start; its dir held: {listing}"
    );
    assert_eq!(
        std::fs::read(saw.join("auth_tokens.enc")).ok().as_deref(),
        Some(&b"\x01tokens"[..]),
        "the runner found no auth_tokens.enc at start; its dir held: {listing}"
    );
}

/// A `fresh_device_identity: true` spawn-named projects neither file.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fresh_identity_spawn_named_projects_no_paired_state() {
    let (saw, _, _root) = spawn_named_over_a_paired_primary(
        serde_json::json!({"fresh_device_identity": true}),
        |_| (),
    )
    .await;
    let listing = std::fs::read_to_string(saw.join("listing")).unwrap_or_default();
    assert!(!saw.join("paired_user.json").exists(), "{listing}");
    assert!(!saw.join("auth_tokens.enc").exists(), "{listing}");
    assert!(
        !listing.contains("paired_user.json") && !listing.contains("auth_tokens.enc"),
        "{listing}"
    );
}

/// A `paired_profile_id` with no snapshot refuses the spawn with a 400 and
/// leaves no registry entry.
#[cfg(unix)]
#[tokio::test]
async fn spawn_named_with_a_missing_profile_is_refused_and_leaves_nothing() {
    let (state, _root) = state_over_an_empty_runner_tree();
    let slot_exe = state.config.runner_exe_path_for_slot(0);
    std::fs::create_dir_all(slot_exe.parent().expect("a slot debug dir")).expect("mkdir slot");
    std::fs::copy("/bin/bash", &slot_exe).expect("copy bash as the stub exe");
    let request: super::SpawnNamedRequest = serde_json::from_value(serde_json::json!({
        "name": "missing-profile",
        "rebuild": false,
        "allow_stale_fallback": true,
        "paired_profile_id": "nope",
        "port": crate::test_ports::unheld_port(),
    }))
    .expect("a spawn-named body");
    let resp = super::spawn_named(
        axum::extract::State(state.clone()),
        axum::http::HeaderMap::new(),
        axum::Json(request),
    )
    .await
    .expect("a typed refusal");
    let (status, body) = json_body(resp).await;
    assert!((400..500).contains(&status), "{status} {body}");
    assert_eq!(body["error"], "profile_not_found", "{body}");
    assert!(
        state
            .runners
            .read()
            .await
            .keys()
            .all(|id| !id.starts_with("named-")),
        "the refused spawn left its registry entry"
    );
}

/// The `instance-<sanitized>` app-data trees a runner with that (already
/// sanitized) name owns, spelled out from the runner's known layout, each
/// planted with a `live` marker.
fn plant_instance_trees(
    dirs: &crate::config::AmbientUserDirs,
    sanitized: &str,
) -> Vec<std::path::PathBuf> {
    let sub = format!("instance-{sanitized}");
    let local = dirs.data_local_dir().expect("At has a data-local dir");
    let trees = vec![
        local.join("qontinui-runner").join("dev-logs").join(&sub),
        local.join("qontinui-runner").join(&sub),
        local.join("com.qontinui.runner").join(&sub),
        dirs.config_dir()
            .expect("At has a config dir")
            .join("com.qontinui.runner")
            .join(&sub),
        dirs.data_dir()
            .expect("At has a data dir")
            .join("qontinui-runner")
            .join("restate")
            .join("data")
            .join(&sub),
    ];
    for tree in &trees {
        std::fs::create_dir_all(tree).expect("mkdir app-data tree");
        std::fs::write(tree.join("marker"), b"live").expect("write marker");
    }
    trees
}

/// A refused spawn-named keeps an `instance-<name>` app-data tree that
/// existed before its start. The name check covers this supervisor's registry
/// only, and the trees live in per-user data dirs another supervisor instance
/// or a hand-launched runner can be using, so a tree the spawn did not create
/// is not provably its own. (That it removes the trees it DID create is pinned
/// on `manager::reap_refused_spawn_instance_state` directly.)
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_spawn_named_keeps_app_data_that_predates_its_start() {
    let plant = |dirs: &crate::config::AmbientUserDirs| plant_instance_trees(dirs, "paired-state");
    let (_, trees, _root) = spawn_named_over_a_paired_primary(serde_json::json!({}), plant).await;
    assert!(!trees.is_empty());
    for tree in &trees {
        assert_eq!(
            std::fs::read(tree.join("marker")).ok().as_deref(),
            Some(&b"live"[..]),
            "a refused spawn-named removed app data at {tree:?} that predates its start"
        );
    }
}

/// Register a stopped named runner called `name` directly in the registry,
/// as a settings row loaded at startup would be.
async fn register_named(state: &crate::state::SharedState, id: &str, name: &str) {
    let mut runner = crate::config::RunnerConfig::test_primary();
    runner.id = id.to_string();
    runner.name = name.to_string();
    runner.port = crate::test_ports::unheld_port();
    runner.kind = super::RunnerKind::Named {
        name: name.to_string(),
    };
    let managed = Arc::new(crate::state::ManagedRunner::new(runner, false));
    state.runners.write().await.insert(id.to_string(), managed);
}

/// A second spawn-named whose name collides with a registered runner's —
/// the same name, one the sanitizer folds to it (`a b` after `a_b`), or one
/// differing only in case (`Foo` after `foo`) — answers 409 `name_collision`
/// naming the holder, reserves nothing, mints no dev-action, and leaves the
/// first runner's `instance-<name>` tree in place.
#[tokio::test]
async fn spawn_named_refuses_a_colliding_name_and_keeps_the_first_runners_tree() {
    for (first, second, sanitized) in [
        ("held", "held", "held"),
        ("a_b", "a b", "a_b"),
        ("foo", "Foo", "foo"),
    ] {
        let (state, _root) = state_over_an_empty_runner_tree();
        let dirs = state.config.ambient_user_dirs.clone();
        register_named(&state, "named-9877-first", first).await;
        let trees = plant_instance_trees(&dirs, sanitized);
        let mut before: Vec<String> = state.runners.read().await.keys().cloned().collect();
        before.sort();
        let request: super::SpawnNamedRequest = serde_json::from_value(serde_json::json!({
            "name": second,
            "rebuild": false,
            "port": crate::test_ports::unheld_port(),
        }))
        .expect("a spawn-named body");
        let resp = super::spawn_named(
            axum::extract::State(state.clone()),
            axum::http::HeaderMap::new(),
            axum::Json(request),
        )
        .await;
        let (status, body) = match resp {
            Ok(resp) => json_body(resp).await,
            Err(err) => json_body(axum::response::IntoResponse::into_response(err)).await,
        };
        assert_eq!(status, 409, "{first} then {second}: {body}");
        assert_eq!(
            body["error"], "name_collision",
            "{first} then {second}: {body}"
        );
        assert_eq!(body["existing_id"], "named-9877-first", "{body}");
        assert_eq!(body["sanitized_name"], sanitized_of(second), "{body}");
        let mut ids: Vec<String> = state.runners.read().await.keys().cloned().collect();
        ids.sort();
        assert_eq!(
            ids, before,
            "{first} then {second}: the refused spawn reserved a runner"
        );
        assert!(
            state.dev_actions.read().await.recent(10).is_empty(),
            "{first} then {second}: a refused name minted a dev-action"
        );
        for tree in &trees {
            assert_eq!(
                std::fs::read(tree.join("marker")).ok().as_deref(),
                Some(&b"live"[..]),
                "{first} then {second}: the first runner's app data at {tree:?} is gone"
            );
        }
    }
}

/// The primary is spawned without `QONTINUI_INSTANCE_NAME`, so its name keys
/// no `instance-<name>` tree and blocks no named runner's name.
#[test]
fn the_primary_holds_no_runner_name() {
    let mut primary = crate::config::RunnerConfig::test_primary();
    primary.name = "Primary".to_string();
    let mut runners = std::collections::HashMap::new();
    runners.insert(
        primary.id.clone(),
        Arc::new(crate::state::ManagedRunner::new(primary, false)),
    );
    assert!(super::refuse_colliding_runner_name(&runners, "primary-two").is_ok());
    assert!(super::refuse_colliding_runner_name(&runners, "PRIMARY").is_ok());
}

/// Whether two names share their `instance-<name>` directories follows the
/// platform's filesystem: exact on Linux, case-insensitive elsewhere. The
/// registration refusal folds case everywhere; a teardown must not, or a
/// case-only legacy pair strands a tree on Linux.
#[test]
fn instance_trees_shared_follows_the_filesystems_case_rule() {
    assert!(crate::process::instance_trees_shared("a_b", "a b"));
    assert!(!crate::process::instance_trees_shared("foo", "bar"));
    assert_eq!(
        crate::process::instance_trees_shared("Foo", "foo"),
        !cfg!(target_os = "linux")
    );
}

/// A persisted settings row the registry does not hold is checked BEFORE
/// anything is reserved, built or started: spawn-named answers 409
/// `name_collision` naming the row, with nothing registered and no dev-action.
#[tokio::test]
async fn spawn_named_refuses_a_persisted_colliding_row_before_it_starts() {
    let (state, _root) = state_over_an_empty_runner_tree();
    let mut row = crate::config::RunnerConfig::test_primary();
    row.id = "named-9877-persisted".to_string();
    row.name = "held".to_string();
    row.port = crate::test_ports::unheld_port();
    row.kind = super::RunnerKind::Named {
        name: "held".to_string(),
    };
    crate::settings::add_runner(&crate::settings::settings_path(&state.config), &row)
        .expect("persist the row");
    let mut before: Vec<String> = state.runners.read().await.keys().cloned().collect();
    before.sort();
    let request: super::SpawnNamedRequest = serde_json::from_value(serde_json::json!({
        "name": "HELD",
        "rebuild": false,
        "port": crate::test_ports::unheld_port(),
    }))
    .expect("a spawn-named body");
    let resp = super::spawn_named(
        axum::extract::State(state.clone()),
        axum::http::HeaderMap::new(),
        axum::Json(request),
    )
    .await;
    let (status, body) = match resp {
        Ok(resp) => json_body(resp).await,
        Err(err) => json_body(axum::response::IntoResponse::into_response(err)).await,
    };
    assert_eq!(status, 409, "{body}");
    assert_eq!(body["error"], "name_collision", "{body}");
    assert_eq!(body["existing_id"], "named-9877-persisted", "{body}");
    let mut ids: Vec<String> = state.runners.read().await.keys().cloned().collect();
    ids.sort();
    assert_eq!(ids, before, "the refused spawn reserved a runner");
    assert!(state.dev_actions.read().await.recent(10).is_empty());
}

fn sanitized_of(name: &str) -> String {
    crate::process::sanitize_instance_name(name)
}

/// `POST /runners` refuses a name that collides with a registered runner's
/// the same way: 409 `name_collision`, and nothing registered.
#[tokio::test]
async fn add_runner_refuses_a_colliding_name() {
    let (state, _root) = state_over_an_empty_runner_tree();
    register_named(&state, "named-9877-first", "foo").await;
    let before = state.runners.read().await.len();
    let request: super::AddRunnerRequest = serde_json::from_value(serde_json::json!({
        "name": "Foo",
        "port": crate::test_ports::unheld_port(),
    }))
    .expect("an add-runner body");
    let err =
        match super::add_runner(axum::extract::State(state.clone()), axum::Json(request)).await {
            Ok(_) => panic!("POST /runners registered a colliding name"),
            Err(err) => err,
        };
    let (status, body) = json_body(axum::response::IntoResponse::into_response(err)).await;
    assert_eq!(status, 409, "{body}");
    assert_eq!(body["error"], "name_collision", "{body}");
    assert_eq!(body["existing_id"], "named-9877-first", "{body}");
    assert_eq!(
        state.runners.read().await.len(),
        before,
        "a refused name registered a runner"
    );
}

/// A settings file written before names were refused on collision can hold
/// two runners that share one `instance-<name>` tree. Removing one of them
/// reaps only its id-keyed state, so the other's tree survives; removing the
/// last of them reaps the tree.
#[tokio::test]
async fn remove_runner_keeps_a_legacy_colliding_peers_tree() {
    let (state, _root) = state_over_an_empty_runner_tree();
    let dirs = state.config.ambient_user_dirs.clone();
    register_named(&state, "named-9877-a", "a_b").await;
    register_named(&state, "named-9878-b", "a b").await;
    let pairs = crate::state::warn_colliding_runner_names(&[
        state
            .get_runner("named-9877-a")
            .await
            .unwrap()
            .config
            .clone(),
        state
            .get_runner("named-9878-b")
            .await
            .unwrap()
            .config
            .clone(),
    ]);
    assert_eq!(pairs.len(), 1, "the startup warning names the pair");
    let trees = plant_instance_trees(&dirs, "a_b");

    let remove = |id: &'static str| {
        super::remove_runner(
            axum::extract::State(state.clone()),
            axum::extract::Path(id.to_string()),
        )
    };
    if remove("named-9877-a").await.is_err() {
        panic!("DELETE of a stopped runner failed");
    }
    for tree in &trees {
        assert_eq!(
            std::fs::read(tree.join("marker")).ok().as_deref(),
            Some(&b"live"[..]),
            "DELETE of one colliding runner removed the other's app data at {tree:?}"
        );
    }
    if remove("named-9878-b").await.is_err() {
        panic!("DELETE of a stopped runner failed");
    }
    for tree in &trees {
        assert!(
            !tree.exists(),
            "DELETE of the last runner on the name left its app data at {tree:?}"
        );
    }
}

/// A paired-state copy that fails AFTER creating the destination (the
/// snapshot's `auth_tokens.enc` is a directory) refuses the spawn and removes
/// the instance dir it had created, with no registry entry left.
#[cfg(unix)]
#[tokio::test]
async fn spawn_named_whose_copy_fails_leaves_no_instance_dir() {
    let (state, _root) = state_over_an_empty_runner_tree();
    let slot_exe = state.config.runner_exe_path_for_slot(0);
    std::fs::create_dir_all(slot_exe.parent().expect("a slot debug dir")).expect("mkdir slot");
    std::fs::copy("/bin/bash", &slot_exe).expect("copy bash as the stub exe");
    let dirs = state.config.ambient_user_dirs.clone();
    let snapshot = dirs
        .home_dir()
        .expect("At has a home")
        .join(".qontinui")
        .join("profiles")
        .join("broken");
    std::fs::create_dir_all(snapshot.join("auth_tokens.enc")).expect("a dir where a file goes");
    std::fs::write(snapshot.join("paired_user.json"), r#"{"user_id":"ci"}"#).expect("pair");
    let request: super::SpawnNamedRequest = serde_json::from_value(serde_json::json!({
        "name": "broken-profile",
        "rebuild": false,
        "allow_stale_fallback": true,
        "paired_profile_id": "broken",
        "port": crate::test_ports::unheld_port(),
    }))
    .expect("a spawn-named body");
    let resp = super::spawn_named(
        axum::extract::State(state.clone()),
        axum::http::HeaderMap::new(),
        axum::Json(request),
    )
    .await
    .expect("a typed refusal");
    let (status, body) = json_body(resp).await;
    assert_eq!(status, 500, "{body}");
    assert_eq!(body["error"], "profile_apply_failed", "{body}");
    assert!(
        state
            .runners
            .read()
            .await
            .keys()
            .all(|id| !id.starts_with("named-")),
        "the refused spawn left its registry entry"
    );
    assert_eq!(
        named_instance_dirs(&dirs),
        Vec::<String>::new(),
        "the refused spawn left the instance dir its copy created"
    );
}

/// spawn-named refuses `paired_profile_id` beside `fresh_device_identity:
/// true`, as spawn-test does, before anything is reserved.
#[tokio::test]
async fn spawn_named_refuses_a_profile_with_a_fresh_identity() {
    let (state, _root) = state_over_an_empty_runner_tree();
    let request: super::SpawnNamedRequest = serde_json::from_value(serde_json::json!({
        "name": "conflict",
        "fresh_device_identity": true,
        "paired_profile_id": "ci",
    }))
    .expect("a spawn-named body");
    let resp = super::spawn_named(
        axum::extract::State(state.clone()),
        axum::http::HeaderMap::new(),
        axum::Json(request),
    )
    .await
    .expect("a typed refusal");
    let (status, body) = json_body(resp).await;
    assert_eq!(status, 400, "{body}");
    assert_eq!(body["error"], "fresh_device_identity_conflict");
    assert_eq!(
        body["conflicts_with"],
        serde_json::json!(["paired_profile_id"])
    );
    assert!(
        state
            .runners
            .read()
            .await
            .keys()
            .all(|id| !id.starts_with("named-")),
        "a refused spawn reserved a runner"
    );
}

/// The success body reports the copy as `paired_state` (the handler needs a
/// built frontend to reach it, so the field is pinned by source).
#[test]
fn spawn_named_reports_paired_state() {
    let inner = fn_source("async fn spawn_named_inner(");
    let sq = |text: &str| text.split_whitespace().collect::<String>();
    assert!(sq(&inner).contains(&sq("resp[\"paired_state\"] = paired_state;")));
}
