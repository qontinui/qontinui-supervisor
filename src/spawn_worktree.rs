//! Managed detached git worktrees for `POST /runners/spawn-test {git_ref}`.
//!
//! The supervisor normally rebuilds `state.config.project_dir` — the live
//! runner working tree. When that tree is parked on a broken or foreign
//! branch (common in the multi-agent flow), `spawn-test {rebuild:true}`
//! compiles whatever is checked out and there's no way to obtain a temp
//! runner that reflects `origin/main` (or any other ref) for diagnostics.
//!
//! This module materializes a *stable, detached* worktree at a known ref so
//! the build's provenance is the ref the caller asked for — never the live
//! tree. On any git failure it returns a clear [`SupervisorError`]; it never
//! silently falls back to the live tree (that would defeat the whole point).
//!
//! ## Placement invariant + pinned-schemas isolation
//!
//! The runner crate's `src-tauri/Cargo.toml` declares upward-relative cargo
//! path-deps:
//!
//! ```toml
//! qontinui-types      = { path = "../../qontinui-schemas/rust", ... }
//! qontinui-vision-core = { path = "../../qontinui-schemas/rust-vision-core", ... }
//! ```
//!
//! From `<runner_wt>/src-tauri/`, `../../qontinui-schemas/rust` resolves to
//! the directory two levels above the `src-tauri` dir.
//!
//! An earlier layout placed the runner worktree FLAT at
//! `<workspace_root>/.spawn-<ref>/`, so `../../qontinui-schemas/rust`
//! resolved to the SHARED `<workspace_root>/qontinui-schemas/rust` checkout.
//! That shared checkout is routinely parked on a WIP branch by a concurrent
//! session, so a clean `origin/main` spawn build failed through no fault of
//! the requested ref (qontinui-supervisor#... — "shared path-dep drift").
//!
//! To isolate the build from shared-checkout state we now nest BOTH repos one
//! level deeper under a per-ref container dir:
//!
//! ```text
//! <workspace_root>/.spawn-<ref>/
//!   qontinui-runner/             ← detached worktree at the requested ref
//!     src-tauri/Cargo.toml       ← path = "../../qontinui-schemas/rust"
//!   qontinui-schemas/            ← detached worktree at the runner's declared pin
//!     rust/ rust-vision-core/
//! ```
//!
//! From `<container>/qontinui-runner/src-tauri/`, `../../qontinui-schemas/rust`
//! now resolves to `<container>/qontinui-schemas/rust` — the pinned worktree,
//! fully isolated from whatever branch the shared schemas checkout is on.
//! The schemas worktree is created from the SHARED `qontinui-schemas` repo
//! (which has the git object history) and checked out detached, re-pinned on
//! every reuse.
//!
//! ## Which schemas commit
//!
//! The commit the runner tree at the requested ref DECLARES in
//! `.github/sibling-pins.conf` (the `qontinui/qontinui-schemas <sha>` line):
//! the pin that ref's own CI builds against, except where a coord dep-edge
//! label pairs the ref with a schemas PR (CI then checks out the partner
//! PR's head, which no spawn of the bare ref reproduces). Only a tree that
//! declares no schemas pin falls back to `origin/main`. Pinning `origin/main`
//! unconditionally broke every temp-runner and primary build of runner main
//! whenever schemas had landed a change runner main had not yet adapted to
//! (a schemas-leads window): 2026-11-11, schemas 6.2.0 removed four
//! `verification` types that runner main still imported, and `spawn-test`
//! for runner `bb421e28c` failed with four `E0425`s while the runner's own
//! pin (`9f4f7b60`, 6.1.0) built clean. A malformed declared pin is an error,
//! never a silent fall back to `origin/main`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;
use tokio::process::Command;

use crate::error::SupervisorError;

/// Sanitize a git ref into a filesystem-safe directory component: every
/// character outside `[A-Za-z0-9._-]` becomes `_`. Keeps the mapping stable
/// (same ref ⇒ same worktree dir ⇒ reused across requests).
pub fn sanitize_ref(git_ref: &str) -> String {
    let s: String = git_ref
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if s.is_empty() {
        "_".to_string()
    } else {
        s
    }
}

/// Walk up from `project_dir` (the runner `src-tauri`) to the nearest
/// ancestor that contains a `.git` entry (file or dir — `.git` is a *file*
/// inside a worktree). Returns the repo root.
///
/// Handles both layouts: `project_dir` being `<repo>/src-tauri` (the usual
/// case) and `project_dir` itself being the repo root.
pub fn find_repo_root(project_dir: &Path) -> Result<PathBuf, SupervisorError> {
    let mut cur: Option<&Path> = Some(project_dir);
    while let Some(dir) = cur {
        if dir.join(".git").exists() {
            return Ok(dir.to_path_buf());
        }
        cur = dir.parent();
    }
    Err(SupervisorError::Validation(format!(
        "could not locate a git repo root at or above project_dir {:?} (no .git found)",
        project_dir
    )))
}

/// Max number of ancestor levels we'll walk from `project_dir` looking for
/// the workspace root. The expected depth is 2 (`.../qontinui-runner/src-tauri`
/// → `.../qontinui-runner` → `.../<workspace>`); 6 gives generous slack for
/// nested checkouts (e.g. worktree shells under `D:/qontinui-root.wt/<wt>/`)
/// without devolving into "search the whole filesystem".
const WORKSPACE_ROOT_WALK_CAP: usize = 6;

/// Test-only: a directory under `base` nested deeper than
/// [`WORKSPACE_ROOT_WALK_CAP`], so a walk from it (or from anything below it)
/// never leaves `base`. A test that expects the walk to FAIL must start below
/// this: otherwise the walk reaches the tempdir's own ancestors, and a host
/// whose temp root sits beside real `qontinui-runner/` and `qontinui-schemas/`
/// checkouts (a self-hosted CI runner's `_work/`, whose `TMPDIR` is
/// `_work/_temp/tmp`) satisfies it there.
#[cfg(test)]
pub(crate) fn beyond_walk_cap(base: &Path) -> PathBuf {
    (0..=WORKSPACE_ROOT_WALK_CAP).fold(base.to_path_buf(), |p, i| p.join(format!("pad{i}")))
}

/// Returns the workspace root: the directory that contains BOTH `qontinui-runner`
/// AND `qontinui-schemas` (siblings under the same parent). Walks up from
/// `project_dir`. Required so the per-ref spawn container can sit at the same
/// level as `qontinui-runner` and so the schemas worktree can be created from
/// the shared `<workspace_root>/qontinui-schemas` repo.
///
/// Cap: walks at most [`WORKSPACE_ROOT_WALK_CAP`] ancestor levels before
/// giving up. On failure returns a [`SupervisorError::Validation`] listing
/// every directory it inspected — this is *intentionally noisy* because the
/// previous bug (#40 P1) was a silent fallback to the wrong placement.
pub fn derive_workspace_root(project_dir: &Path) -> Result<PathBuf, SupervisorError> {
    let mut searched: Vec<PathBuf> = Vec::new();
    let mut cur: Option<&Path> = Some(project_dir);
    for _ in 0..=WORKSPACE_ROOT_WALK_CAP {
        let dir = match cur {
            Some(d) => d,
            None => break,
        };
        searched.push(dir.to_path_buf());
        if dir.join("qontinui-runner").is_dir() && dir.join("qontinui-schemas").is_dir() {
            return Ok(dir.to_path_buf());
        }
        cur = dir.parent();
    }
    Err(SupervisorError::Validation(format!(
        "could not derive workspace root from project_dir {:?}: walked {} ancestor(s) \
         looking for a directory containing BOTH `qontinui-runner/` and \
         `qontinui-schemas/` (this invariant is required so spawn-worktree \
         path-deps `../../qontinui-schemas/...` resolve correctly). \
         Searched: {:?}",
        project_dir,
        searched.len(),
        searched
    )))
}

/// Run a git command, returning a clear `SupervisorError::Process` on
/// non-zero exit or spawn failure. `quiet_offline_ok` makes a failed
/// `fetch` non-fatal (offline tolerance) — the caller still validates the
/// ref via the subsequent checkout/rev-parse.
async fn git(args: &[&str], cwd: &Path, quiet_offline_ok: bool) -> Result<String, SupervisorError> {
    let output = Command::new("git")
        .args(args)
        .current_dir(cwd)
        .output()
        .await
        .map_err(|e| {
            SupervisorError::Process(format!("failed to spawn `git {}`: {}", args.join(" "), e))
        })?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    } else if quiet_offline_ok {
        // Best-effort fetch: tolerate offline / transient remote errors.
        Ok(String::new())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        Err(SupervisorError::Process(format!(
            "`git {}` (in {:?}) failed with {}: {}",
            args.join(" "),
            cwd,
            output.status,
            stderr.trim()
        )))
    }
}

/// A best-effort `git fetch`, bounded by
/// [`crate::git_provenance::fetch_timeout`]. Never fails the caller: a fetch
/// that errors or overruns leaves the refs already present (logged at WARN),
/// and the ref is validated by the checkout / rev-parse that follows. The
/// overrun child is not killed (`git` sets no `kill_on_drop`): it is left to
/// finish on its own rather than interrupted mid-write.
async fn fetch_best_effort(args: &[&str], cwd: &Path) {
    let budget = crate::git_provenance::fetch_timeout();
    match tokio::time::timeout(budget, git(args, cwd, false)).await {
        Ok(Ok(_)) => {}
        Ok(Err(e)) => {
            tracing::warn!("spawn-worktree: {e}; continuing with the refs already present")
        }
        Err(_) => tracing::warn!(
            "spawn-worktree: `git {}` in {:?} exceeded {}s and was abandoned; continuing \
             with the refs already present",
            args.join(" "),
            cwd,
            budget.as_secs()
        ),
    }
}

/// One of [`prepare_worktree_at`]'s fetches. `pinned` (the primary build, which
/// holds the primary build lock as well as the container) gets the deadline of
/// [`fetch_best_effort`]. A spawn-test waits its fetch out, so a slow remote
/// never makes it build an older ref.
async fn fetch_for(pinned: bool, args: &[&str], cwd: &Path) -> Result<(), SupervisorError> {
    if pinned {
        fetch_best_effort(args, cwd).await;
        Ok(())
    } else {
        git(args, cwd, true).await.map(|_| ())
    }
}

