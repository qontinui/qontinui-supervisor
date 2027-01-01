/// Cross-platform on purpose — the strip rule applies to every spawn on every
/// platform, and the grep-level regression guard inside it must run on the
/// Linux-only CI gate that blocks merges.
pub mod claude_env;
pub mod early_log;
pub mod env_forwarders;
/// The copies this process execs, written by a child `cp` and renamed into
/// place on Unix so no fork of this process holds a writer on them (ETXTBSY) —
/// plan `2026-11-05-supervisor-test-flakes-dead-ports-etxtbsy`, Phase 3.
pub(crate) mod executable_copy;
pub mod guarded_command;
pub mod health_probe;
/// The instance root a non-primary spawn is given (`QONTINUI_INSTANCE_ROOT`) —
/// plan `2026-10-04-a-subject-runner-must-be-fully-isolated-from-the-harness-runner`.
pub mod instance_root;
pub mod job;
pub mod manager;
/// Cross-platform on purpose — see the module docs. CI is Linux-only, and the
/// "which PID is LISTENING on this port" predicate must be covered by the gate
/// that blocks merges; it silently returned the wrong answer on every
/// non-English Windows for as long as it lived inside the `windows` module.
///
/// The `allow` is the price of that placement: every non-test CONSUMER is
/// `#[cfg(target_os = "windows")]`, so from the binary's private module tree
/// these items are unreachable on Linux and `-D warnings` rejects them as dead
/// code. Scoped to non-Windows deliberately — on Windows, where the code does
/// run, genuine dead code is still reported.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub mod netstat_parse;
pub mod orphan_scan;
pub mod panic_log;
pub mod port;
pub mod primary_start;
pub mod proc_kill;
pub mod restate_port;
/// The temp-runner sweep `shutdown_signal` runs at signal time off Windows,
/// where the runner job reaps nothing. Its selection is cross-platform so the
/// Linux-only merge gate covers it.
pub mod shutdown_sweep;
/// Cross-platform on purpose — see the module docs. CI is Linux-only, and the
/// slot-kill predicate must be covered by the gate that blocks merges.
pub mod slot_territory;
/// Cross-platform on purpose — see the module docs. Decides what a failed stop
/// TELLS the operator.
///
/// The stop ladder itself is no longer Windows-only: every rung now goes
/// through [`proc_kill`], so the tree-kill / kill-by-port rungs and the
/// pre-kill identity check are constructed on every platform and the module
/// needs no dead-code exemption.
pub mod stop_ledger;
pub mod stopped_cache;
/// Cross-platform on purpose — see the module docs. The census is the
/// readiness source that survives the runner's wedged HTTP door, and its walk
/// and name predicate must be covered by the Linux-only gate that blocks
/// merges.
///
/// The `allow` is temporary: Phase 1 of plan
/// `2026-09-03-runner-zombie-serving-watchdog` lands the module with no
/// in-tree consumer, and this is a bin crate, so `-D warnings` would reject
/// every item as dead code. Phase 2 (`restart_readiness`'s census fallback)
/// consumes it and removes this attribute.
#[allow(dead_code)]
pub mod subtree_census;
/// Linux spawn isolation: user-owned runners leave the supervisor's cgroup at
/// spawn, into their own transient systemd scope. Cross-platform on purpose —
/// the argv decision and the landing check are covered by the Linux-only gate.
pub mod systemd_scope;
/// Cross-platform on purpose — the reconcile sweep's ownership decision must be
/// covered by the Linux-only CI gate that blocks merges. Killing a process the
/// supervisor never spawned is the failure it exists to prevent, and a
/// Windows-only test would not gate it.
pub mod temp_runner_ledger;
/// A unit test never signals a process it did not spawn: what every signal
/// primitive asserts in a unit-test build (plan
/// `2026-11-05-supervisor-test-flakes-dead-ports-etxtbsy`, Phase 4).
#[cfg(test)]
pub(crate) mod test_kill_guard;
#[cfg(not(target_os = "windows"))]
pub mod unix_kill;
#[cfg(target_os = "windows")]
pub mod windows;

use std::path::PathBuf;