/// Whether `s` is a full hex object name (SHA-1 or SHA-256), as opposed to a
/// branch, tag or abbreviated sha.
pub(crate) fn is_full_sha(s: &str) -> bool {
    matches!(s.len(), 40 | 64) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Whether `checkout` needs no fetch: a full sha that ALREADY names a commit
/// in `repo_root`'s object database (worktrees share it). Anything else — a
/// branch, a tag, or a full sha pushed since the last fetch (a spawn-test
/// `git_ref` may name one) — is fetched first.
/// Bounded (10 s), and with lazy fetching off on git >= 2.45
/// (`GIT_NO_LAZY_FETCH`; an older git ignores it, leaving the bound), so the
/// probe of a partial clone does not turn into the fetch it exists to skip.
async fn checkout_is_local_commit(repo_root: &Path, checkout: &str) -> bool {
    if !is_full_sha(checkout) {
        return false;
    }
    let probe = Command::new("git")
        .args(["cat-file", "-e", &format!("{checkout}^{{commit}}")])
        .current_dir(repo_root)
        .env("GIT_NO_LAZY_FETCH", "1")
        .kill_on_drop(true)
        .output();
    matches!(
        tokio::time::timeout(std::time::Duration::from_secs(10), probe).await,
        Ok(Ok(out)) if out.status.success()
    )
}

/// Prefix prepended to a build-failure error when [`classify_drift`] detects
/// the cargo error references a file OUTSIDE the spawn container — i.e. the
/// failure is shared path-dep drift, not the requested ref's fault.
pub const DRIFT_PREFIX: &str = "shared path-dep drift — not your ref: ";

/// Inspect a cargo build-failure error string for file paths that live
/// OUTSIDE the spawn container. With pinned-schemas isolation in place this
/// should be rare, but it catches any residual out-of-worktree leakage
/// (registry/cache issues, a future path-dep that escapes the container,
/// etc.). Returns `Some(offending_path)` if such a path is found.
///
/// Heuristic: scan for the SHARED `qontinui-schemas` checkout path (the
/// workspace-root sibling, which is what the old flat layout leaked into)
/// and for any `error[...]` line whose referenced file path is absolute and
/// does not start with the container. We keep it conservative — only the
/// shared-schemas signal and an explicit container-escape are reported, so a
/// genuine in-ref compile error never gets mislabeled as drift.
///
/// `container` is `<workspace_root>/.spawn-<ref>/`. `workspace_root` is its
/// parent; the shared schemas checkout is `<workspace_root>/qontinui-schemas`.
pub fn classify_drift(error: &str, container: &Path) -> Option<String> {
    let workspace_root = container.parent()?;
    let shared_schemas = workspace_root.join("qontinui-schemas");
    let shared_schemas_str = shared_schemas.to_string_lossy().replace('\\', "/");
    let container_str = container.to_string_lossy().replace('\\', "/");

    // Normalize the haystack so Windows backslash paths match the same way.
    let normalized = error.replace('\\', "/");

    // Direct signal: the SHARED schemas checkout appears in the error AND the
    // reference is not inside the container (the pinned worktree is inside the
    // container so a legitimate pinned-schemas error wouldn't trip this).
    if let Some(idx) = normalized.find(&shared_schemas_str) {
        // Make sure the matched occurrence isn't actually the container's own
        // (nested) `qontinui-schemas` worktree — that path starts with the
        // container prefix, so a substring search for the shared path would
        // not match it (different prefix). The find above is therefore the
        // shared checkout. Extract a readable snippet for the message.
        let snippet: String = normalized[idx..]
            .chars()
            .take_while(|c| !c.is_whitespace())
            .collect();
        return Some(snippet);
    }

    // Secondary signal: any token that looks like an absolute path the build
    // touched but that is neither inside the container nor a relative path.
    // Only fires when the workspace root itself is referenced outside the
    // container (e.g. a stray `<workspace_root>/qontinui-runner/...`).
    let ws_str = workspace_root.to_string_lossy().replace('\\', "/");
    for token in normalized.split_whitespace() {
        let tok = token.trim_matches(|c: char| c == '`' || c == '\'' || c == '"' || c == ',');
        if tok.starts_with(&ws_str)
            && !tok.starts_with(&container_str)
            && (tok.contains("/qontinui-schemas/") || tok.contains("/qontinui-runner/"))
        {
            return Some(tok.to_string());
        }
    }

    None
}

/// A prepared, isolated detached worktree at `git_ref`.
///
/// Materializes the nested-container layout described in the module docs:
/// a runner worktree at the requested ref plus a pinned `qontinui-schemas`
/// worktree at the runner tree's declared schemas pin (else `origin/main`),
/// both under `<workspace_root>/.spawn-<ref>/`.
pub struct PreparedWorktree {
    /// Per-ref container dir (`<workspace_root>/.spawn-<ref>/`). Parent of
    /// both the runner and schemas worktrees. This is what cleanup removes
    /// last, after both worktree registrations are pruned.
    pub container_path: PathBuf,
    /// Runner worktree root (`<container>/qontinui-runner`, parent of
    /// `src-tauri`). Frontend prebuild + dist live here.
    pub worktree_path: PathBuf,
    /// `<worktree_path>/src-tauri` — cargo's `current_dir` for the build.
    pub src_tauri: PathBuf,
    /// Pinned schemas worktree root (`<container>/qontinui-schemas`). The
    /// runner crate's `../../qontinui-schemas/...` path-deps resolve here.
    pub schemas_path: PathBuf,
    /// The ref the caller requested (echoed back verbatim).
    pub requested_ref: String,
    /// `git rev-parse HEAD` of the prepared runner worktree.
    pub resolved_sha: String,
    /// The ref the schemas worktree was pinned to: the runner tree's declared
    /// sha, or [`SCHEMAS_PIN_REF`] when it declares none.
    pub schemas_pin_ref: String,
    /// True when `schemas_pin_ref` came from the runner tree's
    /// `.github/sibling-pins.conf`; false for the `origin/main` fallback.
    pub schemas_pin_declared: bool,
    /// `git rev-parse HEAD` of the prepared schemas worktree.
    pub schemas_resolved_sha: String,
}

impl PreparedWorktree {
    /// One line naming the schemas commit this worktree builds against and
    /// where its pin came from, e.g. `schemas_sha=<sha> pinned to <ref>
    /// (declared in .github/sibling-pins.conf)`. Shared by the spawn-test and
    /// primary-rebuild log lines and the primary rebuild's build error, so all
    /// three word it the same way.
    pub fn schemas_pin_summary(&self) -> String {
        let source = if self.schemas_pin_declared {
            format!("declared in {SIBLING_PINS_CONF}")
        } else {
            "no declared pin; origin/main fallback".to_string()
        };
        format!(
            "schemas_sha={} pinned to {} ({})",
            self.schemas_resolved_sha, self.schemas_pin_ref, source
        )
    }
}

/// A validated, caller-owned worktree the supervisor will build *as-is*.
///
/// Returned by [`validate_existing_worktree`] for the `worktree_path`
/// provenance selector. **Deliberately NOT a [`PreparedWorktree`]:** that
/// struct carries the non-optional `container_path` + `schemas_path` fields
/// that exist precisely to feed `SpawnCleanupPaths` / `cleanup_fresh_worktree`.
/// A caller-owned checkout must NEVER enter the cleanup machinery (the caller,
/// not the supervisor, created and owns it), so this is a distinct type with no
/// cleanup paths — the "never clean up a caller-owned tree" invariant is
/// enforced at the type level, not by a runtime flag check.
#[derive(Debug)]
pub struct ValidatedExistingWorktree {
    /// Canonicalized worktree root the caller supplied (parent of `src-tauri`).
    pub worktree_path: PathBuf,
    /// `<worktree_path>/src-tauri` — cargo's `current_dir` for the build (fed
    /// to `run_cargo_build_with_dir` as the `build_dir_override`).
    pub src_tauri: PathBuf,
    /// `git -C <worktree_path> rev-parse HEAD`, best-effort. `None` when the
    /// tree isn't a git checkout (a non-repo tree still builds).
    pub resolved_sha: Option<String>,
    /// Canonicalized `../qontinui-schemas` sibling the runner crate's
    /// `../../qontinui-schemas/...` path-deps resolve to. `None` only when
    /// canonicalization of the (already-validated-present) sibling fails.
    pub schemas_path: Option<PathBuf>,
    /// `git -C <schemas_path> rev-parse HEAD`, best-effort.
    pub schemas_sha: Option<String>,
    /// True iff the resolved schemas sibling is the SHARED workspace-root
    /// `qontinui-schemas` checkout (the drift hazard the pinned-schemas
    /// containers eliminate for managed worktrees). Best-effort `false` when
    /// the workspace root can't be derived.
    pub schemas_is_shared: bool,
}

/// Best-effort `git -C <dir> rev-parse HEAD`. Returns `None` on any failure
/// (no git, not a repo, detached/empty), so a non-repo tree still builds with
/// `resolved_sha = None`.
async fn rev_parse_head_best_effort(dir: &Path) -> Option<String> {
    let dir_str = dir.to_string_lossy().to_string();
    git(&["-C", &dir_str, "rev-parse", "HEAD"], dir, false)
        .await
        .ok()
        .filter(|s| !s.is_empty())
}

/// Validate a caller-owned existing worktree/checkout for the `worktree_path`
/// provenance selector of `POST /runners/spawn-test`.
///
/// Unlike [`prepare_worktree`] this NEVER materializes or mutates anything —
/// the tree already exists and the caller owns it. Each failure is a precise
/// [`SupervisorError::Validation`] (→ HTTP 400) so a bad path never silently
/// falls back to the live tree.
///
/// Checks (in order):
/// 1. `worktree_path` exists and is a directory (canonicalized).
/// 2. It is NOT the live repo root (`worktree_path_is_live_tree`) — the new
///    param can never be used to mutate/rebuild the live tree.
/// 3. `<wt>/src-tauri/Cargo.toml` exists (`not_a_runner_worktree`).
/// 4. `<wt>/../qontinui-schemas/rust/Cargo.toml` exists — ONE level above the
///    worktree root, because the path-deps are `../../qontinui-schemas/rust`
///    relative to `src-tauri/` (`path_deps_unresolved`).
///
/// Then records schemas provenance (best-effort, never fails the call):
/// `schemas_path`, `schemas_sha`, `schemas_is_shared`, and the worktree's own
/// `resolved_sha`.
pub async fn validate_existing_worktree(
    worktree_path: &Path,
    live_repo_root: &Path,
) -> Result<ValidatedExistingWorktree, SupervisorError> {
    // 1. Exists + is a dir. Canonicalize so the live-tree comparison and the
    //    echoed path are stable absolute paths.
    let canon_wt = tokio::fs::canonicalize(worktree_path).await.map_err(|e| {
        SupervisorError::Validation(format!(
            "worktree_path {:?} does not exist or is not accessible: {}",
            worktree_path, e
        ))
    })?;
    let meta = tokio::fs::metadata(&canon_wt).await.map_err(|e| {
        SupervisorError::Validation(format!(
            "worktree_path {:?} is not accessible: {}",
            canon_wt, e
        ))
    })?;
    if !meta.is_dir() {
        return Err(SupervisorError::Validation(format!(
            "worktree_path {:?} is not a directory",
            canon_wt
        )));
    }

    // 2. Must NOT be the live tree. Compare canonicalized forms; if the live
    //    repo root can't be canonicalized (shouldn't happen — it's the running
    //    supervisor's project), fall back to a direct compare.
    let canon_live = tokio::fs::canonicalize(live_repo_root)
        .await
        .unwrap_or_else(|_| live_repo_root.to_path_buf());
    if canon_wt == canon_live {
        return Err(SupervisorError::Validation(format!(
            "worktree_path_is_live_tree: {:?} is the live runner tree — omit \
             worktree_path (and git_ref) to build the live tree; worktree_path \
             is only for an ISOLATED caller-owned checkout, never the live tree",
            canon_wt
        )));
    }

    // 3. Must look like a runner worktree: src-tauri/Cargo.toml present.
    let src_tauri = canon_wt.join("src-tauri");
    let runner_manifest = src_tauri.join("Cargo.toml");
    if !runner_manifest.exists() {
        return Err(SupervisorError::Validation(format!(
            "not_a_runner_worktree: {:?} has no src-tauri/Cargo.toml — \
             worktree_path must point at a qontinui-runner checkout root",
            canon_wt
        )));
    }

    // 4. Path-deps must resolve. The runner crate declares
    //    `qontinui-types = {{ path = \"../../qontinui-schemas/rust\" }}` relative
    //    to src-tauri/, i.e. the SIBLING of the worktree root — ONE level up
    //    from <wt>, not two. Validate that sibling's rust/Cargo.toml exists.
    let schemas_sibling = match canon_wt.parent() {
        Some(p) => p.join("qontinui-schemas"),
        None => {
            return Err(SupervisorError::Validation(format!(
                "path_deps_unresolved: worktree_path {:?} has no parent dir, so \
                 the `../../qontinui-schemas/rust` path-dep cannot resolve",
                canon_wt
            )));
        }
    };
    let schemas_rust_manifest = schemas_sibling.join("rust").join("Cargo.toml");
    if !schemas_rust_manifest.exists() {
        return Err(SupervisorError::Validation(format!(
            "path_deps_unresolved: expected the runner's `../../qontinui-schemas/rust` \
             path-dep to resolve to {:?}, but it does not exist. The schemas checkout \
             must sit beside the worktree root (one level up): <worktree_path>/../qontinui-schemas",
            schemas_rust_manifest
        )));
    }

    // --- Provenance (best-effort; never fails the validation). ---
    let resolved_sha = rev_parse_head_best_effort(&canon_wt).await;

    let schemas_path = tokio::fs::canonicalize(&schemas_sibling).await.ok();
    let schemas_sha = match &schemas_path {
        Some(p) => rev_parse_head_best_effort(p).await,
        None => None,
    };

    // `schemas_is_shared`: the resolved sibling equals the workspace-root
    // shared `qontinui-schemas` checkout (the drift hazard). Best-effort false
    // when the workspace root can't be derived from the live project dir.
    let schemas_is_shared = match (&schemas_path, derive_workspace_root(live_repo_root).ok()) {
        (Some(sp), Some(ws)) => match tokio::fs::canonicalize(ws.join("qontinui-schemas")).await {
            Ok(shared_canon) => *sp == shared_canon,
            Err(_) => false,
        },
        _ => false,
    };

    Ok(ValidatedExistingWorktree {
        worktree_path: canon_wt,
        src_tauri,
        resolved_sha,
        schemas_path,
        schemas_sha,
        schemas_is_shared,
    })
}

/// Best-effort removal of a single registered worktree from `repo_root`,
/// then a `prune` so the repo's `worktree` registration doesn't leak. Logs
/// (via `tracing`) on failure but never propagates — cleanup is a side
/// effect, the caller's original error must stay the user-visible one.
async fn remove_worktree_registration(repo_root: &Path, wt_path: &Path) {
    let wt_path_str = wt_path.to_string_lossy().to_string();
    if let Err(e) = git(
        &["worktree", "remove", "--force", &wt_path_str],
        repo_root,
        false,
    )
    .await
    {
        tracing::warn!(
            "spawn-worktree cleanup: `git worktree remove --force {:?}` (in {:?}) failed: {} \
             (continuing — the original error is what the caller sees)",
            wt_path,
            repo_root,
            e
        );
    }
    if let Err(e) = git(&["worktree", "prune"], repo_root, false).await {
        tracing::warn!(
            "spawn-worktree cleanup: `git worktree prune` (in {:?}) failed: {} \
             (continuing — the original error is what the caller sees)",
            repo_root,
            e
        );
    }
}

/// Best-effort cleanup of a freshly-prepared spawn container whose follow-up
/// operations failed. Removes BOTH the runner worktree (registered in the
/// runner `repo_root`) and the pinned schemas worktree (registered in the
/// shared `schemas_repo_root`), prunes both repos, then removes the now-empty
/// container dir. Never propagates — the caller's original error stays the
/// user-visible one.
///
/// `schemas_repo_root` is `None` when the schemas worktree was never created
/// (the failure happened before that step), in which case only the runner
/// side is cleaned. The container dir is removed last via a recursive delete
/// so leftover empty repo metadata dirs (`.git` worktree gitdir files are
/// removed by the prune above) don't block it.
///
/// Public so the `spawn-test` route handler can invoke it via the
/// `cleanup_worktree_on_fail` request flag after a downstream cargo build
/// failure (the in-function call below only covers errors raised inside
/// `prepare_worktree` itself).
pub async fn cleanup_fresh_worktree(
    repo_root: &Path,
    container_path: &Path,
    runner_wt_path: &Path,
    schemas_repo_root: Option<&Path>,
    schemas_wt_path: Option<&Path>,
) {
    remove_worktree_registration(repo_root, runner_wt_path).await;
    if let (Some(srepo), Some(swt)) = (schemas_repo_root, schemas_wt_path) {
        remove_worktree_registration(srepo, swt).await;
    }
    // Drop the container dir itself. `git worktree remove` already deleted the
    // worktree subdirs; this mops up the container shell (and any residue).
    if container_path.exists() {
        if let Err(e) = tokio::fs::remove_dir_all(container_path).await {
            tracing::warn!(
                "spawn-worktree cleanup: failed to remove container {:?}: {} \
                 (continuing — the original error is what the caller sees)",
                container_path,
                e
            );
        }
    }
}

/// Ref the schemas worktree is checked out at when the runner tree declares
/// no schemas pin of its own. Centralized so the fresh-add, reuse, and tests
/// agree.
const SCHEMAS_PIN_REF: &str = "origin/main";

/// The runner repo's sibling-pin file, relative to its root. Written by the
/// runner's `sibling-pin-bump.yml` / `schemas-pair-follow.yml`; read by its CI.
const SIBLING_PINS_CONF: &str = ".github/sibling-pins.conf";

/// The pin-file key naming the schemas sibling.
const SCHEMAS_PIN_KEY: &str = "qontinui/qontinui-schemas";

/// Parse the `qontinui-schemas` sha out of a `sibling-pins.conf` body: one
/// `<owner>/<repo> <sha>` pair per line, `#` starts a comment.
///
/// The file's header requires every parser to agree field for field, so this
/// follows the runner's `lookup_pin` (`src-tauri/src/ci_node/sibling.rs`) and
/// the two awks: fields split on space and tab ONLY (not NBSP or other Unicode
/// separators), the sha must be 40 LOWERCASE hex, and a repo listed twice is
/// ambiguous.
///
/// `Ok(None)`: no schemas line (the caller falls back to [`SCHEMAS_PIN_REF`]).
/// `Err`: a schemas line CI would refuse. That is never treated as absent,
/// because falling back to `origin/main` there would rebuild against the very
/// commit the pin exists to avoid.
pub fn parse_declared_schemas_pin(contents: &str) -> Result<Option<String>, String> {
    let mut matches: Vec<(usize, Vec<&str>)> = Vec::new();
    for (idx, raw) in contents.lines().enumerate() {
        let line = raw.trim_end_matches('\r');
        let code = line.split_once('#').map_or(line, |(before, _)| before);
        let fields: Vec<&str> = code.split([' ', '\t']).filter(|f| !f.is_empty()).collect();
        if fields.first().copied() == Some(SCHEMAS_PIN_KEY) {
            matches.push((idx + 1, fields));
        }
    }
    let (lineno, fields) = match matches.as_slice() {
        [] => return Ok(None),
        [one] => one,
        many => {
            let lines: Vec<String> = many.iter().map(|(n, _)| n.to_string()).collect();
            return Err(format!(
                "lists {} {} times (lines {}); exactly one schemas commit can be pinned",
                SCHEMAS_PIN_KEY,
                many.len(),
                lines.join(", ")
            ));
        }
    };
    match fields.as_slice() {
        [_, sha]
            if sha.len() == 40
                && sha
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) =>
        {
            Ok(Some((*sha).to_string()))
        }
        _ => Err(format!(
            "line {} pins {} as {:?}: expected exactly `{} <40-character lowercase hex sha>` \
             (trailing text must be a `#` comment)",
            lineno,
            SCHEMAS_PIN_KEY,
            fields[1..].join(" "),
            SCHEMAS_PIN_KEY
        )),
    }
}

/// Read the schemas pin the runner worktree declares (see
/// [`parse_declared_schemas_pin`]). An absent pin file is `Ok(None)`.
async fn declared_schemas_pin(runner_wt: &Path) -> Result<Option<String>, SupervisorError> {
    let conf = runner_wt.join(SIBLING_PINS_CONF);
    // Bytes, not `read_to_string`: the awks and `lookup_pin` accept a non-UTF-8
    // byte in a `#` comment, and lossy decoding cannot manufacture a 40-hex sha.
    match tokio::fs::read(&conf).await {
        Ok(bytes) => parse_declared_schemas_pin(&String::from_utf8_lossy(&bytes))
            .map_err(|e| SupervisorError::Process(format!("{:?}: {}", conf, e))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(SupervisorError::Process(format!(
            "failed to read the runner's sibling-pin file {:?}: {}",
            conf, e
        ))),
    }
}

/// Detect a stale FLAT-layout spawn dir from before the nested-container
/// migration. The old layout put the runner worktree's `src-tauri` directly
/// at `<container>/src-tauri`; the new layout puts it at
/// `<container>/qontinui-runner/src-tauri`. A dir with `src-tauri/` directly
/// inside but NO `qontinui-runner/` subdir is the old layout and must be
/// rebuilt (delete + recreate) rather than reused.
fn is_old_flat_layout(container: &Path) -> bool {
    container.join("src-tauri").exists() && !container.join("qontinui-runner").exists()
}

/// The `.spawn-<sanitized_ref>` container dir [`prepare_worktree`] materializes
/// for `git_ref` — `<workspace_root>/.spawn-<sanitized_ref>/`.
///
/// Names the container WITHOUT touching git or creating anything (the only I/O
/// is [`derive_workspace_root`]'s sibling-dir probe), so a caller can label a
/// build with its true source root before the worktree exists.
/// `prepare_worktree` itself derives the container through this function, so the
/// two can never disagree.
pub fn container_path_for_ref(
    project_dir: &Path,
    git_ref: &str,
) -> Result<PathBuf, SupervisorError> {
    if git_ref.trim().is_empty() {
        return Err(SupervisorError::Validation(
            "git_ref must be a non-empty git ref".to_string(),
        ));
    }
    let workspace_root = derive_workspace_root(project_dir)?;
    Ok(workspace_root.join(format!("{}{}", SPAWN_DIR_PREFIX, sanitize_ref(git_ref))))
}

/// The runner worktree root inside the container for `git_ref` —
/// `<workspace_root>/.spawn-<sanitized_ref>/qontinui-runner/`. Parent of the
/// `src-tauri` dir cargo compiles. See [`container_path_for_ref`].
pub fn runner_worktree_path_for_ref(
    project_dir: &Path,
    git_ref: &str,
) -> Result<PathBuf, SupervisorError> {
    Ok(container_path_for_ref(project_dir, git_ref)?.join("qontinui-runner"))
}

/// Whether `runner_root` is the runner worktree of a managed spawn container:
/// `<workspace_root>/.spawn-<ref>/qontinui-runner`, directly under the
/// workspace root `project_dir` derives, which is where [`prepare_worktree`]
/// puts it and where the pruner looks. Decided from the path alone, so it also
/// answers for a container that has since been deleted.
///
/// Such a tree is a linked worktree of the runner repo ([`find_repo_root`]): it
/// shares that repo's object store and refs, so the sha it was built at, and
/// `origin/main`, resolve in the runner repo as well, which outlives the
/// container.
pub fn is_managed_runner_worktree(project_dir: &Path, runner_root: &Path) -> bool {
    let Some(container) = runner_root.parent() else {
        return false;
    };
    runner_root.file_name() == Some(std::ffi::OsStr::new("qontinui-runner"))
        && container
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with(SPAWN_DIR_PREFIX))
        && derive_workspace_root(project_dir)
            .is_ok_and(|workspace_root| container.parent() == Some(workspace_root.as_path()))
}

/// Ensure a managed, *isolated* detached worktree set for `git_ref` exists.
/// Idempotent: a subsequent call for the same ref reuses the existing
/// container, force-resets the runner worktree to the ref, and re-pins the
/// schemas worktree to the runner tree's declared pin (else `origin/main`).
///
/// Layout (see module docs for the rationale):
///
/// ```text
/// <workspace_root>/.spawn-<sanitized_ref>/   ← container
///   qontinui-runner/                         ← detached worktree at git_ref
///   qontinui-schemas/                        ← detached worktree at the declared pin
/// ```
///
/// The runner worktree is created from the runner repo (`repo_root`); the
/// schemas worktree from the SHARED `<workspace_root>/qontinui-schemas` repo,
/// pinned to the declared sha, so the runner crate's `../../qontinui-schemas/...`
/// path-deps resolve INSIDE the container and never touch the shared
/// checkout's working-tree branch.
///
/// On the *fresh-add* path, if any post-add step fails this function
/// best-effort cleans up BOTH worktrees + the container dir before returning.
/// On the *reuse* path the container is left in place on a later failure (the
/// caller may have ongoing state there) — but an OLD FLAT-layout container is
/// always torn down and rebuilt first.
///
/// On success it stamps the container's mtime with the current time
/// ([`set_dir_mtime`]), so the pruner's retention counts from the container's
/// LAST USE rather than from its creation. When both nested worktrees already
/// exist, the reuse path writes only inside them (a missing schemas worktree is
/// re-created inside the container, which does touch it), so a container
/// reused every day used to read as old as its creation and was pruned between
/// uses. A failed preparation stamps nothing, so it never extends a
/// container's life.
///
/// Callers hold the container's lock ([`SpawnContainerLocks`]) across this call
/// and everything that reads the tree afterwards: this function resets a reused
/// tree, which must never happen under a build that is reading it.
pub async fn prepare_worktree(
    project_dir: &Path,
    git_ref: &str,
) -> Result<PreparedWorktree, SupervisorError> {
    prepare_worktree_at(project_dir, git_ref, git_ref).await
}

/// [`prepare_worktree`] with the container named by `git_ref` but the runner
/// worktree checked out at `checkout` — e.g. the `origin/main` container
/// pinned to ONE already-resolved sha, so a caller that inspected that sha
/// builds exactly what it inspected even if `origin/main` moves meanwhile.
/// `requested_ref` is `git_ref`; `resolved_sha` is what was checked out.
pub async fn prepare_worktree_at(
    project_dir: &Path,
    git_ref: &str,
    checkout: &str,
) -> Result<PreparedWorktree, SupervisorError> {
    if checkout.trim().is_empty() {
        return Err(SupervisorError::Validation(
            "checkout must be a non-empty git ref".to_string(),
        ));
    }
    if git_ref.trim().is_empty() {
        return Err(SupervisorError::Validation(
            "git_ref must be a non-empty git ref".to_string(),
        ));
    }

    let repo_root = find_repo_root(project_dir)?;
    let workspace_root = derive_workspace_root(project_dir)?;
    let schemas_repo_root = workspace_root.join("qontinui-schemas");

    // Per-ref container holding both nested worktrees. Derived through the
    // shared helper so the ONE place that knows the layout formula is
    // [`container_path_for_ref`] — callers that need to name the container
    // before it is materialized (e.g. the spawn-test handler labelling a build
    // submission's source root) cannot drift from what this function creates.
    let container: PathBuf = container_path_for_ref(project_dir, git_ref)?;
    let runner_wt: PathBuf = runner_worktree_path_for_ref(project_dir, git_ref)?;
    let schemas_wt: PathBuf = container.join("qontinui-schemas");

    // Best-effort fetch on the runner repo so the ref is resolvable even if it
    // was pushed after this supervisor started. Offline ⇒ tolerated. Skipped
    // only for a full sha whose commit is already here (the primary build's
    // pinned sha, read after its own fetch): there is nothing to fetch for it,
    // and this runs under the caller's locks.
    let checkout_is_local = checkout_is_local_commit(&repo_root, checkout).await;
    let pinned = checkout != git_ref;
    if !checkout_is_local {
        fetch_for(pinned, &["fetch", "--quiet", "origin"], &repo_root).await?;
    }

    // Migrate an old flat-layout container (src-tauri directly inside) to the
    // nested layout: tear it down (pruning the leaked runner worktree
    // registration) and fall through to a fresh add. Pre-migration containers
    // never created a schemas worktree, so only the runner side needs pruning.
    if container.exists() && is_old_flat_layout(&container) {
        tracing::info!(
            "spawn-worktree: migrating old flat-layout container {:?} to nested layout",
            container
        );
        // The flat worktree was registered at the container path itself.
        remove_worktree_registration(&repo_root, &container).await;
        if container.exists() {
            if let Err(e) = tokio::fs::remove_dir_all(&container).await {
                return Err(SupervisorError::Process(format!(
                    "failed to remove old flat-layout spawn container {:?} during migration: {}",
                    container, e
                )));
            }
        }
    }

    let was_fresh = !container.exists();
    if was_fresh {
        // Fresh add: create the runner worktree at the ref (the schemas
        // worktree is pinned below). `git worktree add --detach <path>
        // <ref>` creates the intermediate `<container>/` dir as needed.
        let runner_wt_str = runner_wt.to_string_lossy().to_string();
        git(
            &["worktree", "add", "--detach", &runner_wt_str, checkout],
            &repo_root,
            false,
        )
        .await?;
    } else {
        // Reuse: refresh + hard-pin the runner worktree to the ref.
        if !checkout_is_local {
            fetch_for(pinned, &["fetch", "--quiet", "origin"], &runner_wt).await?;
        }
        git(
            &["checkout", "--detach", "--force", checkout],
            &runner_wt,
            false,
        )
        .await?;
        git(&["reset", "--hard", checkout], &runner_wt, false).await?;
    }

    // Prepare (or re-pin) the schemas worktree. Done for BOTH fresh and reuse
    // paths: on reuse the requested ref (and so its declared pin) or the
    // shared schemas checkout may have moved, so we always fetch + force-pin.
    // The pin is the schemas sha the runner tree at this ref declares in
    // `.github/sibling-pins.conf`, else `origin/main` (module doc, "Which
    // schemas commit"). Wrapped so a failure on the fresh path triggers full
    // cleanup below.
    let prepare_schemas = async {
        let declared = declared_schemas_pin(&runner_wt).await?;
        let pin_ref: String = declared
            .clone()
            .unwrap_or_else(|| SCHEMAS_PIN_REF.to_string());
        // Best-effort fetches on the shared schemas repo (worktrees share its
        // object store): origin/main for the fallback, and the declared sha
        // itself, which need not be on main and may postdate the last fetch.
        // Offline is tolerated; the checkout below fails loudly if the commit
        // is still absent.
        let mut fetches = vec![vec!["fetch", "--quiet", "origin", "main"]];
        if let Some(sha) = &declared {
            fetches.push(vec!["fetch", "--quiet", "origin", sha]);
        }
        for args in &fetches {
            fetch_for(pinned, args, &schemas_repo_root).await?;
        }
        if !schemas_wt.exists() {
            let schemas_wt_str = schemas_wt.to_string_lossy().to_string();
            git(
                &["worktree", "add", "--detach", &schemas_wt_str, &pin_ref],
                &schemas_repo_root,
                false,
            )
            .await?;
        } else {
            git(
                &["checkout", "--detach", "--force", &pin_ref],
                &schemas_wt,
                false,
            )
            .await?;
            git(&["reset", "--hard", &pin_ref], &schemas_wt, false).await?;
        }
        let schemas_sha = git(&["rev-parse", "HEAD"], &schemas_wt, false).await?;
        tracing::info!(
            "spawn-worktree: schemas sibling pinned to {} ({}) at {}",
            pin_ref,
            if declared.is_some() {
                SIBLING_PINS_CONF
            } else {
                "no declared pin; origin/main fallback"
            },
            schemas_sha
        );
        Ok::<(String, bool, String), SupervisorError>((pin_ref, declared.is_some(), schemas_sha))
    };

    // Run schemas prep + post-add validation in an inner async block so a
    // single match arm can wire cleanup-on-error for the fresh-add path.
    let finalize = async {
        let (schemas_pin_ref, schemas_pin_declared, schemas_resolved_sha) = prepare_schemas.await?;

        let resolved_sha = git(&["rev-parse", "HEAD"], &runner_wt, false).await?;
        let src_tauri = runner_wt.join("src-tauri");
        if !src_tauri.exists() {
            return Err(SupervisorError::Process(format!(
                "prepared runner worktree {:?} has no src-tauri/ — is {:?} a runner repo?",
                runner_wt, git_ref
            )));
        }
        // The runner crate's `../../qontinui-schemas/rust` must now resolve
        // inside the container. Validate it so a layout regression fails loudly
        // here rather than as a confusing cargo path-dep error mid-build.
        let pinned_rust = schemas_wt.join("rust");
        if !pinned_rust.exists() {
            return Err(SupervisorError::Process(format!(
                "pinned schemas worktree {:?} has no rust/ — `../../qontinui-schemas/rust` \
                 path-dep would not resolve inside the spawn container",
                schemas_wt
            )));
        }
        Ok(PreparedWorktree {
            container_path: container.clone(),
            worktree_path: runner_wt.clone(),
            src_tauri,
            schemas_path: schemas_wt.clone(),
            requested_ref: git_ref.to_string(),
            resolved_sha,
            schemas_pin_ref,
            schemas_pin_declared,
            schemas_resolved_sha,
        })
    };

    match finalize.await {
        Ok(prepared) => {
            // Age is last use (see the doc comment). Best-effort: a container
            // whose stamp fails ages from an earlier use instead, and while it is
            // in use its builder's lock keeps it from every sweep regardless.
            if let Err(e) = set_dir_mtime(&prepared.container_path, SystemTime::now()) {
                tracing::warn!(
                    "spawn-worktree: could not stamp {:?} as used now (setting its mtime \
                     failed: {}); the pruner will age it from an earlier use",
                    prepared.container_path,
                    e
                );
            }
            Ok(prepared)
        }
        Err(e) => {
            if was_fresh {
                cleanup_fresh_worktree(
                    &repo_root,
                    &container,
                    &runner_wt,
                    Some(&schemas_repo_root),
                    Some(&schemas_wt),
                )
                .await;
            }
            Err(e)
        }
    }
}