/// The per-instance config + secure-storage directory of a supervisor-spawned
/// runner: `<config_dir>/com.qontinui.runner/instances/<runner_id>`.
///
/// **Single source of truth for that path.** Three call sites must agree on it
/// byte-for-byte:
///
/// 1. **Spawn side** — [`manager::start_exe_mode_for_runner`] exports it to the
///    child as `QONTINUI_INSTANCE_ROOT` (the whole subject lives under it — see
///    [`instance_root`]) AND as BOTH `QONTINUI_CONFIG_DIR` and
///    `QONTINUI_SECURE_STORAGE_DIR`.
///    The runner prefers those env vars over its
///    `dirs::data_local_dir()/com.qontinui.runner` fallback (`auth.rs`,
///    `secure_storage.rs`, `pair.rs` all read the env var first), so for a
///    supervisor-spawned runner this is the *only* directory its pairing and
///    token cache are ever loaded from.
/// 2. **Profile-write side** — `routes::runners::apply_paired_profile_for_spawn`
///    copies the requested `paired_profile_id` snapshot INTO it before the
///    child process starts.
/// 3. **Removal side** — [`remove_instance_config_dir`] reaps it when
///    the runner is torn down, always through
///    [`manager::reap_runner_instance_state`] (and never on the stop half of
///    a temp runner's restart, which must come back still paired).
/// 4. **Pair side** — `routes::runners_pair::pair_with_token` (with
///    `target_runner_id`) exports it to the `qontinui_profile` child as
///    `QONTINUI_SECURE_STORAGE_DIR` and reads `paired_user.json` back from it,
///    so an existing runner can be paired in place.
///
/// None of the four may compute this path independently. They used to: the
/// profile-write side copied into the shared `data_local_dir()` fallback while
/// the spawn side pointed the child at the per-instance dir. Every
/// `POST /runners/spawn-test {"paired_profile_id": …}` therefore reported
/// success and produced an UNPAIRED runner that logged `provisioning gate
/// (advisory): runner has NO live coord device JWT` every 15s. Funnelling all
/// call sites through one function is what makes that divergence impossible.
///
/// Note on placement: this and its remover live here, not in [`windows`],
/// because that module is `#[cfg(target_os = "windows")]` while all four sides
/// are cross-platform (CI builds this crate on Linux).
///
/// `<config_dir>` is `dirs`' ([`crate::config::AmbientUserDirs::config_dir`]):
/// the platform's in production, none in a unit-test build, a tempdir's under
/// [`crate::config::config_over_an_empty_runner_tree`]. Every caller passes its
/// state's `config.ambient_user_dirs`, so the four sides above resolve one dir
/// in a test as they do in production.
///
/// Returns `None` when `dirs` has no config dir, or when `runner_id` is
/// degenerate (empty, or containing a path separator or `..`). Callers must
/// treat that as a hard failure — silently falling back to a shared directory
/// is precisely the bug described above.
///
/// The id guard mirrors the traversal rejection in
/// `routes::runners::apply_paired_profile`. It matters because
/// `PathBuf::join("")` does NOT descend: `instance_config_dir("")` would
/// otherwise return the `instances/` PARENT, and
/// [`remove_instance_config_dir`] would `remove_dir_all` every
/// runner's instance dir (its `is_primary` flag does not guard that). Ids are
/// server-generated today, so this is unreachable — but this function is `pub`
/// and is the single source of truth for every call site that resolves the dir
/// (spawn, pair, paired-state copy, teardown), so the guard is worth its two
/// comparisons.
pub fn instance_config_dir(
    dirs: &crate::config::AmbientUserDirs,
    runner_id: &str,
) -> Option<PathBuf> {
    if runner_id.is_empty() || runner_id.contains(['/', '\\']) || runner_id.contains("..") {
        return None;
    }
    dirs.config_dir().map(|d| {
        d.join("com.qontinui.runner")
            .join("instances")
            .join(runner_id)
    })
}

/// Reap a non-primary runner's [`instance_config_dir`] — its per-instance
/// config + secure-storage dir, which holds a COPY of a pairing
/// (`paired_user.json`) and the encrypted token cache (`auth_tokens.enc`) once
/// spawn-test has applied a paired profile or the primary snapshot.
///
/// Cross-platform on purpose. It used to live in the Windows-only module, so on
/// Linux nothing ever deleted these dirs; once a default spawn-test began
/// copying the primary's credential store into one (plan
/// `2026-09-23-conductor-e2e-phase1-defects`, S-4), every temp spawn on Linux
/// would have left a copy behind for good.
///
/// Returns `Ok(true)` when a dir was removed, `Ok(false)` when there was none.
/// Refuses the primary outright.
pub async fn remove_instance_config_dir(
    dirs: &crate::config::AmbientUserDirs,
    runner_id: &str,
    is_primary: bool,
) -> anyhow::Result<bool> {
    if is_primary {
        anyhow::bail!("refusing to remove the primary runner's instance config dir");
    }
    // Resolve through the shared helper, never inline: the reaper must delete
    // exactly the directory the spawn side exported as
    // `QONTINUI_SECURE_STORAGE_DIR` and the paired-profile writer copied into.
    let Some(dir) = crate::process::instance_config_dir(dirs, runner_id) else {
        return Ok(false);
    };
    if !dir.exists() {
        return Ok(false);
    }
    match tokio::fs::remove_dir_all(&dir).await {
        Ok(()) => {
            tracing::info!(
                "Removed instance config dir for runner '{}' at {:?}",
                runner_id,
                dir
            );
            Ok(true)
        }
        Err(e) => {
            tracing::warn!(
                "Failed to remove instance config dir for runner '{}' at {:?}: {}",
                runner_id,
                dir,
                e
            );
            Err(e.into())
        }
    }
}

/// The PRIMARY runner's paired-state directory —
/// `dirs::data_local_dir()/com.qontinui.runner`, where it keeps
/// `paired_user.json` and `auth_tokens.enc`.
///
/// The primary runs with no `QONTINUI_SECURE_STORAGE_DIR` override (only
/// non-primary spawns get [`instance_config_dir`]), so both files sit at the
/// runner's own fallback: `SecureStorage::new()` in qontinui-runner
/// `src-tauri/src/secure_storage.rs` and `paired_user_path` in `pair.rs`.
/// `spawn-test` without a `paired_profile_id` snapshots this dir into the temp
/// runner's instance dir (`routes::runners::apply_primary_paired_snapshot`).
///
/// Returns `None` only when `dirs` has no data-local dir
/// ([`crate::config::AmbientUserDirs::data_local_dir`]).
pub fn primary_paired_state_dir(dirs: &crate::config::AmbientUserDirs) -> Option<PathBuf> {
    dirs.data_local_dir().map(|d| d.join("com.qontinui.runner"))
}