// ---------------------------------------------------------------------------
// `.spawn-*` scratch-worktree pruning (deferred #64 Phase 4)
// ---------------------------------------------------------------------------
//
// `prepare_worktree` creates supervisor-owned scratch containers named
// `.spawn-<sanitized-ref>` directly under `<workspace_root>`. They are full
// detached checkouts (GBs each) and were never cleaned, so a dev machine
// accumulates them. This pruner removes the SAFE ones.
//
// Safety is the whole point — getting it wrong deletes a checkout. The
// predicate is intentionally conservative and layered (see
// [`prune_spawn_worktrees_with_window`]). The three never-touch invariants are enforced
// structurally, not by comment:
//
//   1. Only directories whose name starts with the supervisor's own
//      `SPAWN_DIR_PREFIX`, and only directly under the derived workspace root
//      where the supervisor itself creates them. A caller-owned `worktree_path`
//      tree lives elsewhere and never matches this prefix-under-root filter.
//   2. Never a container that is IN USE: one whose lock
//      ([`SpawnContainerLocks`]) a builder holds. The pruner only ever TRIES
//      the lock, and holds the one it gets until the container is gone.
//   3. A container used within the retention window is kept (age is the time
//      since its last use, which `prepare_worktree` stamps on the container's
//      mtime); a container that is a *dirty* registered worktree is kept until
//      DOUBLE the window (a peer may have adopted the scratch tree and made
//      edits).

/// Directory-name prefix of every supervisor-created scratch worktree
/// container. Centralized so [`prepare_worktree`] and the pruner agree.
pub const SPAWN_DIR_PREFIX: &str = ".spawn-";

/// The per-container locks that are the ONE signal that a `.spawn-*` container
/// is in use.
///
/// [`prepare_worktree`] REUSES a container by `git checkout --force` + `git
/// reset --hard`, and the pruner deletes one outright. Either, done while
/// another build is reading the container, pulls its source out from under the
/// compiler, or its `dist/` out from under the frontend check that follows the
/// build: failures that look exactly like code errors, or a frontend check
/// that finds no dist/ in a tree that was built (plan
/// `2026-11-13-spawn-test-opportunistic-prune-deletes-the-container-it-just-built`).
/// Every default spawn-test and the primary's origin/main rebuild share one
/// `.spawn-origin_main` container, so that is the common case, not a rare
/// collision.
///
/// So every BUILDER holds its container's lock from before `prepare_worktree`
/// until it last reads the tree: spawn-test through its frontend verdict, the
/// primary's origin/main rebuild through its build. Builds of the same ref
/// serialize, an accepted trade since they would otherwise compile
/// byte-identical source twice in parallel, and builds of different refs never
/// contend. The PRUNER only ever TRIES the lock: a held lock means "in use,
/// keep", a sweep never waits behind a build that can run for most of an hour,
/// and it holds the lock it took until the container is gone, so a builder
/// that arrives meanwhile waits and then materializes a fresh one.
///
/// This replaced a hand-maintained set of "active" containers, a snapshot copy
/// of what the lock already meant. A builder that started after a sweep took
/// its snapshot was unprotected, the primary's rebuild was never in the set,
/// and spawn-test took its own container out of it, then swept, before its
/// frontend check had read the tree.
///
/// A held lock carries its holder's label ([`SpawnContainerGuard`]), so a
/// caller that will not wait, or stops waiting, can say which build it is
/// waiting for.
///
/// Keyed by the container path, lowercased ([`lock_key`]).
/// [`container_path_for_ref`] and the pruner's listing of the workspace root
/// both spell it `<derive_workspace_root(project_dir)>/.spawn-<sanitized ref>`,
/// from the same `project_dir`, so only the case of the ref part can differ
/// between two spellings of one directory: on a case-insensitive filesystem
/// refs that differ only in case share one container. The map's `std::sync::Mutex` is
/// never held across an await; the per-container `tokio::sync::Mutex` is what
/// a build holds. Entries are never evicted: one empty mutex per container ever
/// seen is negligible, and evicting a lock another task is queued on is the
/// classic way to reintroduce the race.
#[derive(Default)]
pub struct SpawnContainerLocks {
    locks: std::sync::Mutex<HashMap<PathBuf, Arc<ContainerLock>>>,
}

/// One spawn container's lock, and the label of whoever holds it.
struct ContainerLock {
    mutex: Arc<tokio::sync::Mutex<()>>,
    /// Set right after the lock is taken and cleared just before it is
    /// released, so `None` means free, or held for the instant before its new
    /// holder labels it.
    holder: std::sync::Mutex<Option<String>>,
}