/// The value a temp runner is given as its `QONTINUI_INSTANCE_NAME` — i.e.
/// **the runner's own unique id**, never anything derived from its port.
///
/// The runner keys its entire `instance-<sanitized_name>` app-data tree off
/// this string (`qontinui-runner` `src-tauri/src/instance.rs:scope_path`),
/// including `terminal-sessions.json`. It used to be `format!("test-{port}")`,
/// and temp ports are recycled inside a 23-slot range (9877-9899) — so two
/// sequential temp runners on the same port resolved to the SAME instance dir
/// and the second inherited the first's live terminal-session registry. Plan
/// `2026-07-20-runner-port-keyed-state-inheritance` moved that store off a
/// `-<port>` *filename* onto an instance key that was itself port-derived: the
/// inheritance was renamed, not removed.
///
/// The id (`test-<hex-millis>-<hex-seq>`, minted by `routes::runners::uuid_simple`) is already
/// unique per spawn and already keys every other per-instance resource — the
/// config/secure-storage dir ([`instance_config_dir`]), the
/// WebView2 profile, and `QONTINUI_RUNNER_ID` itself. Reusing it here is what
/// keeps the name and the id from drifting apart again; no second uuid is
/// minted.
///
/// **Teardown follows automatically** because every removal site reads
/// `managed.config.name`. There are **five**:
///
/// 1. `routes::runners::remove_runner` (the `DELETE` handler)
/// 2. `routes::runners::purge_stale_test_runners_core`
/// 3. `process::manager::stop_runner_by_id` (auto-remove arm, skipped on the
///    stop half of a restart)
/// 4. `process::manager::restart_runner_by_id` (a failed restart that never
///    re-registered the id)
/// 5. `process::manager::reap_stale_test_runners` (the periodic sweep — and the
///    one that can now kill a *live* runner for age)
///
/// All five go through [`manager::reap_runner_instance_state`], which hands
/// that value to [`remove_runner_app_data_dirs`],
/// whose sanitizer ([`sanitize_instance_name`]) mirrors the
/// runner's. The id's alphabet is `[0-9a-f-]`, so it survives both sanitizers
/// unchanged (identity mapping) and the dir removed is exactly the dir created
/// — pinned by
/// `process::tests::temp_runner_instance_name_survives_the_app_data_sanitizer`.
///
/// **Legacy trees are permanently orphaned by this change.** Up to 23
/// `instance-test-9877` … `instance-test-9899` trees (and their stale
/// `terminal-sessions.json`) exist on machines that ran the old scheme. Nothing
/// will ever key onto those names again, so nothing reuses them — which is the
/// point — and nothing removes them either. Bounded (≤23 dirs, one per port
/// slot) and harmless, but it makes permanent the orphaned-file janitor that
/// `2026-07-20-runner-port-keyed-state-inheritance` §7 deferred. That janitor is
/// now the only thing that will ever clean them up.
///
/// Note this deliberately does NOT change
/// [`crate::config::SupervisorConfig::runner_exe_copy_path`], which stays
/// port-keyed on purpose (a per-spawn exe path re-triggers a Windows Firewall
/// prompt on every cold spawn).
pub(crate) fn temp_runner_instance_name(id: &str) -> String {
    id.to_string()
}