impl ContainerLock {
    fn holder(&self) -> Option<String> {
        self.holder
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

/// A held spawn container lock. Dropping it lets the container go: it clears
/// the holder's label, then releases the lock.
pub struct SpawnContainerGuard {
    lock: Arc<ContainerLock>,
    // Dropped after `Drop::drop` has cleared the label, so a new holder's
    // label is never cleared by the old one.
    _held: tokio::sync::OwnedMutexGuard<()>,
}

impl SpawnContainerGuard {
    fn labelled(
        lock: Arc<ContainerLock>,
        held: tokio::sync::OwnedMutexGuard<()>,
        taker: &str,
    ) -> Self {
        *lock.holder.lock().unwrap_or_else(|e| e.into_inner()) = Some(taker.to_string());
        SpawnContainerGuard { lock, _held: held }
    }
}

impl Drop for SpawnContainerGuard {
    fn drop(&mut self) {
        *self.lock.holder.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

/// A container another build holds: [`SpawnContainerLocks::try_take`]'s
/// refusal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContainerHeld {
    /// The holder's label, `None` for the instant before a new holder labels
    /// the lock it has just taken.
    pub holder: Option<String>,
}

impl std::fmt::Display for ContainerHeld {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.holder {
            Some(holder) => write!(f, "held by {holder}"),
            None => f.write_str("held by another build"),
        }
    }
}

/// The lock map's key for `container`: its path, lowercased on every
/// platform. Whether case matters is a property of the filesystem, not of the
/// OS: a Linux or WSL workspace can sit on a case-insensitive mount (`/mnt/c`
/// over drvfs, an ext4 casefold directory), where refs that differ only in
/// case name one directory, and two locks on it would let two builds reset one
/// tree. Folding where case does matter costs only that such refs serialize.
fn lock_key(container: &Path) -> PathBuf {
    PathBuf::from(container.to_string_lossy().to_lowercase())
}

impl SpawnContainerLocks {
    /// The lock for `container`, created on first use.
    fn lock_for(&self, container: &Path) -> Arc<ContainerLock> {
        let mut locks = self.locks.lock().unwrap_or_else(|e| e.into_inner());
        locks
            .entry(lock_key(container))
            .or_insert_with(|| {
                Arc::new(ContainerLock {
                    mutex: Arc::new(tokio::sync::Mutex::new(())),
                    holder: std::sync::Mutex::new(None),
                })
            })
            .clone()
    }

    /// Take `container`'s lock for `taker` if it is free, without waiting.
    pub fn try_take(
        &self,
        container: &Path,
        taker: &str,
    ) -> Result<SpawnContainerGuard, ContainerHeld> {
        let lock = self.lock_for(container);
        match lock.mutex.clone().try_lock_owned() {
            Ok(held) => Ok(SpawnContainerGuard::labelled(lock, held, taker)),
            Err(_) => Err(ContainerHeld {
                holder: lock.holder(),
            }),
        }
    }

    /// Take `container`'s lock for `taker`, waiting while another build holds
    /// it.
    pub async fn take(&self, container: &Path, taker: &str) -> SpawnContainerGuard {
        let lock = self.lock_for(container);
        let held = lock.mutex.clone().lock_owned().await;
        SpawnContainerGuard::labelled(lock, held, taker)
    }

    /// Who holds `container`'s lock now, read without touching the lock:
    /// `None` when it is free, or in the instant before a new holder labels it.
    pub fn holder(&self, container: &Path) -> Option<String> {
        self.lock_for(container).holder()
    }
}

/// The label the spawn-worktree sweep holds a container under while it
/// decides on it and removes it.
pub const SPAWN_SWEEP_TAKER: &str = "the spawn-worktree sweep";

/// Env var overriding the idle-retention window, in hours. Default
/// [`DEFAULT_SPAWN_RETENTION_HOURS`]. `0` prunes every idle container
/// immediately (subject to the dirty-worktree double-retention rule, which a
/// `0` window collapses to "prune dirty too" only once it has also aged out —
/// i.e. with `0`, dirty trees are still pruned, matching "prune all idle").
pub const SPAWN_RETENTION_ENV: &str = "QONTINUI_SPAWN_WORKTREE_RETENTION_HOURS";

/// Default idle-retention window for `.spawn-*` containers: 48h.
pub const DEFAULT_SPAWN_RETENTION_HOURS: u64 = 48;

/// Resolve the configured retention window (in hours) from
/// [`SPAWN_RETENTION_ENV`], falling back to [`DEFAULT_SPAWN_RETENTION_HOURS`].
/// A malformed value falls back to the default (logged once by the caller is
/// unnecessary — we just ignore garbage and keep the safe default).
fn retention_hours() -> u64 {
    match std::env::var(SPAWN_RETENTION_ENV) {
        Ok(v) => v
            .trim()
            .parse::<u64>()
            .unwrap_or(DEFAULT_SPAWN_RETENTION_HOURS),
        Err(_) => DEFAULT_SPAWN_RETENTION_HOURS,
    }
}

/// Outcome of a single prune sweep — returned so the caller can log a summary
/// and tests can assert on what happened.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct PruneReport {
    /// Container dirs successfully removed.
    pub removed: Vec<PathBuf>,
    /// Container dirs inspected but kept (with a short reason), e.g. in use,
    /// used too recently, dirty-and-not-double-aged.
    pub kept: Vec<(PathBuf, String)>,
    /// Container dirs we attempted to remove but failed (logged + skipped).
    pub failed: Vec<(PathBuf, String)>,
}

/// Age of a path relative to `now`, from its filesystem mtime, as a
/// `Duration`. `None` when the metadata/mtime can't be read OR when the mtime
/// is in the future relative to `now` (clock skew) — both treated by the caller
/// as "unknown/zero age ⇒ do not prune", the safe default. `now` is injected so
/// tests can advance the clock deterministically without touching mtimes.
///
/// For a `.spawn-*` container this is the time since its LAST USE:
/// [`prepare_worktree`] stamps the container's mtime on every successful
/// preparation ([`set_dir_mtime`]).
fn dir_age(path: &Path, now: SystemTime) -> Option<std::time::Duration> {
    let meta = std::fs::metadata(path).ok()?;
    let mtime = meta.modified().ok()?;
    now.duration_since(mtime).ok()
}

/// Set the modification time of the directory `dir` to `when`.
///
/// Built on std's `File::set_modified`, the repo's way of setting an mtime
/// (see the `lkg_coverage` tests); the `filetime` crate is not a dependency.
/// It needs a handle to the directory itself. On Unix a plain read-only open
/// gives one, and setting an explicit time needs ownership, not write access.
/// On Windows `CreateFileW` opens a directory only with
/// `FILE_FLAG_BACKUP_SEMANTICS`, and `SetFileTime` needs a handle with write
/// access.
fn set_dir_mtime(dir: &Path, when: SystemTime) -> std::io::Result<()> {
    #[cfg(windows)]
    let handle = {
        use std::os::windows::fs::OpenOptionsExt;
        // `FILE_FLAG_BACKUP_SEMANTICS` (winbase.h).
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        std::fs::OpenOptions::new()
            .write(true)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(dir)?
    };
    #[cfg(not(windows))]
    let handle = std::fs::File::open(dir)?;
    handle.set_modified(when)
}

/// True if `dir` is registered as a git worktree of `repo_root` AND has
/// uncommitted changes. Best-effort: any git failure (not a worktree, no git,
/// broken registration) returns `false` — a tree we can't prove is dirty is
/// treated as clean for the double-retention rule, but it is still subject to
/// the normal single-window retention, so this can never *shorten* retention,
/// only extend it when we positively detect edits.
///
/// The runner worktree lives at `<container>/qontinui-runner`; the schemas
/// worktree at `<container>/qontinui-schemas`. We check BOTH — a dirty edit in
/// either nested worktree means "someone may be using this scratch tree."
async fn container_has_dirty_worktree(container: &Path) -> bool {
    for sub in ["qontinui-runner", "qontinui-schemas"] {
        let wt = container.join(sub);
        if !wt.exists() {
            continue;
        }
        let wt_str = wt.to_string_lossy().to_string();
        // `git -C <wt> status --porcelain` — non-empty stdout ⇒ dirty.
        if let Ok(out) = git(&["-C", &wt_str, "status", "--porcelain"], &wt, false).await {
            if !out.trim().is_empty() {
                return true;
            }
        }
    }
    false
}

/// Remove a single `.spawn-*` container: deregister BOTH nested worktrees from
/// their owning repos (`git worktree remove --force`), `prune` the
/// registrations, then delete the container dir. If the worktree registration
/// is already broken, the `remove`/`prune` are best-effort and the final
/// `remove_dir_all` still mops up the directory (the fallback path). Returns
/// `Err(reason)` only when the directory itself could not be removed.
///
/// `repo_root` is the runner repo; `schemas_repo_root` is the shared
/// `<workspace_root>/qontinui-schemas` repo. Both `git worktree remove` calls
/// are best-effort because a stale container may have a dangling registration
/// (the repo was re-cloned, the gitdir file was deleted, etc.) — the
/// authoritative cleanup is the directory delete.
async fn remove_spawn_container(
    container: &Path,
    repo_root: &Path,
    schemas_repo_root: Option<&Path>,
) -> Result<(), String> {
    let runner_wt = container.join("qontinui-runner");
    let schemas_wt = container.join("qontinui-schemas");

    // Deregister the runner worktree, then prune the runner repo.
    remove_worktree_registration(repo_root, &runner_wt).await;
    // Deregister the schemas worktree from the shared schemas repo, if known.
    if let Some(srepo) = schemas_repo_root {
        remove_worktree_registration(srepo, &schemas_wt).await;
    }

    // Authoritative cleanup: delete the container dir. This is the fallback
    // that handles an already-broken worktree whose `git worktree remove`
    // no-op'd above.
    if container.exists() {
        if let Err(e) = tokio::fs::remove_dir_all(container).await {
            return Err(format!("remove_dir_all {:?} failed: {}", container, e));
        }
    }
    Ok(())
}

/// Enumerate and prune stale `.spawn-*` scratch worktree containers.
///
/// `project_dir` is the supervisor's configured runner `src-tauri` (used to
/// derive the workspace root and the owning repos — the SAME derivation
/// `prepare_worktree` uses, so the pruner looks exactly where the supervisor
/// creates these dirs). `locks` are the supervisor's container locks: a
/// container whose lock is held is in use and kept ([`SpawnContainerLocks`]).
/// `now` is injected so tests can pin time; production passes
/// `SystemTime::now()`. `window_hours_override`:
/// - `None` ⇒ resolve the window from [`SPAWN_RETENTION_ENV`] / the default
///   (the startup sweep and spawn-test's sweep after its build);
/// - `Some(h)` ⇒ use `h` hours as the single retention window (and `2*h` as the
///   dirty-worktree double-retention window), so
///   `DELETE /spawn-worktrees?older_than_hours=<h>` can pass an
///   operator-chosen window without changing the background default.
///   `Some(0)` prunes every idle container immediately, and still keeps a
///   container whose lock is held.
///
/// Retention:
/// - A container that is not in use AND was last used longer ago than the
///   single window ⇒ prunable, unless it is a dirty registered worktree.
/// - A dirty registered worktree requires DOUBLE the window before it is
///   prunable (a peer may have adopted the scratch tree).
///
/// It holds a container's lock until that container's removal is done, so it
/// must not be dropped midway: a `git worktree remove` child and a blocking
/// `remove_dir_all` would go on deleting with the lock already released, and a
/// builder waiting on it would materialize into a half-removed tree. Run it
/// through `SupervisorState::sweep_spawn_worktrees`, which runs it on a task
/// of its own.
///
/// Best-effort throughout: a failure to derive roots, stat a dir, or remove a
/// dir is logged and skipped — this never returns an error and never fails the
/// caller. Returns a [`PruneReport`] for logging/tests.
pub async fn prune_spawn_worktrees_with_window(
    project_dir: &Path,
    locks: &SpawnContainerLocks,
    now: SystemTime,
    window_hours_override: Option<u64>,
) -> PruneReport {
    let mut report = PruneReport::default();

    // Derive the workspace root + owning repos exactly as `prepare_worktree`
    // does. If we can't, there is nothing we can safely prune — bail (no error).
    let workspace_root = match derive_workspace_root(project_dir) {
        Ok(ws) => ws,
        Err(e) => {
            tracing::debug!(
                "spawn-prune: cannot derive workspace root from {:?} ({}); skipping sweep",
                project_dir,
                e
            );
            return report;
        }
    };
    let repo_root = match find_repo_root(project_dir) {
        Ok(r) => r,
        Err(e) => {
            tracing::debug!(
                "spawn-prune: cannot find runner repo root from {:?} ({}); skipping sweep",
                project_dir,
                e
            );
            return report;
        }
    };
    let schemas_repo_root = {
        let s = workspace_root.join("qontinui-schemas");
        if s.is_dir() {
            Some(s)
        } else {
            None
        }
    };

    let window_hours = window_hours_override.unwrap_or_else(retention_hours);
    let retention = std::time::Duration::from_secs(window_hours.saturating_mul(3600));
    let double_retention = retention.saturating_mul(2);

    // Enumerate `.spawn-*` dirs directly under the workspace root. Anything
    // that isn't a directory whose name starts with the supervisor's own
    // prefix is structurally ignored (invariant 1).
    let mut entries = match tokio::fs::read_dir(&workspace_root).await {
        Ok(e) => e,
        Err(e) => {
            tracing::debug!(
                "spawn-prune: cannot read workspace root {:?} ({}); skipping sweep",
                workspace_root,
                e
            );
            return report;
        }
    };

    loop {
        let entry = match entries.next_entry().await {
            Ok(Some(e)) => e,
            Ok(None) => break,
            Err(e) => {
                tracing::debug!(
                    "spawn-prune: read_dir iteration error: {}; stopping sweep",
                    e
                );
                break;
            }
        };
        let path = entry.path();
        let name = match path.file_name().and_then(|n| n.to_str()) {
            Some(n) => n.to_string(),
            None => continue,
        };
        // Invariant 1: only the supervisor's own scratch prefix, directly under
        // the workspace root. (A bare `.spawn-` with no suffix is still ours.)
        if !name.starts_with(SPAWN_DIR_PREFIX) {
            continue;
        }
        let is_dir = match entry.file_type().await {
            Ok(ft) => ft.is_dir(),
            Err(_) => path.is_dir(),
        };
        if !is_dir {
            continue;
        }

        // Invariant 2: never prune a container in use. A builder holds its
        // container's lock from before `prepare_worktree` until its last read
        // of the tree, so a held lock IS "in use". Only TRIED here: a sweep
        // must never wait behind a build. The guard is held through the checks
        // below and the removal, so a builder that arrives meanwhile waits for
        // the removal to finish and then materializes a fresh container.
        let _held = match locks.try_take(&path, SPAWN_SWEEP_TAKER) {
            Ok(guard) => guard,
            Err(held) => {
                report.kept.push((path.clone(), format!("in use: {held}")));
                continue;
            }
        };

        // Age check (invariant 3, part A). Unknown age ⇒ keep (safe default).
        let age = match dir_age(&path, now) {
            Some(a) => a,
            None => {
                report
                    .kept
                    .push((path.clone(), "age unknown (mtime unreadable)".to_string()));
                continue;
            }
        };
        if age < retention {
            report.kept.push((
                path.clone(),
                format!(
                    "used within the retention window ({}h)",
                    retention.as_secs() / 3600
                ),
            ));
            continue;
        }

        // Dirty double-retention (invariant 3, part B). A dirty registered
        // worktree is only prunable once it has aged past DOUBLE the window.
        if container_has_dirty_worktree(&path).await && age < double_retention {
            report.kept.push((
                path.clone(),
                format!(
                    "dirty worktree, awaiting double-retention ({}h)",
                    double_retention.as_secs() / 3600
                ),
            ));
            continue;
        }

        // Safe to remove.
        match remove_spawn_container(&path, &repo_root, schemas_repo_root.as_deref()).await {
            Ok(()) => {
                tracing::info!(
                    "spawn-prune: removed stale scratch worktree {:?} (unused for {}h, retention {}h)",
                    path,
                    age.as_secs() / 3600,
                    retention.as_secs() / 3600
                );
                report.removed.push(path);
            }
            Err(e) => {
                tracing::warn!(
                    "spawn-prune: failed to remove scratch worktree {:?}: {} (skipping)",
                    path,
                    e
                );
                report.failed.push((path, e));
            }
        }
    }

    report
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_ref_replaces_unsafe_chars() {
        assert_eq!(sanitize_ref("origin/main"), "origin_main");
        assert_eq!(sanitize_ref("feat/spawn-test"), "feat_spawn-test");
        assert_eq!(sanitize_ref("refs/heads/foo@{1}"), "refs_heads_foo__1_");
        assert_eq!(sanitize_ref("v1.2.3"), "v1.2.3");
        assert_eq!(sanitize_ref("a_b-c.d"), "a_b-c.d");
        // pure-unsafe input never yields an empty component
        assert_eq!(sanitize_ref("///"), "___");
        assert_eq!(sanitize_ref(""), "_");
    }

    #[test]
    fn classify_drift_flags_shared_schemas_outside_container() {
        // A cargo error referencing the SHARED schemas checkout (sibling of
        // the container) is residual drift — must be flagged.
        let ws = Path::new("/ws");
        let container = ws.join(".spawn-origin_main");
        let err = "error[E0432]: unresolved import\n  --> /ws/qontinui-schemas/rust/lib.rs:1:5";
        let got =
            classify_drift(err, &container).expect("shared schemas ref must classify as drift");
        assert!(
            got.contains("/ws/qontinui-schemas/rust/lib.rs"),
            "offending path should be the shared schemas file; got {}",
            got
        );
    }

    #[test]
    fn classify_drift_ignores_in_container_errors() {
        // A genuine compile error inside the spawn container (the runner
        // worktree OR the pinned schemas worktree) must NOT be flagged — the
        // caller's ref really did fail to compile.
        let ws = Path::new("/ws");
        let container = ws.join(".spawn-origin_main");
        let in_runner = format!(
            "error[E0277]: trait bound not satisfied\n  --> {}/qontinui-runner/src-tauri/src/main.rs:9:1",
            container.to_string_lossy()
        );
        assert!(
            classify_drift(&in_runner, &container).is_none(),
            "in-container runner error must not classify as drift"
        );
        let in_pinned = format!(
            "error[E0412]: cannot find type\n  --> {}/qontinui-schemas/rust/lib.rs:3:1",
            container.to_string_lossy()
        );
        assert!(
            classify_drift(&in_pinned, &container).is_none(),
            "in-container pinned-schemas error must not classify as drift"
        );
    }

    #[test]
    fn classify_drift_handles_windows_backslash_paths() {
        let ws = Path::new("D:/qontinui-root");
        let container = ws.join(".spawn-origin_main");
        let err = "error: failed to load source for dependency\n  D:\\qontinui-root\\qontinui-schemas\\rust\\Cargo.toml";
        let got = classify_drift(err, &container)
            .expect("backslash shared-schemas path must classify as drift");
        assert!(got.contains("qontinui-schemas/rust/Cargo.toml"));
    }

    #[test]
    fn sanitize_ref_is_stable() {
        let r = "origin/feature/long-branch-name";
        assert_eq!(sanitize_ref(r), sanitize_ref(r));
    }

    #[test]
    fn find_repo_root_errors_when_no_git() {
        // A temp dir with no .git anywhere up to the FS root.
        let tmp = std::env::temp_dir().join("qsup-no-git-xyz-test");
        let _ = std::fs::create_dir_all(&tmp);
        let res = find_repo_root(&tmp);
        // Either errors (no .git) — acceptable. If some ancestor of the
        // system temp dir happens to be a git repo we don't assert the
        // negative; we only assert the error path is well-formed.
        if let Err(e) = res {
            assert!(e.to_string().contains("git repo root"));
        }
    }

    // ---------- workspace-root derivation + placement fixture ----------
    //
    // These tests construct a tempdir simulating the real workspace layout
    // (`<root>/qontinui-runner/...` + `<root>/qontinui-schemas/...`) and
    // exercise the workspace-root derivation + the actual worktree placement.
    // The placement test is the direct empirical guard against the P1 bug:
    // it asserts that from inside the spawn worktree, the runner's
    // upward-relative path-dep `../../qontinui-schemas/rust` resolves to an
    // existing file in the workspace root.

    use std::process::Command as StdCommand;

    /// Run `git <args>` in `cwd`, asserting success.
    fn git_in(cwd: &Path, args: &[&str]) {
        let out = StdCommand::new("git")
            .args(args)
            .current_dir(cwd)
            .output()
            .expect("spawn git");
        assert!(
            out.status.success(),
            "git {:?} (in {:?}) failed: stderr={}",
            args,
            cwd,
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// `git init` a real repo at `dir` with the given seed file and one
    /// commit on `main`, then add an `origin` remote pointing at the repo
    /// itself and `fetch` so `origin/main` resolves (needed by the schemas
    /// pin path, which checks out `origin/main`).
    fn init_repo_with_self_origin(dir: &Path) {
        git_in(dir, &["init", "-q", "-b", "main"]);
        git_in(dir, &["config", "user.email", "test@example.com"]);
        git_in(dir, &["config", "user.name", "test"]);
        git_in(dir, &["add", "-A"]);
        git_in(dir, &["commit", "-q", "-m", "initial"]);
        // Self-remote so `origin/main` is a resolvable ref for worktree pins.
        let dir_str = dir.to_string_lossy().to_string();
        git_in(dir, &["remote", "add", "origin", &dir_str]);
        git_in(dir, &["fetch", "-q", "origin"]);
    }

    /// Build the realistic two-sibling layout under `<base>`:
    ///
    /// ```text
    /// <base>/
    ///   qontinui-schemas/             (a real git repo, origin/main resolvable)
    ///     rust/Cargo.toml
    ///     rust-vision-core/Cargo.toml
    ///   qontinui-runner/              (a real git repo with one commit)
    ///     src-tauri/Cargo.toml        (path = "../../qontinui-schemas/rust")
    /// ```
    ///
    /// Returns `(workspace_root, runner_src_tauri)`.
    fn build_workspace_fixture(base: &Path) -> (PathBuf, PathBuf) {
        // --- schemas repo (its own git repo so a detached worktree can be
        // added from it, pinned at origin/main) ---
        let schemas = base.join("qontinui-schemas");
        let schemas_rust = schemas.join("rust");
        std::fs::create_dir_all(&schemas_rust).expect("mkdir schemas/rust");
        std::fs::write(
            schemas_rust.join("Cargo.toml"),
            "[package]\nname = \"qontinui-types\"\nversion = \"0.0.0\"\nedition = \"2021\"\n\n[lib]\npath = \"lib.rs\"\n",
        )
        .expect("write schemas Cargo.toml");
        std::fs::write(schemas_rust.join("lib.rs"), "").expect("write schemas lib.rs");
        let schemas_vision = schemas.join("rust-vision-core");
        std::fs::create_dir_all(&schemas_vision).expect("mkdir schemas/rust-vision-core");
        std::fs::write(
            schemas_vision.join("Cargo.toml"),
            "[package]\nname = \"qontinui-vision-core\"\nversion = \"0.0.0\"\nedition = \"2021\"\n\n[lib]\npath = \"lib.rs\"\n",
        )
        .expect("write vision Cargo.toml");
        std::fs::write(schemas_vision.join("lib.rs"), "").expect("write vision lib.rs");
        init_repo_with_self_origin(&schemas);

        // --- runner repo ---
        let runner = base.join("qontinui-runner");
        let src_tauri = runner.join("src-tauri");
        std::fs::create_dir_all(&src_tauri).expect("mkdir runner/src-tauri");
        std::fs::write(
            src_tauri.join("Cargo.toml"),
            "[package]\nname = \"qontinui-runner\"\nversion = \"0.0.0\"\nedition = \"2021\"\n\n\
             [dependencies]\n\
             qontinui-types = { path = \"../../qontinui-schemas/rust\" }\n",
        )
        .expect("write runner src-tauri Cargo.toml");
        init_repo_with_self_origin(&runner);

        (base.to_path_buf(), src_tauri)
    }

    #[test]
    fn derive_workspace_root_finds_sibling_layout() {
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let (root, src_tauri) = build_workspace_fixture(tmp.path());
        let got = derive_workspace_root(&src_tauri).expect("derive ws root");
        // Canonicalize both sides — tempfile may hand back a path with the
        // platform's canonical prefix that differs from `tmp.path()`.
        assert_eq!(
            std::fs::canonicalize(&got).unwrap(),
            std::fs::canonicalize(&root).unwrap(),
            "workspace root should be the tempdir base"
        );
    }

    #[test]
    fn derive_workspace_root_errors_on_malformed_layout() {
        // Only one of the two required siblings present — schemas missing.
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let runner_src_tauri = beyond_walk_cap(tmp.path())
            .join("qontinui-runner")
            .join("src-tauri");
        std::fs::create_dir_all(&runner_src_tauri).expect("mkdir");
        let res = derive_workspace_root(&runner_src_tauri);
        let err = res.expect_err("must error when qontinui-schemas is missing");
        let s = err.to_string();
        assert!(
            s.contains("workspace root") && s.contains("qontinui-schemas"),
            "error should name the missing invariant; got: {}",
            s
        );
    }

    #[tokio::test]
    async fn prepare_worktree_nests_runner_and_pins_schemas_so_path_deps_resolve() {
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let (root, src_tauri) = build_workspace_fixture(tmp.path());

        let prepared = prepare_worktree(&src_tauri, "HEAD")
            .await
            .expect("prepare_worktree HEAD");

        // 1. Nested layout: container at <ws>/.spawn-HEAD/, runner worktree
        //    one level deeper at <container>/qontinui-runner/.
        let expected_container = root.join(format!(".spawn-{}", sanitize_ref("HEAD")));
        assert_eq!(
            std::fs::canonicalize(&prepared.container_path).unwrap(),
            std::fs::canonicalize(&expected_container).unwrap(),
            "container must sit at <workspace_root>/.spawn-<ref>/"
        );
        assert_eq!(
            std::fs::canonicalize(&prepared.worktree_path).unwrap(),
            std::fs::canonicalize(expected_container.join("qontinui-runner")).unwrap(),
            "runner worktree must be nested at <container>/qontinui-runner/"
        );

        // 2. The runner's upward-relative path-dep must resolve — and it must
        //    resolve INSIDE the container (the pinned schemas worktree), NOT
        //    the shared <workspace_root>/qontinui-schemas checkout.
        //    From <container>/qontinui-runner/src-tauri/,
        //    "../../qontinui-schemas/rust/Cargo.toml" is the exact path string.
        let path_dep_target = prepared
            .src_tauri
            .join("..")
            .join("..")
            .join("qontinui-schemas")
            .join("rust")
            .join("Cargo.toml");
        let canon = std::fs::canonicalize(&path_dep_target)
            .expect("upward-relative path-dep must resolve to a real file");
        let canon_pinned = std::fs::canonicalize(prepared.schemas_path.join("rust"))
            .expect("pinned schemas rust/ exists");
        assert!(
            canon.starts_with(&canon_pinned),
            "resolved path-dep {:?} must live inside the PINNED schemas worktree {:?} \
             (isolation), not the shared checkout",
            canon,
            canon_pinned
        );
        // And the pinned worktree must be inside the container, not the shared
        // <ws>/qontinui-schemas checkout.
        let canon_container = std::fs::canonicalize(&prepared.container_path).unwrap();
        assert!(
            std::fs::canonicalize(&prepared.schemas_path)
                .unwrap()
                .starts_with(&canon_container),
            "pinned schemas worktree must live inside the spawn container (isolation)"
        );

        // 3. PreparedWorktree fields are well-formed.
        assert_eq!(prepared.requested_ref, "HEAD");
        assert!(!prepared.resolved_sha.is_empty());
        assert!(prepared.src_tauri.ends_with("src-tauri"));

        // Best-effort cleanup so the tempdir's inner repos don't leak worktree
        // registrations (they live only inside `tmp`, so this is local).
        let schemas_repo = root.join("qontinui-schemas");
        cleanup_fresh_worktree(
            &find_repo_root(&src_tauri).unwrap(),
            &prepared.container_path,
            &prepared.worktree_path,
            Some(&schemas_repo),
            Some(&prepared.schemas_path),
        )
        .await;
    }

    // ---------- declared schemas pin (`.github/sibling-pins.conf`) ----------

    const PIN_A: &str = "9f4f7b6001f2028c2824bd591ed2ef452c140ab7";

    #[test]
    fn parse_declared_schemas_pin_reads_the_schemas_line() {
        let conf = format!(
            "# pins\r\nqontinui/ui-bridge      7f766ae656ea460cf848e4cae29d697062e956ee\n\n\
             qontinui/qontinui-schemas\t{PIN_A}   # bumped by sibling-pin-bump.yml\r\n"
        );
        assert_eq!(
            parse_declared_schemas_pin(&conf),
            Ok(Some(PIN_A.to_string())),
            "tab-separated, CRLF line ends and a trailing comment all parse"
        );
    }

    #[test]
    fn parse_declared_schemas_pin_absent_is_none() {
        assert_eq!(parse_declared_schemas_pin(""), Ok(None));
        assert_eq!(
            parse_declared_schemas_pin(
                "# qontinui/qontinui-schemas deadbeef\nqontinui/qontinui-web 4f5ea9f01fd103b37e6edec1f877afe641017bad\n"
            ),
            Ok(None),
            "a commented-out schemas line and other repos' pins are not a schemas pin"
        );
        // NBSP is not a field separator (awk's FS is space/tab), so this is ONE
        // unlisted token to CI, which floats; parity means no pin here either.
        assert_eq!(
            parse_declared_schemas_pin(
                "qontinui/qontinui-schemas\u{a0}9f4f7b6001f2028c2824bd591ed2ef452c140ab7\n"
            ),
            Ok(None)
        );
    }

    #[test]
    fn parse_declared_schemas_pin_refuses_a_malformed_schemas_line() {
        for bad in [
            "qontinui/qontinui-schemas 9f4f7b60",
            "qontinui/qontinui-schemas main",
            "qontinui/qontinui-schemas",
            "qontinui/qontinui-schemas 9f4f7b6001f2028c2824bd591ed2ef452c140ab7 extra",
            "qontinui/qontinui-schemas 9f4f7b6001f2028c2824bd591ed2ef452c140abz",
            // Uppercase hex: git takes it, but CI's `[0-9a-f]` globs refuse it.
            "qontinui/qontinui-schemas 9F4F7B6001F2028C2824BD591ED2EF452C140AB7",
            // Listed twice: ambiguous.
            "qontinui/qontinui-schemas 9f4f7b6001f2028c2824bd591ed2ef452c140ab7\n\
             qontinui/qontinui-schemas 38258049aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        ] {
            let err = parse_declared_schemas_pin(bad).expect_err(bad);
            assert!(err.contains("qontinui/qontinui-schemas"), "{bad}: {err}");
        }
    }

    /// Advance the fixture's schemas `main` by one commit (and its self-origin),
    /// returning `(old_sha, new_sha)`, so a declared pin and `origin/main` differ.
    fn advance_schemas_main(root: &Path) -> (String, String) {
        let schemas = root.join("qontinui-schemas");
        let old = rev_parse_sync(&schemas, "HEAD");
        std::fs::write(schemas.join("rust").join("lib.rs"), "pub struct Newer;\n")
            .expect("write schemas lib.rs");
        git_in(&schemas, &["commit", "-q", "-am", "schemas leads"]);
        git_in(&schemas, &["fetch", "-q", "origin"]);
        (old, rev_parse_sync(&schemas, "HEAD"))
    }

    fn rev_parse_sync(dir: &Path, rev: &str) -> String {
        let out = StdCommand::new("git")
            .args(["rev-parse", rev])
            .current_dir(dir)
            .output()
            .expect("spawn git");
        assert!(out.status.success(), "rev-parse {rev} in {dir:?}");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// Commit a `.github/sibling-pins.conf` with `body` into the runner repo.
    fn commit_runner_pin_file(root: &Path, body: &str) {
        let runner = root.join("qontinui-runner");
        std::fs::create_dir_all(runner.join(".github")).expect("mkdir .github");
        std::fs::write(runner.join(SIBLING_PINS_CONF), body).expect("write pin file");
        git_in(&runner, &["add", "-A"]);
        git_in(&runner, &["commit", "-q", "-m", "declare sibling pins"]);
    }

    #[tokio::test]
    async fn prepare_worktree_pins_schemas_to_the_runners_declared_sha() {
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let (root, src_tauri) = build_workspace_fixture(tmp.path());
        let (declared, main_tip) = advance_schemas_main(&root);
        assert_ne!(declared, main_tip);
        commit_runner_pin_file(&root, &format!("qontinui/qontinui-schemas {declared}\n"));

        let prepared = prepare_worktree(&src_tauri, "HEAD")
            .await
            .expect("prepare_worktree HEAD");
        assert!(prepared.schemas_pin_declared);
        assert_eq!(prepared.schemas_pin_ref, declared);
        assert_eq!(
            prepared.schemas_resolved_sha, declared,
            "the schemas worktree must sit at the runner's declared pin, not origin/main ({main_tip})"
        );
        assert_eq!(rev_parse_sync(&prepared.schemas_path, "HEAD"), declared);

        // Reuse re-pins to the declared sha too, even after the worktree moved.
        git_in(
            &prepared.schemas_path,
            &["checkout", "-q", "--detach", &main_tip],
        );
        let again = prepare_worktree(&src_tauri, "HEAD")
            .await
            .expect("second prepare (reuse)");
        assert_eq!(again.schemas_resolved_sha, declared);

        cleanup_fresh_worktree(
            &find_repo_root(&src_tauri).unwrap(),
            &again.container_path,
            &again.worktree_path,
            Some(&root.join("qontinui-schemas")),
            Some(&again.schemas_path),
        )
        .await;
    }

    #[tokio::test]
    async fn prepare_worktree_without_a_declared_pin_falls_back_to_origin_main() {
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let (root, src_tauri) = build_workspace_fixture(tmp.path());
        let (_old, main_tip) = advance_schemas_main(&root);

        let prepared = prepare_worktree(&src_tauri, "HEAD")
            .await
            .expect("prepare_worktree HEAD");
        assert!(!prepared.schemas_pin_declared);
        assert_eq!(prepared.schemas_pin_ref, SCHEMAS_PIN_REF);
        assert_eq!(prepared.schemas_resolved_sha, main_tip);

        cleanup_fresh_worktree(
            &find_repo_root(&src_tauri).unwrap(),
            &prepared.container_path,
            &prepared.worktree_path,
            Some(&root.join("qontinui-schemas")),
            Some(&prepared.schemas_path),
        )
        .await;
    }

    #[tokio::test]
    async fn prepare_worktree_refuses_a_malformed_declared_pin_and_cleans_up() {
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let (root, src_tauri) = build_workspace_fixture(tmp.path());
        commit_runner_pin_file(&root, "qontinui/qontinui-schemas main\n");

        let err = match prepare_worktree(&src_tauri, "HEAD").await {
            Ok(_) => panic!("a malformed declared pin must not fall back to origin/main"),
            Err(e) => e.to_string(),
        };
        assert!(
            err.contains("sibling-pins.conf"),
            "error names the file: {err}"
        );
        let container = root.join(format!(".spawn-{}", sanitize_ref("HEAD")));
        assert!(
            !container.exists(),
            "the fresh container must be cleaned up on the refusal"
        );
    }

    #[tokio::test]
    async fn prepare_worktree_reuse_repins_existing_container() {
        // Two calls on the same ref must reuse the container (idempotent) and
        // re-pin both worktrees. The second call must not error.
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let (root, src_tauri) = build_workspace_fixture(tmp.path());

        let first = prepare_worktree(&src_tauri, "HEAD")
            .await
            .expect("first prepare");
        let second = prepare_worktree(&src_tauri, "HEAD")
            .await
            .expect("second prepare (reuse) must succeed");

        assert_eq!(
            std::fs::canonicalize(&first.container_path).unwrap(),
            std::fs::canonicalize(&second.container_path).unwrap(),
            "reuse must hit the same container dir"
        );
        assert!(second.schemas_path.join("rust").exists());

        let schemas_repo = root.join("qontinui-schemas");
        cleanup_fresh_worktree(
            &find_repo_root(&src_tauri).unwrap(),
            &second.container_path,
            &second.worktree_path,
            Some(&schemas_repo),
            Some(&second.schemas_path),
        )
        .await;
    }

    #[tokio::test]
    async fn prepare_worktree_migrates_old_flat_layout() {
        // Simulate a pre-migration FLAT container: a runner worktree added
        // directly at <ws>/.spawn-HEAD/ (src-tauri directly inside, no nested
        // qontinui-runner/). prepare_worktree must detect it, tear it down,
        // and rebuild into the nested layout.
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let (root, src_tauri) = build_workspace_fixture(tmp.path());
        let repo_root = find_repo_root(&src_tauri).expect("repo root");

        let container = root.join(format!(".spawn-{}", sanitize_ref("HEAD")));
        // Old flat layout: worktree registered AT the container path.
        git_in(
            &repo_root,
            &[
                "worktree",
                "add",
                "--detach",
                container.to_str().unwrap(),
                "HEAD",
            ],
        );
        assert!(
            is_old_flat_layout(&container),
            "fixture must produce an old flat-layout container (src-tauri directly inside)"
        );

        let prepared = prepare_worktree(&src_tauri, "HEAD")
            .await
            .expect("prepare_worktree must migrate the flat layout");

        // After migration the runner worktree is nested.
        assert_eq!(
            std::fs::canonicalize(&prepared.worktree_path).unwrap(),
            std::fs::canonicalize(container.join("qontinui-runner")).unwrap(),
            "migrated container must use the nested qontinui-runner/ layout"
        );
        assert!(
            !is_old_flat_layout(&prepared.container_path),
            "post-migration container must not look like the old flat layout"
        );

        let schemas_repo = root.join("qontinui-schemas");
        cleanup_fresh_worktree(
            &repo_root,
            &prepared.container_path,
            &prepared.worktree_path,
            Some(&schemas_repo),
            Some(&prepared.schemas_path),
        )
        .await;
    }

    // ---------- validate_existing_worktree (Phase 2) ----------
    //
    // Builds a caller-owned worktree fixture (NOT a managed .spawn-<ref>
    // container) and exercises the happy path + each precise 400.

    /// Build a caller-owned worktree layout under `<base>`:
    ///
    /// ```text
    /// <base>/
    ///   qontinui-schemas/rust/Cargo.toml
    ///   my-checkout/                  ← the "worktree_path" the caller owns
    ///     src-tauri/Cargo.toml        ← path = "../../qontinui-schemas/rust"
    /// ```
    ///
    /// `wt_name` is the worktree dir name (sibling of `qontinui-schemas`).
    /// Returns `(workspace_root, worktree_path)`. The worktree is a real git
    /// repo so `resolved_sha` populates; pass `git_init=false` for the
    /// non-repo variant.
    fn build_existing_worktree_fixture(base: &Path, wt_name: &str, git_init: bool) -> PathBuf {
        let schemas_rust = base.join("qontinui-schemas").join("rust");
        std::fs::create_dir_all(&schemas_rust).expect("mkdir schemas/rust");
        std::fs::write(
            schemas_rust.join("Cargo.toml"),
            "[package]\nname = \"qontinui-types\"\nversion = \"0.0.0\"\nedition = \"2021\"\n",
        )
        .expect("write schemas Cargo.toml");

        let wt = base.join(wt_name);
        let src_tauri = wt.join("src-tauri");
        std::fs::create_dir_all(&src_tauri).expect("mkdir wt/src-tauri");
        std::fs::write(
            src_tauri.join("Cargo.toml"),
            "[package]\nname = \"qontinui-runner\"\nversion = \"0.0.0\"\nedition = \"2021\"\n\n\
             [dependencies]\n\
             qontinui-types = { path = \"../../qontinui-schemas/rust\" }\n",
        )
        .expect("write runner Cargo.toml");
        if git_init {
            git_in(&wt, &["init", "-q", "-b", "main"]);
            git_in(&wt, &["config", "user.email", "test@example.com"]);
            git_in(&wt, &["config", "user.name", "test"]);
            git_in(&wt, &["add", "-A"]);
            git_in(&wt, &["commit", "-q", "-m", "initial"]);
        }
        wt
    }

    #[tokio::test]
    async fn validate_existing_worktree_happy_path_resolves_provenance() {
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let wt = build_existing_worktree_fixture(tmp.path(), "my-checkout", true);
        // A distinct (non-matching) live repo root so the live-tree guard
        // doesn't trip. Any existing dir works for the canonicalize.
        let live_root = tmp.path().join("live-runner");
        std::fs::create_dir_all(&live_root).expect("mkdir live-runner");

        let v = validate_existing_worktree(&wt, &live_root)
            .await
            .expect("validate happy path");
        assert!(
            v.src_tauri.ends_with("src-tauri"),
            "src_tauri must point at the worktree's src-tauri"
        );
        assert!(
            v.resolved_sha.is_some(),
            "a git checkout must populate resolved_sha"
        );
        assert!(v.schemas_path.is_some(), "schemas sibling must be recorded");
        // The fixture's schemas is a sibling of the worktree, not a workspace
        // root containing BOTH qontinui-runner AND qontinui-schemas, so
        // schemas_is_shared is false here.
        assert!(!v.schemas_is_shared);
    }

    #[tokio::test]
    async fn validate_existing_worktree_non_repo_tree_still_validates() {
        // A worktree that isn't a git repo still builds (resolved_sha = None).
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let wt = build_existing_worktree_fixture(tmp.path(), "no-git-checkout", false);
        let live_root = tmp.path().join("live-runner");
        std::fs::create_dir_all(&live_root).expect("mkdir live-runner");

        let v = validate_existing_worktree(&wt, &live_root)
            .await
            .expect("non-repo tree must still validate");
        assert!(
            v.resolved_sha.is_none(),
            "a non-repo tree must have resolved_sha = None, got {:?}",
            v.resolved_sha
        );
    }

    #[tokio::test]
    async fn validate_existing_worktree_rejects_nonexistent_path() {
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let missing = tmp.path().join("does-not-exist");
        let live_root = tmp.path().join("live-runner");
        std::fs::create_dir_all(&live_root).expect("mkdir live-runner");
        let err = validate_existing_worktree(&missing, &live_root)
            .await
            .expect_err("nonexistent path must 400");
        assert!(matches!(err, SupervisorError::Validation(_)));
        assert!(err.to_string().contains("does not exist"));
    }

    #[tokio::test]
    async fn validate_existing_worktree_rejects_live_tree() {
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let wt = build_existing_worktree_fixture(tmp.path(), "my-checkout", true);
        // Pass the worktree itself as the live repo root → must be refused.
        let err = validate_existing_worktree(&wt, &wt)
            .await
            .expect_err("worktree == live tree must 400");
        assert!(err.to_string().contains("worktree_path_is_live_tree"));
    }

    #[tokio::test]
    async fn validate_existing_worktree_rejects_missing_src_tauri() {
        let tmp = tempfile::TempDir::new().expect("tempdir");
        // A dir with the schemas sibling present but NO src-tauri/Cargo.toml.
        let schemas_rust = tmp.path().join("qontinui-schemas").join("rust");
        std::fs::create_dir_all(&schemas_rust).expect("mkdir schemas/rust");
        std::fs::write(schemas_rust.join("Cargo.toml"), "[package]\nname=\"x\"\n").expect("write");
        let wt = tmp.path().join("not-a-runner");
        std::fs::create_dir_all(&wt).expect("mkdir");
        let live_root = tmp.path().join("live-runner");
        std::fs::create_dir_all(&live_root).expect("mkdir live-runner");

        let err = validate_existing_worktree(&wt, &live_root)
            .await
            .expect_err("missing src-tauri must 400");
        assert!(err.to_string().contains("not_a_runner_worktree"));
    }

    #[tokio::test]
    async fn validate_existing_worktree_rejects_unresolved_path_deps() {
        let tmp = tempfile::TempDir::new().expect("tempdir");
        // A runner worktree WITHOUT a ../qontinui-schemas sibling.
        let wt = tmp.path().join("lonely-checkout");
        let src_tauri = wt.join("src-tauri");
        std::fs::create_dir_all(&src_tauri).expect("mkdir wt/src-tauri");
        std::fs::write(
            src_tauri.join("Cargo.toml"),
            "[package]\nname=\"qontinui-runner\"\nversion=\"0.0.0\"\nedition=\"2021\"\n",
        )
        .expect("write runner Cargo.toml");
        let live_root = tmp.path().join("live-runner");
        std::fs::create_dir_all(&live_root).expect("mkdir live-runner");

        let err = validate_existing_worktree(&wt, &live_root)
            .await
            .expect_err("missing schemas sibling must 400");
        assert!(err.to_string().contains("path_deps_unresolved"));
    }

    #[tokio::test]
    async fn cleanup_fresh_worktree_removes_container() {
        // Direct exercise of the cleanup helper: prepare a real isolated
        // worktree set, call cleanup, assert the whole container is gone.
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let (root, src_tauri) = build_workspace_fixture(tmp.path());
        let repo_root = find_repo_root(&src_tauri).expect("find repo root");
        let schemas_repo = root.join("qontinui-schemas");

        let prepared = prepare_worktree(&src_tauri, "HEAD")
            .await
            .expect("prepare_worktree HEAD");
        assert!(prepared.container_path.exists(), "setup: container exists");

        cleanup_fresh_worktree(
            &repo_root,
            &prepared.container_path,
            &prepared.worktree_path,
            Some(&schemas_repo),
            Some(&prepared.schemas_path),
        )
        .await;

        assert!(
            !prepared.container_path.exists(),
            "cleanup_fresh_worktree must remove the container dir; still present: {:?}",
            prepared.container_path
        );
    }

    // ---------- prune_spawn_worktrees_with_window (Phase 4) ----------
    //
    // These build a real workspace fixture, materialize one or more genuine
    // `.spawn-*` containers via `prepare_worktree`, and drive the pruner with
    // an injected `now` so retention boundaries are deterministic without
    // touching mtimes.

    use std::sync::OnceLock;
    use std::time::Duration;

    /// Serializes tests that read or mutate the process-wide retention env var
    /// so a `set_var("0")` in one test can't bleed into another's
    /// `retention_hours()` read while cargo runs tests in parallel threads.
    /// A tokio (async-aware) mutex so the guard may be held across the prune
    /// `.await` without tripping clippy's `await_holding_lock`.
    fn retention_env_guard() -> &'static tokio::sync::Mutex<()> {
        static GUARD: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
        GUARD.get_or_init(|| tokio::sync::Mutex::new(()))
    }

    /// `now` far enough in the future that a just-created container reads as
    /// `hours` old.
    fn now_plus_hours(hours: u64) -> SystemTime {
        SystemTime::now() + Duration::from_secs(hours * 3600)
    }

    #[tokio::test]
    async fn prune_respects_retention_boundary() {
        let _g = retention_env_guard().lock().await;
        // A fresh `.spawn-*` container younger than the window is KEPT; the same
        // container viewed past the window is REMOVED.
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let (root, src_tauri) = build_workspace_fixture(tmp.path());
        let prepared = prepare_worktree(&src_tauri, "HEAD").await.expect("prepare");
        assert!(prepared.container_path.exists());

        let locks = SpawnContainerLocks::default();

        // 24h old, default 48h window → kept.
        let r =
            prune_spawn_worktrees_with_window(&src_tauri, &locks, now_plus_hours(24), None).await;
        assert!(
            prepared.container_path.exists(),
            "container younger than retention must be kept"
        );
        assert!(r.removed.is_empty());
        assert_eq!(r.kept.len(), 1);

        // 49h old, default 48h window → removed (clean worktree, single window).
        let r =
            prune_spawn_worktrees_with_window(&src_tauri, &locks, now_plus_hours(49), None).await;
        assert!(
            !prepared.container_path.exists(),
            "container older than retention must be removed; still present: {:?}",
            prepared.container_path
        );
        assert_eq!(r.removed.len(), 1);
        assert!(
            !root.join(".spawn-HEAD").exists(),
            "the named container dir must be gone after prune"
        );
    }

    /// Age is LAST USE, not creation (plan
    /// `2026-11-13-spawn-test-opportunistic-prune-deletes-the-container-it-just-built`,
    /// D2). The reuse path writes only inside the nested worktrees, so without
    /// the stamp a container reused that very day read as old as its creation,
    /// and a sweep pruned it between uses.
    #[tokio::test]
    async fn a_reused_container_ages_from_its_last_use_not_its_creation() {
        let _g = retention_env_guard().lock().await;
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let (root, src_tauri) = build_workspace_fixture(tmp.path());
        let created = prepare_worktree(&src_tauri, "HEAD").await.expect("prepare");

        // Created 200h ago and not used since: past even the dirty window (96h).
        set_dir_mtime(
            &created.container_path,
            SystemTime::now() - Duration::from_secs(200 * 3600),
        )
        .expect("backdate the container");
        let idle = dir_age(&created.container_path, SystemTime::now()).expect("an age");
        assert!(
            idle >= Duration::from_secs(199 * 3600),
            "fixture: the backdate must take, read {idle:?}"
        );

        let reused = prepare_worktree(&src_tauri, "HEAD")
            .await
            .expect("prepare again (reuse)");
        let age = dir_age(&reused.container_path, SystemTime::now()).expect("an age");
        assert!(
            age < Duration::from_secs(60),
            "a container prepare_worktree just reused must read as just used, not {age:?} old"
        );

        // So the default-window sweep keeps it.
        let r = prune_spawn_worktrees_with_window(
            &src_tauri,
            &SpawnContainerLocks::default(),
            SystemTime::now(),
            None,
        )
        .await;
        assert!(
            reused.container_path.exists() && r.removed.is_empty(),
            "a container used moments ago was pruned: {r:?}"
        );

        cleanup_fresh_worktree(
            &find_repo_root(&src_tauri).unwrap(),
            &reused.container_path,
            &reused.worktree_path,
            Some(&root.join("qontinui-schemas")),
            Some(&reused.schemas_path),
        )
        .await;
    }

    #[tokio::test]
    async fn prune_window_override_maps_to_age_window() {
        let _g = retention_env_guard().lock().await;
        // With an explicit `Some(window_hours)` override, the env-derived
        // default (48h) is ignored. A 12h-old container is KEPT under a 24h
        // override and REMOVED under a 6h override — same container, same env.
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let (_root, src_tauri) = build_workspace_fixture(tmp.path());
        let prepared = prepare_worktree(&src_tauri, "HEAD").await.expect("prepare");
        let locks = SpawnContainerLocks::default();

        // 12h old, override 24h → kept (younger than the override window).
        let r = prune_spawn_worktrees_with_window(&src_tauri, &locks, now_plus_hours(12), Some(24))
            .await;
        assert!(
            prepared.container_path.exists(),
            "12h container must be kept under a 24h override window"
        );
        assert!(r.removed.is_empty());

        // 12h old, override 6h → removed (older than the override window).
        let r = prune_spawn_worktrees_with_window(&src_tauri, &locks, now_plus_hours(12), Some(6))
            .await;
        assert!(
            !prepared.container_path.exists(),
            "12h container must be removed under a 6h override window"
        );
        assert_eq!(r.removed.len(), 1);
    }

    /// A container whose lock is held is in use, and no window prunes it: not
    /// even `0`, which is what `DELETE /spawn-worktrees?older_than_hours=0`
    /// passes (plan
    /// `2026-11-13-spawn-test-opportunistic-prune-deletes-the-container-it-just-built`,
    /// D1). The lock is the one "in use" signal, so a builder is protected
    /// whenever it started, with no set of active containers to keep current.
    #[tokio::test]
    async fn prune_keeps_a_container_whose_lock_is_held_even_at_window_zero() {
        let _g = retention_env_guard().lock().await;
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let (_root, src_tauri) = build_workspace_fixture(tmp.path());
        let prepared = prepare_worktree(&src_tauri, "HEAD").await.expect("prepare");
        let locks = SpawnContainerLocks::default();

        // A builder holds it, as one does from before its prepare until its
        // last read of the tree.
        let held = locks.take(&prepared.container_path, "a test build").await;
        let r =
            prune_spawn_worktrees_with_window(&src_tauri, &locks, SystemTime::now(), Some(0)).await;
        assert!(
            prepared.container_path.exists() && r.removed.is_empty(),
            "a container whose lock is held was pruned: {r:?}"
        );
        assert!(
            r.kept.iter().any(|(p, why)| p == &prepared.container_path
                && why.contains("in use")
                && why.contains("a test build")),
            "the kept reason must say it is in use, and by whom; got {:?}",
            r.kept
        );

        // Released, the same sweep removes it: the lock was all that kept it.
        drop(held);
        let r =
            prune_spawn_worktrees_with_window(&src_tauri, &locks, SystemTime::now(), Some(0)).await;
        assert!(
            !prepared.container_path.exists(),
            "fixture: with its lock free, a window of 0 must prune it: {r:?}"
        );
        assert_eq!(r.removed, vec![prepared.container_path.clone()]);
        assert!(
            locks.try_take(&prepared.container_path, "a probe").is_ok(),
            "the sweep must let go of the lock it held while removing the container"
        );
    }

    /// The managed runner worktree is recognised by where it sits, so it is
    /// still recognised once a sweep has deleted it.
    #[test]
    fn a_managed_runner_worktree_is_recognised_by_its_place_alone() {
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let root = tmp.path();
        let src_tauri = root.join("qontinui-runner").join("src-tauri");
        std::fs::create_dir_all(&src_tauri).expect("mkdir runner/src-tauri");
        std::fs::create_dir_all(root.join("qontinui-schemas")).expect("mkdir schemas");

        let managed = runner_worktree_path_for_ref(&src_tauri, "origin/main").expect("a path");
        assert!(!managed.exists(), "fixture: never materialized");
        assert!(is_managed_runner_worktree(&src_tauri, &managed));

        for not_managed in [
            root.join("qontinui-runner"),
            root.join(".spawn-origin_main").join("qontinui-schemas"),
            root.join(".spawning").join("qontinui-runner"),
            root.join("elsewhere")
                .join(".spawn-origin_main")
                .join("qontinui-runner"),
        ] {
            assert!(
                !is_managed_runner_worktree(&src_tauri, &not_managed),
                "{not_managed:?} is not a managed container's runner worktree"
            );
        }
    }

    /// Two spellings of one container share one lock on every platform: a
    /// Linux or WSL workspace can sit on a case-insensitive mount too, where
    /// refs differing only in case name one directory. A different ref still
    /// gets a lock of its own.
    #[test]
    fn lock_keys_fold_case_on_every_platform() {
        let upper = Path::new("/W/.spawn-Origin_Main");
        let lower = Path::new("/w/.spawn-origin_main");
        assert_eq!(lock_key(upper), lock_key(lower));
        assert_eq!(lock_key(lower), lower);

        let locks = SpawnContainerLocks::default();
        let _held = locks.try_take(upper, "first").expect("free");
        let refused = locks
            .try_take(lower, "second")
            .err()
            .expect("the other spelling finds the same lock");
        assert_eq!(refused.holder.as_deref(), Some("first"));
        assert_eq!(locks.holder(lower).as_deref(), Some("first"));
        locks
            .try_take(Path::new("/w/.spawn-feature_x"), "third")
            .expect("another ref's container has a lock of its own");
    }

    /// A held container names its holder to whoever is refused it, until that
    /// holder lets go.
    #[test]
    fn a_held_container_names_its_holder_until_it_is_released() {
        let locks = SpawnContainerLocks::default();
        let container = Path::new("/ws/.spawn-origin_main");
        assert_eq!(locks.holder(container), None);
        let held = locks
            .try_take(container, "spawn-test test-1")
            .expect("free");
        assert_eq!(
            locks.holder(container).as_deref(),
            Some("spawn-test test-1")
        );
        let refused = locks
            .try_take(container, "primary rebuild")
            .err()
            .expect("held");
        assert_eq!(refused.holder.as_deref(), Some("spawn-test test-1"));
        assert_eq!(refused.to_string(), "held by spawn-test test-1");
        drop(held);
        assert_eq!(
            locks.holder(container),
            None,
            "a released lock names nobody"
        );
        let retaken = locks
            .try_take(container, "primary rebuild")
            .expect("free once its holder let go");
        let refused = locks.try_take(container, "a probe").err().expect("held");
        assert_eq!(
            refused.holder.as_deref(),
            Some("primary rebuild"),
            "the new holder's label, not a stale one"
        );
        drop(retaken);
    }

    #[test]
    fn only_a_full_hex_object_name_skips_the_fetch() {
        assert!(is_full_sha(&"a".repeat(40)));
        assert!(is_full_sha(&"0123456789abcdef".repeat(4)));
        assert!(!is_full_sha("origin/main"));
        assert!(!is_full_sha("HEAD"));
        assert!(!is_full_sha("abc1234"));
        assert!(!is_full_sha(&"g".repeat(40)));
    }

    /// A spawn-test `git_ref` may be a full sha pushed after the last fetch.
    /// It exists only on origin, so preparing it must still fetch.
    #[tokio::test]
    async fn a_full_sha_that_exists_only_on_origin_still_prepares() {
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let (_root, src_tauri) = build_workspace_fixture(tmp.path());
        let runner = src_tauri.parent().expect("runner root").to_path_buf();

        // An upstream with one commit the runner repo has never fetched.
        let upstream = tmp.path().join("upstream");
        git_in(
            tmp.path(),
            &[
                "clone",
                "-q",
                &runner.to_string_lossy(),
                &upstream.to_string_lossy(),
            ],
        );
        git_in(&upstream, &["config", "user.email", "test@example.com"]);
        git_in(&upstream, &["config", "user.name", "test"]);
        std::fs::write(upstream.join("pushed-later.txt"), "x").expect("write");
        git_in(&upstream, &["add", "-A"]);
        git_in(&upstream, &["commit", "-q", "-m", "pushed later"]);
        let out = StdCommand::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(&upstream)
            .output()
            .expect("rev-parse");
        let sha = String::from_utf8_lossy(&out.stdout).trim().to_string();
        assert!(is_full_sha(&sha), "{sha}");
        git_in(
            &runner,
            &["remote", "set-url", "origin", &upstream.to_string_lossy()],
        );
        assert!(
            !checkout_is_local_commit(&runner, &sha).await,
            "the fixture's sha must not be in the runner repo yet"
        );

        let prepared = prepare_worktree(&src_tauri, &sha)
            .await
            .expect("a full sha that exists only on origin must prepare");
        assert_eq!(prepared.resolved_sha, sha);
        assert!(prepared.worktree_path.join("pushed-later.txt").exists());
    }

    #[tokio::test]
    async fn prune_leaves_non_spawn_dirs_untouched() {
        let _g = retention_env_guard().lock().await;
        // A sibling dir that does NOT start with `.spawn-` is never touched,
        // even when very old.
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let (root, src_tauri) = build_workspace_fixture(tmp.path());

        // A decoy dir adjacent to where spawn containers live.
        let decoy = root.join("important-checkout");
        std::fs::create_dir_all(decoy.join("src")).expect("mkdir decoy");
        std::fs::write(decoy.join("src").join("keep.txt"), "do not delete").expect("write decoy");
        // And a near-miss that starts with `.spawn` but not `.spawn-`.
        let near_miss = root.join(".spawning");
        std::fs::create_dir_all(&near_miss).expect("mkdir near miss");

        let locks = SpawnContainerLocks::default();
        let _ =
            prune_spawn_worktrees_with_window(&src_tauri, &locks, now_plus_hours(999), None).await;

        assert!(decoy.exists(), "non-spawn dir must be untouched");
        assert!(
            decoy.join("src").join("keep.txt").exists(),
            "non-spawn dir contents must be untouched"
        );
        assert!(
            near_miss.exists(),
            "a `.spawning` dir (not `.spawn-`) must be untouched"
        );
        // The two real sibling repos must also survive.
        assert!(root.join("qontinui-runner").exists());
        assert!(root.join("qontinui-schemas").exists());
    }

    #[tokio::test]
    async fn prune_keeps_dirty_worktree_until_double_retention() {
        let _g = retention_env_guard().lock().await;
        // A container whose runner worktree has uncommitted changes is kept
        // past the single window but removed past DOUBLE the window.
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let (root, src_tauri) = build_workspace_fixture(tmp.path());
        let prepared = prepare_worktree(&src_tauri, "HEAD").await.expect("prepare");

        // Dirty the runner worktree: add an untracked file (porcelain reports it).
        std::fs::write(
            prepared.worktree_path.join("src-tauri").join("DIRTY.txt"),
            "peer edit",
        )
        .expect("write dirty file");

        let locks = SpawnContainerLocks::default();

        // 50h old: past single 48h window but a dirty tree needs 96h → kept.
        let r =
            prune_spawn_worktrees_with_window(&src_tauri, &locks, now_plus_hours(50), None).await;
        assert!(
            prepared.container_path.exists(),
            "dirty container past single window but under double must be kept"
        );
        assert!(
            r.kept
                .iter()
                .any(|(p, why)| p == &prepared.container_path && why.contains("dirty")),
            "kept reason must cite the dirty double-retention rule; got {:?}",
            r.kept
        );

        // 97h old: past double 96h window → removed even though dirty.
        let r =
            prune_spawn_worktrees_with_window(&src_tauri, &locks, now_plus_hours(97), None).await;
        assert!(
            !prepared.container_path.exists(),
            "dirty container past double window must be removed"
        );
        assert_eq!(r.removed.len(), 1);
        let _ = root; // root used above
    }

    #[tokio::test]
    async fn prune_broken_worktree_fallback_dir_delete() {
        let _g = retention_env_guard().lock().await;
        // A `.spawn-*` container that is NOT a registered git worktree (broken /
        // never-registered) must still be removed via the directory-delete
        // fallback path, once aged out.
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let (root, src_tauri) = build_workspace_fixture(tmp.path());

        // Hand-build a fake spawn container with NO git worktree registration:
        // just directories that look like the nested layout, no `.git`.
        let broken = root.join(".spawn-broken");
        std::fs::create_dir_all(broken.join("qontinui-runner").join("src-tauri"))
            .expect("mkdir broken runner");
        std::fs::create_dir_all(broken.join("qontinui-schemas").join("rust"))
            .expect("mkdir broken schemas");
        std::fs::write(broken.join("qontinui-runner").join("marker"), "x").expect("write marker");
        assert!(broken.exists());

        let locks = SpawnContainerLocks::default();
        // Aged well past retention → the `git worktree remove` no-ops (not a
        // registered worktree) and the dir delete fallback removes it.
        let r =
            prune_spawn_worktrees_with_window(&src_tauri, &locks, now_plus_hours(999), None).await;
        assert!(
            !broken.exists(),
            "broken/unregistered spawn container must be removed via dir-delete fallback"
        );
        assert!(
            r.removed.iter().any(|p| p == &broken),
            "report must list the broken container as removed; got {:?}",
            r.removed
        );
    }

    #[tokio::test]
    async fn prune_retention_env_override_zero_prunes_idle_immediately() {
        let _g = retention_env_guard().lock().await;
        // QONTINUI_SPAWN_WORKTREE_RETENTION_HOURS=0 prunes an idle clean
        // container even at age ~0. The env guard serializes against the other
        // prune tests so this `set_var("0")` can't bleed into their default-window
        // reads.
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let (_root, src_tauri) = build_workspace_fixture(tmp.path());
        let prepared = prepare_worktree(&src_tauri, "HEAD").await.expect("prepare");

        let locks = SpawnContainerLocks::default();

        // With a 0h window, a brand-new (age ~0) clean container is prunable.
        std::env::set_var(SPAWN_RETENTION_ENV, "0");
        let r =
            prune_spawn_worktrees_with_window(&src_tauri, &locks, SystemTime::now(), None).await;
        std::env::remove_var(SPAWN_RETENTION_ENV);

        assert!(
            !prepared.container_path.exists(),
            "with retention=0 an idle clean container must be pruned immediately"
        );
        assert_eq!(r.removed.len(), 1);
    }
}