/// Map a runner's `QONTINUI_INSTANCE_NAME` to the directory-safe form the
/// runner itself uses: keep `[A-Za-z0-9-_]`, replace everything else with `_`.
///
/// **Byte-for-byte mirror of `qontinui-runner`
/// `src-tauri/src/instance.rs:sanitize()`**, which is what `instance::scope_path`
/// applies when it creates the `instance-<sanitized>` app-data tree. This
/// module's own [`remove_runner_app_data_dirs`] is the consumer: it must
/// reconstruct exactly the directory the runner created, or teardown deletes
/// nothing while the real tree leaks — silently, and once per spawn.
pub(crate) fn sanitize_instance_name(runner_name: &str) -> String {
    runner_name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// The key two runner names collide on: [`sanitize_instance_name`], then
/// ASCII-lowercased. Two runners whose names share it share one
/// `instance-<name>` app-data tree on a case-folding filesystem (Windows,
/// macOS default), and on every filesystem when the names differ only in
/// characters the sanitizer folds (`a b` and `a_b`). Registration refuses a
/// name whose key a registered runner already holds
/// (`routes::runners::refuse_colliding_runner_name`, `settings::add_runner`).
pub(crate) fn instance_name_collision_key(runner_name: &str) -> String {
    sanitize_instance_name(runner_name).to_ascii_lowercase()
}

/// Whether two runner names resolve to the SAME `instance-<name>` directories
/// on this platform: the sanitized names are equal, compared case-
/// insensitively where the filesystem is (Windows, macOS) and exactly on
/// Linux. Narrower than [`instance_name_collision_key`], which refuses a
/// registration conservatively; a teardown deciding whether a tree is shared
/// needs the exact answer, or a case-only legacy pair strands a tree on Linux.
/// It assumes each platform's default filesystem: a case-folding Linux mount
/// or a case-sensitive APFS volume is read wrongly.
pub(crate) fn instance_trees_shared(a: &str, b: &str) -> bool {
    let (a, b) = (sanitize_instance_name(a), sanitize_instance_name(b));
    if cfg!(target_os = "linux") {
        a == b
    } else {
        a.eq_ignore_ascii_case(&b)
    }
}

/// Every base location under which `qontinui-runner`'s `instance::scope_path()`
/// helper may have written an `instance-<sanitized_name>` per-instance tree —
/// dev logs, macros/ai-workflows, prompts/playwright/contexts, and the Restate
/// journal — mirroring exactly the bases the runner itself resolves:
///
/// - dev-logs (`paths.rs::get_default_dev_logs_dir`):
///   `dirs::data_local_dir()/qontinui-runner/dev-logs`
/// - macros / ai_workflows (e.g. `macros.rs::get_storage_dir`):
///   `dirs::data_local_dir()/qontinui-runner`
/// - prompts / playwright / contexts (e.g. `prompts.rs::get_prompts_path`):
///   `dirs::config_dir()/com.qontinui.runner`
/// - Restate journal (`restate/config.rs::resolve_data_dir`, whose
///   `app_data_dir` argument is `dirs::data_dir().join("qontinui-runner")` —
///   see `main.rs`'s Restate-injection block):
///   `dirs::data_dir()/qontinui-runner/restate/data`
///
/// `data_local_dir()`, `data_dir()` and `config_dir()` resolve to Windows'
/// local/roaming AppData the same way the runner's own calls do (`config_dir()`
/// and `data_dir()` are the SAME roaming folder on Windows), so this is one
/// cross-platform resolution rather than a Windows-only one plus a guessed
/// non-Windows arm. A base that fails to resolve on this platform contributes
/// no candidate rather than erroring — the caller treats a missing candidate
/// exactly like one that resolved but does not exist on disk.
///
/// A fifth candidate, `data_local_dir()/com.qontinui.runner`, is included
/// purely for parity with the Windows-only predecessor this replaces, which
/// probed BOTH `LOCALAPPDATA\com.qontinui.runner` and
/// `APPDATA\com.qontinui.runner`. No current runner code path was found that
/// writes there — every verified `com.qontinui.runner` consumer resolves
/// through `config_dir()` (roaming) — but dropping it would be a Windows
/// behavior change this commit does not intend, and probing one extra path
/// that never exists costs nothing.
///
/// The bases are `dirs`' ([`crate::config::AmbientUserDirs`]), so a unit test's
/// teardown probes its tempdir's, not the operator's.
fn app_data_dir_candidates(dirs: &crate::config::AmbientUserDirs, subdir: &str) -> Vec<PathBuf> {
    let data_local = dirs.data_local_dir();
    let data = dirs.data_dir();
    let config = dirs.config_dir();
    [
        data_local
            .as_ref()
            .map(|p| p.join("qontinui-runner").join("dev-logs").join(subdir)),
        data_local
            .as_ref()
            .map(|p| p.join("qontinui-runner").join(subdir)),
        data_local
            .as_ref()
            .map(|p| p.join("com.qontinui.runner").join(subdir)),
        config
            .as_ref()
            .map(|p| p.join("com.qontinui.runner").join(subdir)),
        data.as_ref().map(|p| {
            p.join("qontinui-runner")
                .join("restate")
                .join("data")
                .join(subdir)
        }),
    ]
    .into_iter()
    .flatten()
    .collect()
}

/// The `instance-<name>` app-data directories that exist right now, among the
/// candidates [`remove_runner_app_data_dirs`] would remove. A spawn records
/// them before its start, so a teardown of that spawn can remove only what the
/// spawn itself created ([`remove_runner_app_data_dirs_created_since`]).
pub(crate) fn existing_runner_app_data_dirs(
    dirs: &crate::config::AmbientUserDirs,
    runner_name: &str,
) -> Vec<PathBuf> {
    let subdir = format!("instance-{}", sanitize_instance_name(runner_name));
    app_data_dir_candidates(dirs, &subdir)
        .into_iter()
        .filter(|p| p.exists())
        .collect()
}

/// [`remove_runner_app_data_dirs`], sparing every directory in `preexisting`
/// (what [`existing_runner_app_data_dirs`] found before the spawn started).
///
/// For the teardown of a refused spawn: the name was refused on collision only
/// within this supervisor's registry, and the trees live in per-user data dirs
/// that another supervisor instance, or a hand-launched runner with the same
/// `QONTINUI_INSTANCE_NAME`, can be using. A tree that existed before this
/// spawn is not provably its own, so it is kept. A tree a foreign runner
/// created during this spawn's start is not distinguishable and is removed.
pub(crate) async fn remove_runner_app_data_dirs_created_since(
    dirs: &crate::config::AmbientUserDirs,
    runner_name: &str,
    preexisting: &[PathBuf],
) -> anyhow::Result<u32> {
    remove_app_data_dirs_sparing(dirs, runner_name, false, preexisting).await
}

/// Remove per-instance app-data directories for a non-primary runner.
///
/// The runner's `crate::instance::scope_path()` helper writes per-runner dev
/// logs, macros, prompts, playwright tests, contexts, and Restate journals
/// under an `instance-<sanitized_name>` subdirectory of several base
/// locations ([`app_data_dir_candidates`]). When a temp runner is deleted we
/// clean these up so disk usage doesn't grow unbounded.
///
/// `runner_name` must be the `managed.config.name` value that the supervisor
/// passed to the runner as `QONTINUI_INSTANCE_NAME`. For a **temp** runner
/// that value now IS the runner id ([`temp_runner_instance_name`]) — it used
/// to be `test-<port>`, which made two spawns on a recycled port share one
/// `instance-<name>` tree. Keep resolving it from `config.name` rather than
/// substituting `config.id` at a call site: named runners still carry an
/// operator-supplied name, and the two keys must not be assumed equal.
///
/// Cross-platform on purpose, like [`remove_instance_config_dir`] beside it.
/// It used to be `windows::remove_runner_app_data_dirs`, gated
/// `#[cfg(target_os = "windows")]` at every call site — so on Linux, where
/// `qontinui-supervisor` `#197` (plan `2026-09-23-conductor-e2e-phase1-defects`,
/// S-1..S-3) just made temp runners actually survive to populate these trees,
/// nothing ever reaped them. Every candidate is still probed even when several
/// resolve to the same directory on a given platform (Windows: `config_dir()`
/// and `data_dir()` coincide) — `path.exists()` makes the duplicate a no-op,
/// not a double-count.
///
/// Refuses to touch anything for primary runners as a safety check.
pub async fn remove_runner_app_data_dirs(
    dirs: &crate::config::AmbientUserDirs,
    runner_name: &str,
    is_primary: bool,
) -> anyhow::Result<u32> {
    remove_app_data_dirs_sparing(dirs, runner_name, is_primary, &[]).await
}

async fn remove_app_data_dirs_sparing(
    dirs: &crate::config::AmbientUserDirs,
    runner_name: &str,
    is_primary: bool,
    spare: &[PathBuf],
) -> anyhow::Result<u32> {
    if is_primary {
        anyhow::bail!("refusing to remove the primary runner's app data dirs");
    }

    let subdir = format!("instance-{}", sanitize_instance_name(runner_name));
    let mut removed = 0u32;
    for path in app_data_dir_candidates(dirs, &subdir) {
        if !path.exists() {
            continue;
        }
        if spare.contains(&path) {
            tracing::info!(
                "Keeping per-instance app data for runner '{}' at {:?}: it existed before this \
                 spawn started",
                runner_name,
                path
            );
            continue;
        }
        match tokio::fs::remove_dir_all(&path).await {
            Ok(()) => {
                tracing::info!(
                    "Removed per-instance app data for runner '{}' at {:?}",
                    runner_name,
                    path
                );
                removed += 1;
            }
            Err(e) => {
                tracing::warn!(
                    "Failed to remove per-instance app data at {:?}: {}",
                    path,
                    e
                );
            }
        }
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::{instance_config_dir, sanitize_instance_name};
    use crate::config::AmbientUserDirs;

    /// The sanitizer still agrees with the runner's `sanitize()` on the exact
    /// cases the runner pins (`instance.rs::sanitize_keeps_safe_chars`).
    #[test]
    fn sanitize_instance_name_mirrors_the_runner_side_sanitizer() {
        assert_eq!(sanitize_instance_name("test-runner_1"), "test-runner_1");
        assert_eq!(sanitize_instance_name("abc/def"), "abc_def");
        assert_eq!(sanitize_instance_name("weird name!"), "weird_name_");
    }

    /// The instance name a temp spawn mints must survive the app-data
    /// sanitizer **unchanged**, so the tree teardown removes is exactly the
    /// tree the runner created.
    ///
    /// [`temp_runner_instance_name`] returns the runner id
    /// (`test-<hex-millis>-<hex-seq>`), whose alphabet is `[0-9a-f-]` — every
    /// character is already in the keep-set of BOTH [`sanitize_instance_name`]
    /// and the runner's `instance.rs:sanitize()`, so the mapping is the
    /// identity and the two repos cannot disagree about the resulting
    /// `instance-<name>` dir.
    ///
    /// This is the "worse than the bug" risk from plan
    /// `2026-08-10-temp-runner-session-restore-isolation`: re-keying
    /// `QONTINUI_INSTANCE_NAME` while teardown still resolves the old key turns
    /// one reused directory into unbounded per-spawn clutter.
    #[test]
    fn temp_runner_instance_name_survives_the_app_data_sanitizer() {
        for id in [
            "test-19fe1161aa3-0".to_string(),
            "test-1a02b3c4d5e-ff".to_string(),
            format!("test-{:x}-{:x}", u64::MAX, u32::MAX),
        ] {
            let name = super::temp_runner_instance_name(&id);
            assert_eq!(
                sanitize_instance_name(&name),
                name,
                "the minted instance name {name:?} must be its own sanitized form — \
                 otherwise the runner creates instance-<sanitized> while teardown \
                 targets a different string"
            );
        }
    }

    /// A tempdir's per-user dirs ([`AmbientUserDirs::At`]), so a test here
    /// writes nothing outside it. Hold the `TempDir` for the test's lifetime.
    fn temp_user_dirs() -> (AmbientUserDirs, tempfile::TempDir) {
        let root = tempfile::TempDir::new().expect("tempdir");
        (AmbientUserDirs::At(root.path().join("user-dirs")), root)
    }

    /// A degenerate id must resolve to `None`, never to a path.
    ///
    /// `""` is the dangerous one: `PathBuf::join("")` does not descend, so
    /// without the guard the helper hands back the shared `instances/` parent
    /// and the reaper wipes every instance dir on the box. The separator and
    /// `..` cases are the same traversal class `apply_paired_profile` rejects.
    #[test]
    fn instance_config_dir_rejects_degenerate_ids() {
        let (dirs, _root) = temp_user_dirs();
        for bad in ["", "a/b", "a\\b", ".."] {
            assert_eq!(
                instance_config_dir(&dirs, bad),
                None,
                "instance_config_dir({bad:?}) must be None — it escapes or collapses to the \
                 shared instances/ parent"
            );
        }
    }

    /// The happy path still resolves, so the guard cannot be satisfied by
    /// simply returning `None` everywhere, and it resolves under the dirs it
    /// was given.
    #[test]
    fn instance_config_dir_accepts_a_normal_runner_id() {
        let (dirs, _root) = temp_user_dirs();
        let dir = instance_config_dir(&dirs, "test-9877").expect("normal id must resolve");
        assert_eq!(
            dir,
            dirs.config_dir()
                .expect("At has a config dir")
                .join("com.qontinui.runner")
                .join("instances")
                .join("test-9877")
        );
    }

    /// With no per-user dirs there is no instance root, so a test-build start
    /// refuses rather than fall back to a shared dir.
    #[test]
    fn no_user_dirs_resolve_no_instance_root() {
        assert_eq!(
            instance_config_dir(&AmbientUserDirs::Ignore, "test-9877"),
            None
        );
    }

    /// The write side and the reap side must resolve the SAME directory.
    ///
    /// If they diverge, a spawn writes a runner's pairing into a directory the
    /// reaper never visits — the instance dirs leak, and (worse) whichever side
    /// is wrong is silently wrong, exactly like the `paired_profile_id` copy
    /// that landed in `data_local_dir()` while the child read the per-instance
    /// dir. Asserted behaviourally rather than by re-deriving the path: we
    /// create the dir at `instance_config_dir(id)`, hand only the id to
    /// `remove_instance_config_dir`, and require it to report a real removal
    /// (`Ok(true)` — it returns `Ok(false)` for a dir it does not find).
    #[tokio::test]
    async fn instance_config_dir_and_remover_agree_on_path() {
        let (dirs, _root) = temp_user_dirs();
        let runner_id = "test-instance-config-dir-selftest";
        let dir = instance_config_dir(&dirs, runner_id).expect("At resolves an instance root");
        std::fs::create_dir_all(&dir).expect("create instance dir");
        std::fs::write(dir.join("paired_user.json"), b"{}").expect("write marker");

        let removed = super::remove_instance_config_dir(&dirs, runner_id, false)
            .await
            .expect("remover must not error");

        assert!(
            removed,
            "remove_instance_config_dir did not find the dir instance_config_dir() \
             created at {dir:?} — the write side and the reap side have diverged"
        );
        assert!(!dir.exists(), "instance dir must be gone after removal");
    }

    /// The reaper refuses primaries outright, so a mis-keyed call can never
    /// delete the operator's own runner config.
    #[tokio::test]
    async fn instance_config_dir_remover_refuses_primary() {
        let (dirs, _root) = temp_user_dirs();
        assert!(super::remove_instance_config_dir(&dirs, "primary", true)
            .await
            .is_err());
    }

    // --- remove_runner_app_data_dirs (app-data instance-tree reaper) ------

    /// Every base resolves under the dirs it was given, as a distinct
    /// candidate ending in the `instance-<name>` subdir — so a caller that
    /// creates markers at each and calls the remover can expect them all gone.
    #[test]
    fn app_data_dir_candidates_all_end_in_the_subdir() {
        let (dirs, root) = temp_user_dirs();
        let mut candidates = super::app_data_dir_candidates(&dirs, "instance-selftest");
        assert_eq!(candidates.len(), 5, "{candidates:?}");
        for c in &candidates {
            assert!(
                c.ends_with("instance-selftest") && c.starts_with(root.path()),
                "{c:?} does not end with the instance subdir inside {:?}",
                root.path()
            );
        }
        candidates.sort();
        candidates.dedup();
        assert_eq!(candidates.len(), 5, "the five bases are distinct under At");
    }

    /// The write side (the runner's own `instance::scope_path()`, mirrored
    /// here as [`super::app_data_dir_candidates`]) and the reap side
    /// ([`super::remove_runner_app_data_dirs`]) must resolve the SAME
    /// directories — same shape as `instance_config_dir_and_remover_agree_on_path`
    /// above, for the sibling leak class this reaper closes: it used to be
    /// Windows-only (`windows::remove_runner_app_data_dirs`), so on Linux —
    /// where qontinui-supervisor #197 just made temp runners survive to
    /// populate these trees at all — nothing ever reaped them.
    #[tokio::test]
    async fn remove_runner_app_data_dirs_removes_every_resolved_candidate() {
        let (dirs, _root) = temp_user_dirs();
        let runner_name = "app-data-selftest";
        let subdir = format!("instance-{}", sanitize_instance_name(runner_name));
        let candidates = super::app_data_dir_candidates(&dirs, &subdir);
        assert_eq!(candidates.len(), 5, "{candidates:?}");
        for dir in &candidates {
            std::fs::create_dir_all(dir).expect("create candidate dir");
            std::fs::write(dir.join("marker.json"), b"{}").expect("write marker");
        }

        let removed = super::remove_runner_app_data_dirs(&dirs, runner_name, false)
            .await
            .expect("remover must not error");

        assert_eq!(
            removed as usize,
            candidates.len(),
            "remove_runner_app_data_dirs did not remove every candidate \
             app_data_dir_candidates resolved — the write side and the reap side \
             have diverged"
        );
        for dir in &candidates {
            assert!(!dir.exists(), "{dir:?} must be gone after removal");
        }
    }

    /// Refuses primaries outright, mirroring `remove_instance_config_dir`'s
    /// guard — a mis-keyed call can never delete the operator's own runner
    /// data.
    #[tokio::test]
    async fn remove_runner_app_data_dirs_refuses_primary() {
        let (dirs, _root) = temp_user_dirs();
        assert!(super::remove_runner_app_data_dirs(&dirs, "primary", true)
            .await
            .is_err());
    }
}
