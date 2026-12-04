//! CI-enforced hygiene over the runner's machine-local artifact roster.
//!
//! # Why this exists
//!
//! The runner drops machine-local artifacts into every repo it manages
//! (`.mcp.json`, the two `agent-worktrees` container spellings,
//! `.coord-mcp-status` with its `.coord-mcp-status.tmp-*` atomic-replace temp
//! file, and `.claude/worktrees/`). None of them is source, and
//! every one of them makes `git status --porcelain` non-empty while it is
//! untracked-and-unignored.
//!
//! That is not cosmetic. `dev-start.ps1`'s `Resolve-PrimaryTreeStaleness`
//! treats a non-empty porcelain as uncommitted WIP and *skips* its
//! `merge --ff-only origin/main`, so a single stray artifact pins the primary
//! checkout behind main indefinitely — this repo sat 26 commits behind for
//! weeks because of two stale `.claude/` command files (#166).
//!
//! The roster was promoted into `.gitignore` in three separate rounds —
//! `.mcp.json`, then `.claude/` (#166), then `.agent-worktrees/` and
//! `.coord-mcp-status` (#167) — and each round left the next one behind,
//! because nothing checked the roster as a whole. Prose in `.gitignore`
//! cannot notice a missing entry. These tests can.
//!
//! # What each test proves
//!
//! 1. every roster entry is ignored **by the tracked `.gitignore`**, not merely
//!    by `.git/info/exclude` (which is local-only and lost on a fresh clone and
//!    in CI — and which the runner writes best-effort, swallowing every IO
//!    error, so it is never the durable statement);
//! 2. no roster entry has reached the index, the way two `__pycache__` `.pyc`
//!    files did before that entry existed;
//! 3. the roster this file hard-codes still matches the roster the runner
//!    actually enumerates **on `origin/main`** — read either from the copy
//!    `ci.yml` checks out, or from a sibling checkout's `origin/main` ref.
//!    Never from a working tree, and never only where a checkout happens to
//!    sit: as #168 shipped it, check 3 read the local sibling's TREE and did
//!    not run in CI at all, so its verdict was a property of the reader's box
//!    rather than of the roster.

use std::path::PathBuf;
use std::process::Command;

/// The runner's machine-local artifact roster.
///
/// Authoritative definition: qontinui-runner
/// `src-tauri/src/fleet.rs::MANAGED_REPO_EXCLUDES`. It is duplicated here
/// because that repo is not a build dependency of this one — the roster is a
/// handful of string literals, and taking a build dep on the runner to read
/// them would be absurd. `roster_matches_the_runner_definition` is what stops the copy
/// rotting, and `ci.yml` supplies it the runner's `origin/main` `fleet.rs` so
/// it runs on every PR rather than only where a sibling checkout happens to
/// sit.
const MACHINE_LOCAL_ARTIFACTS: &[&str] = &[
    ".mcp.json",
    "agent-worktrees/",
    ".agent-worktrees/",
    ".coord-mcp-status",
    // The runner's breadcrumb atomic-replace temp file
    // (`coord_mcp::replace_breadcrumb`), left behind by a crash between its
    // write and its rename; added runner-side beside `.coord-mcp-status`.
    ".coord-mcp-status.tmp-*",
    // Added runner-side by `703123d50` ("exclude .claude/worktrees/ so a skill
    // worktree cannot pin a repo"). Already ignored here by the broader
    // `.claude/` entry, so only the roster lagged — which is precisely the
    // drift `roster_matches_the_runner_definition` exists to announce.
    ".claude/worktrees/",
];

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// True when we are running somewhere a green result is load-bearing.
///
/// GitHub Actions sets `CI=true`. A test that cannot perform its check must not
/// quietly pass *there*, or the control degrades to decoration — the exact
/// failure mode this file exists to prevent.
fn is_ci() -> bool {
    std::env::var_os("CI").is_some_and(|v| !v.is_empty())
}

struct GitOutput {
    code: Option<i32>,
    stdout: String,
}

/// Run `git` in the repo root. `None` means git could not be executed at all
/// (absent binary), which is distinct from git running and reporting a verdict.
fn git(args: &[&str]) -> Option<GitOutput> {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo_root())
        .args(args)
        .output()
        .ok()?;
    Some(GitOutput {
        code: out.status.code(),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
    })
}

/// `Some(true)` inside a work tree, `Some(false)` outside one, `None` when git
/// itself is unavailable.
fn inside_work_tree() -> Option<bool> {
    let out = git(&["rev-parse", "--is-inside-work-tree"])?;
    Some(out.stdout.trim() == "true")
}

/// Resolve the git precondition, or explain why the test is being skipped.
///
/// Returns `false` (skip) only outside CI. In CI an unusable git is a hard
/// failure: every CI leg checks the repo out with `actions/checkout`, so git
/// being unusable there means the check silently stopped running.
fn require_git(test: &str) -> bool {
    match inside_work_tree() {
        Some(true) => true,
        other => {
            let why = match other {
                None => "the `git` binary could not be executed",
                Some(false) => "this directory is not a git work tree",
                Some(true) => unreachable!(),
            };
            assert!(
                !is_ci(),
                "{test}: {why}, so the machine-local artifact roster was NOT \
                 verified. In CI this is a failure, not a skip — every leg \
                 checks the repo out with actions/checkout, so an unusable git \
                 means this control stopped running rather than passing."
            );
            println!("SKIP {test}: {why} (result is UNKNOWN, not a pass).");
            false
        }
    }
}

/// Every roster entry must be ignored, and ignored *by `.gitignore`* — the
/// tracked file that survives a fresh clone and reaches CI.
///
/// `.git/info/exclude` also matches these paths on a machine the runner has
/// touched, and `.gitignore` correctly takes precedence over it, so asserting
/// on the reported source is what distinguishes "promoted" from "still only
/// local". That is exactly the check #167 performed by hand.
#[test]
fn every_machine_local_artifact_is_ignored_by_the_tracked_gitignore() {
    if !require_git("every_machine_local_artifact_is_ignored_by_the_tracked_gitignore") {
        return;
    }

    let mut problems = Vec::new();
    // The evidence this control produces. A green assertion says only that
    // nothing was wrong; the per-artifact provenance says what was actually
    // checked, and an unauditable control is indistinguishable from an absent
    // one. `ci.yml` re-runs this binary with --nocapture so the log keeps it.
    let mut verdicts = Vec::new();

    for artifact in MACHINE_LOCAL_ARTIFACTS {
        // `--no-index` keeps the answer about the ignore rules alone, so the
        // verdict does not depend on whether the path happens to exist here.
        let Some(out) = git(&["check-ignore", "-v", "--no-index", artifact]) else {
            problems.push(format!("{artifact}: could not execute git"));
            continue;
        };

        // `git check-ignore`: 0 = ignored, 1 = not ignored, anything else is an
        // error. Only 0 carries a `-v` provenance line to parse.
        if out.code != Some(0) {
            problems.push(format!(
                "{artifact}: NOT ignored (git check-ignore exit {:?}). Add it to \
                 .gitignore — while it is unignored, one such file left in a \
                 checkout makes `git status --porcelain` non-empty and blocks \
                 dev-start's `merge --ff-only origin/main`.",
                out.code
            ));
            continue;
        }
        // `-v` output is `<source>:<line>:<pattern>\t<path>`, and the SOURCE is
        // what distinguishes "promoted" from "still only local". Test it by
        // prefix rather than by splitting on `:`, because a colon appears on
        // BOTH sides of the field: an absolute `core.excludesFile` source
        // starts `C:` on Windows (a left split truncates it to a drive
        // letter), and a gitignore pattern may contain one (a right split
        // then swallows a field). A prefix test is exact for the only
        // question asked — is this the tracked .gitignore at the repo root.
        let line = out.stdout.lines().next().unwrap_or_default();
        let before_tab = line.split('\t').next().unwrap_or_default();
        if !before_tab.starts_with(".gitignore:") {
            problems.push(format!(
                "{artifact}: not ignored by the tracked .gitignore — git \
                 check-ignore reports `{}`. `.git/info/exclude` is \
                 local-only — lost on a fresh clone and in CI — and the \
                 runner writes it best-effort, swallowing every IO error. \
                 Promote the pattern into .gitignore.",
                line.trim()
            ));
        } else {
            verdicts.push(format!("{artifact} <- {}", line.trim()));
        }
    }

    assert!(
        problems.is_empty(),
        "machine-local artifacts are not fully promoted into .gitignore:\n  - {}",
        problems.join("\n  - ")
    );

    println!(
        "every_machine_local_artifact_is_ignored_by_the_tracked_gitignore:\n  {}",
        verdicts.join("\n  ")
    );
}

/// No roster entry may reach the index. An ignore rule does not apply to an
/// already-tracked path, so a committed machine-local artifact keeps dirtying
/// every checkout regardless of `.gitignore` — the way two `.pyc` files reached
/// the index before the `__pycache__` entry existed.
#[test]
fn no_machine_local_artifact_is_tracked() {
    if !require_git("no_machine_local_artifact_is_tracked") {
        return;
    }

    let mut tracked = Vec::new();

    for artifact in MACHINE_LOCAL_ARTIFACTS {
        let Some(out) = git(&["ls-files", "--", artifact]) else {
            panic!("{artifact}: could not execute git");
        };
        for path in out.stdout.lines().map(str::trim).filter(|l| !l.is_empty()) {
            tracked.push(format!("{artifact} -> {path}"));
        }
    }

    assert!(
        tracked.is_empty(),
        "machine-local artifacts are TRACKED, so .gitignore cannot suppress \
         them and every checkout reads dirty. Remove them from the index with \
         `git rm --cached <path>`:\n  - {}",
        tracked.join("\n  - ")
    );
}

/// Where the runner's roster was read from, so a verdict can name its source.
///
/// The distinction is the whole point: a roster read from a checkout's WORKING
/// TREE is evidence about that checkout and nothing else, and the primary
/// sibling checkout is routinely the stalest thing in the workspace — nobody's
/// active worktree, so nobody pulls it.
struct RosterSource {
    /// Human-readable provenance, printed in every verdict.
    label: String,
    source: String,
    /// The runner's `coord_mcp.rs` from the SAME origin, when it could be read.
    ///
    /// `MANAGED_REPO_EXCLUDES` names three of its entries by path
    /// (`crate::coord_mcp::MCP_JSON_FILE`, `COORD_MCP_STATUS_FILE`,
    /// `COORD_MCP_STATUS_TMP_GLOB`; runner `a32edd4e4`, 2026-11-27) rather than
    /// as literals, so the roster cannot be read from `fleet.rs` alone. `None`
    /// means any entry spelled as a `coord_mcp` path is unresolvable, which the
    /// parser reports as UNKNOWN — never as a shorter roster.
    consts: Option<String>,
}

/// Read the runner's `coord_mcp.rs` beside `fleet.rs`, from the same kind of
/// source: `$QONTINUI_RUNNER_COORD_MCP_RS` (the CI arm), else the sibling
/// checkout's `origin/main`. Never a working tree.
fn runner_coord_mcp_source(sibling: Option<(&std::path::Path, &str)>) -> Option<String> {
    if let Some(path) = std::env::var_os("QONTINUI_RUNNER_COORD_MCP_RS") {
        let path = PathBuf::from(path);
        return Some(std::fs::read_to_string(&path).unwrap_or_else(|e| {
            panic!(
                "QONTINUI_RUNNER_COORD_MCP_RS points at {} which could not be \
                 read: {e}. It is set explicitly, so an unreadable file is a \
                 broken configuration, not an absent source.",
                path.display()
            )
        }));
    }
    let (runner, sha) = sibling?;
    let show = Command::new("git")
        .arg("-C")
        .arg(runner)
        .args(["show", &format!("{sha}:src-tauri/src/coord_mcp.rs")])
        .output()
        .ok()?;
    show.status
        .success()
        .then(|| String::from_utf8_lossy(&show.stdout).into_owned())
}

/// Resolve the runner's `fleet.rs` **as it stands on `origin/main`**.
///
/// Two sources, in order, and neither is a working tree:
///
/// 1. `$QONTINUI_RUNNER_FLEET_RS` — a file the caller has already fetched from
///    the runner's default branch. This is the CI arm: `ci.yml` sparse-checks
///    out `qontinui-runner` and points this at it, which is what makes the
///    cross-check load-bearing in the one place a green result is load-bearing.
/// 2. A sibling `../qontinui-runner` checkout, read with
///    `git show origin/main:src-tauri/src/fleet.rs` — the checkout's REMOTE-
///    TRACKING ref, never its working tree. A checkout whose `origin/main` will
///    not resolve yields UNKNOWN; it does NOT fall back to the tree, because
///    the tree is exactly what produced the false pass this replaces.
///
/// `None` is UNKNOWN — reported, never counted as a pass.
fn runner_roster_source() -> Option<RosterSource> {
    if let Some(path) = std::env::var_os("QONTINUI_RUNNER_FLEET_RS") {
        let path = PathBuf::from(path);
        let source = std::fs::read_to_string(&path).unwrap_or_else(|e| {
            panic!(
                "QONTINUI_RUNNER_FLEET_RS points at {} which could not be read: \
                 {e}. It is set explicitly, so an unreadable file is a broken \
                 configuration, not an absent source.",
                path.display()
            )
        });
        return Some(RosterSource {
            label: format!("$QONTINUI_RUNNER_FLEET_RS ({})", path.display()),
            source,
            consts: runner_coord_mcp_source(None),
        });
    }

    // Both worktree layouts in use put sibling repos one level up
    // (`qontinui-worktrees/<uuid>/<repo>` and `.agent-worktrees/<agent_id>/<repo>`),
    // which is also true of the primary checkout under the workspace root.
    let runner = repo_root().parent()?.join("qontinui-runner");
    if !runner.join(".git").exists() {
        return None;
    }

    // Resolve `origin/main` ONCE and read every file through that sha, so a
    // fetch between reads cannot pair `fleet.rs` and `coord_mcp.rs` from two
    // commits. The sha also names the verdict, so it is auditable against a
    // specific tree rather than "whatever that checkout had fetched".
    let rev = Command::new("git")
        .arg("-C")
        .arg(&runner)
        .args(["rev-parse", "--verify", "origin/main^{commit}"])
        .output()
        .ok()?;
    if !rev.status.success() {
        return None;
    }
    let sha = String::from_utf8_lossy(&rev.stdout).trim().to_string();
    if sha.is_empty() {
        return None;
    }

    let show = Command::new("git")
        .arg("-C")
        .arg(&runner)
        .args(["show", &format!("{sha}:src-tauri/src/fleet.rs")])
        .output()
        .ok()?;
    if !show.status.success() {
        return None;
    }

    Some(RosterSource {
        label: format!(
            "{}@origin/main ({})",
            runner.display(),
            &sha[..12.min(sha.len())]
        ),
        source: String::from_utf8_lossy(&show.stdout).into_owned(),
        consts: runner_coord_mcp_source(Some((&runner, &sha))),
    })
}

/// Remove `//` line comments (doc comments included) that sit OUTSIDE string
/// literals, keeping the newlines.
///
/// Both the array scan and the const lookup run on this, because a comment can
/// carry exactly the characters they key on: runner `fleet.rs` writes
/// ``[`X`]`` doc links inside plain `//` comments, and a `]` in a comment inside
/// the array would otherwise end the array early and yield a SHORTER roster
/// rather than `None`; a commented-out older `const X: &str = "...";` would
/// otherwise resolve to a stale value.
fn strip_line_comments(source: &str) -> String {
    let mut out = String::with_capacity(source.len());
    let mut chars = source.chars().peekable();
    let mut in_str = false;
    while let Some(c) = chars.next() {
        if in_str {
            out.push(c);
            match c {
                '\\' => {
                    if let Some(n) = chars.next() {
                        out.push(n);
                    }
                }
                '"' => in_str = false,
                _ => {}
            }
            continue;
        }
        match c {
            '"' => {
                in_str = true;
                out.push(c);
            }
            '/' if chars.peek() == Some(&'/') => {
                for n in chars.by_ref() {
                    if n == '\n' {
                        out.push('\n');
                        break;
                    }
                }
            }
            _ => out.push(c),
        }
    }
    out
}

/// Find `const NAME: &str = "value";` in `source` and return `value`.
///
/// Comments are stripped first, so a commented-out declaration never answers.
/// Only a plain string-literal initializer with no escapes is accepted; an
/// occurrence that is not one is skipped, and if none qualifies the answer is
/// `None`, which the caller reports as UNKNOWN.
fn lookup_str_const(source: &str, name: &str) -> Option<String> {
    let source = strip_line_comments(source);
    let needle = format!("const {name}: &str");
    let mut from = 0;
    while let Some(i) = source[from..].find(&needle) {
        let at = from + i;
        from = at + needle.len();
        // The declaration must open its line (after indentation and an
        // optional visibility), so a stray `const` inside a string or a
        // comment the stripper could not see never answers.
        let line_head = source[..at].rsplit('\n').next().unwrap_or("").trim();
        let boundary = line_head.is_empty()
            || line_head == "pub"
            || (line_head.starts_with("pub(") && line_head.ends_with(')'));
        let Some(rhs) = source[at + needle.len()..].trim_start().strip_prefix('=') else {
            continue;
        };
        let Some(lit) = rhs.trim_start().strip_prefix('"') else {
            continue;
        };
        let Some(end) = lit.find('"') else {
            continue;
        };
        if !boundary || lit[..end].contains('\\') || !lit[end + 1..].trim_start().starts_with(';') {
            continue;
        }
        return Some(lit[..end].to_string());
    }
    None
}

/// Extract the entries of `MANAGED_REPO_EXCLUDES` from runner source.
///
/// An entry is a string literal, a bare `&str` const name (resolved in
/// `fleet.rs` itself), or `crate::coord_mcp::NAME` (resolved ONLY in `consts`,
/// the runner's `coord_mcp.rs`, so a same-named const in `fleet.rs` cannot
/// shadow it). Any other path is unresolvable. Since runner `a32edd4e4` three
/// entries are `coord_mcp` paths, and a literals-only parser read a
/// three-entry roster against this file's six — the red main this fixes.
///
/// Returns `None` when the declaration cannot be located, is not closed by
/// `];`, yields no entries, or holds an entry that cannot be resolved — all
/// "could not read the roster", which the caller reports as UNKNOWN rather
/// than as a mismatch. An empty or partial parse must never masquerade as a
/// real roster: it would fail loudly against a correct list here, and (worse)
/// pass vacuously if this list were ever emptied too.
///
/// The scan deliberately starts after the `=`. The declaration is
/// `const MANAGED_REPO_EXCLUDES: &[&str] = &[…]`, so the first `[` following the
/// name belongs to the *type* `&[&str]`, not to the array — anchoring on it
/// parses `&str` and yields nothing. Comments are stripped before the brackets
/// are searched, and the closing `]` is found outside string literals.
fn parse_runner_roster(source: &str, consts: &[&str]) -> Option<Vec<String>> {
    // Anchor on the comment-stripped source, so an example declaration in a
    // doc comment above the real one cannot be parsed as the roster.
    let stripped = strip_line_comments(source);
    let start = stripped.find("const MANAGED_REPO_EXCLUDES")?;
    let eq = stripped[start..].find('=')? + start;
    let decl = &stripped[eq..];
    let open = decl.find('[')?;

    // Split on commas outside string literals, stopping at the first `]`
    // outside one.
    let mut items = Vec::new();
    let mut cur = String::new();
    let mut in_str = false;
    let mut close = None;
    for (i, c) in decl[open + 1..].char_indices() {
        match c {
            '"' => {
                in_str = !in_str;
                cur.push(c);
            }
            ',' if !in_str => items.push(std::mem::take(&mut cur)),
            ']' if !in_str => {
                close = Some(open + 1 + i);
                break;
            }
            _ => cur.push(c),
        }
    }
    let close = close?;
    items.push(cur);
    // The array must be the whole initializer: `];` right after it.
    if !decl[close + 1..].trim_start().starts_with(';') {
        return None;
    }

    let mut entries = Vec::new();
    for item in items.iter().map(|i| i.trim()).filter(|i| !i.is_empty()) {
        if let Some(lit) = item.strip_prefix('"').and_then(|r| r.strip_suffix('"')) {
            if lit.contains('"') || lit.contains('\\') {
                return None;
            }
            entries.push(lit.to_string());
            continue;
        }
        let ident_ok = |n: &str| {
            !n.is_empty()
                && n.chars().all(|c| c.is_alphanumeric() || c == '_')
                && !n.starts_with(|c: char| c.is_ascii_digit())
        };
        let value = if let Some(name) = item.strip_prefix("crate::coord_mcp::") {
            if !ident_ok(name) {
                return None;
            }
            consts.iter().find_map(|src| lookup_str_const(src, name))?
        } else if ident_ok(item) {
            lookup_str_const(source, item)?
        } else {
            return None;
        };
        entries.push(value);
    }
    (!entries.is_empty()).then_some(entries)
}

/// The hard-coded roster above must still match the runner's own enumeration
/// **on `origin/main`**.
///
/// This is the control that is supposed to stop the roster rotting, and as #168
/// shipped it its answer depended on the READER'S BOX, because it read the
/// sibling checkout's WORKING TREE. Both halves of that were observed on
/// 2026-09-05, on the same day, against the same `origin/main`:
///
/// - on a box whose runner checkout was 337 commits behind, it PASSED against
///   a stale four-entry roster and certified a drift that had already
///   happened;
/// - on a box whose checkout was current, it FAILED — correctly — which is
///   what produced `ca98051`, the commit that reconciled the roster.
///
/// A control that answers from a local cache gives a confident wrong answer on
/// half the fleet, which is worse than an absent one. And CI, where a green is
/// load-bearing, was the half that never ran it at all: every CI run on `main`
/// between #168 and `ca98051` was GREEN while this check was skipping, which is
/// why `ca98051` had to describe a failure "on main" that no CI run ever saw.
///
/// In CI an unresolvable source is a HARD FAILURE, exactly as [`require_git`]
/// treats an unusable git: CI is where a green result is load-bearing, and
/// `ci.yml` is now what supplies the source, so nothing there can be missing
/// by accident. Everywhere else it is reported as UNKNOWN — never as a pass.
#[test]
fn roster_matches_the_runner_definition() {
    let Some(runner) = runner_roster_source() else {
        assert!(
            !is_ci(),
            "roster_matches_the_runner_definition: the runner's roster could \
             not be resolved, so drift against MANAGED_REPO_EXCLUDES was NOT \
             checked. In CI this is a failure, not a skip — `ci.yml` checks \
             qontinui-runner out and sets $QONTINUI_RUNNER_FLEET_RS, so an \
             unresolved source there means that step stopped working and this \
             control silently stopped running."
        );
        println!(
            "SKIP roster_matches_the_runner_definition: neither \
             $QONTINUI_RUNNER_FLEET_RS nor a sibling qontinui-runner checkout \
             with a resolvable origin/main. Drift is UNKNOWN, not absent. (A \
             sibling checkout's WORKING TREE is deliberately not a source — \
             reading one is what let a 337-commit-stale tree certify a roster \
             that had already drifted.)"
        );
        return;
    };

    let consts: Vec<&str> = runner.consts.as_deref().into_iter().collect();
    let Some(runner_roster) = parse_runner_roster(&runner.source, &consts) else {
        assert!(
            !is_ci(),
            "roster_matches_the_runner_definition: MANAGED_REPO_EXCLUDES could \
             not be parsed out of {} — it was reshaped, or an entry names a \
             const not found in fleet.rs or coord_mcp.rs \
             ($QONTINUI_RUNNER_COORD_MCP_RS). In CI that is a failure: the source was supplied and the parser could not read \
             it, so the control stopped running rather than passing.",
            runner.label
        );
        println!(
            "SKIP roster_matches_the_runner_definition: could not parse \
             MANAGED_REPO_EXCLUDES out of {} — it was probably reshaped. Drift \
             is UNKNOWN, not absent; re-check by hand.",
            runner.label
        );
        return;
    };

    let mut expected = runner_roster;
    let mut actual: Vec<String> = MACHINE_LOCAL_ARTIFACTS
        .iter()
        .map(|s| s.to_string())
        .collect();
    expected.sort();
    actual.sort();

    assert_eq!(
        actual, expected,
        "MACHINE_LOCAL_ARTIFACTS has drifted from qontinui-runner's \
         MANAGED_REPO_EXCLUDES, read from {}. Reconcile the roster here AND \
         make sure .gitignore covers every entry — an artifact the runner \
         writes but this repo does not ignore makes `git status --porcelain` \
         non-empty and blocks dev-start's `merge --ff-only origin/main`.",
        runner.label
    );

    println!(
        "roster_matches_the_runner_definition: {} entries verified against {}.",
        actual.len(),
        runner.label
    );
}

/// The cross-check is only as good as its parser, so the parser is pinned
/// against fixed inputs here rather than only against whatever the runner's
/// declaration happens to look like today.
///
/// The first case is the declaration's real shape. Anchoring on the first `[`
/// after the name parses the *type* `&[&str]` and silently yields nothing,
/// which is how this test first came up red against a correct roster.
#[test]
fn the_runner_roster_parser_reads_the_real_declaration() {
    let real = r#"
const MANAGED_REPO_EXCLUDES: &[&str] = &[
    ".mcp.json",
    "agent-worktrees/",
    ".agent-worktrees/",
    ".coord-mcp-status",
    // The breadcrumb's atomic-replace temp file (`coord_mcp::replace_breadcrumb`),
    // which a crash between its write and its rename would leave behind.
    ".coord-mcp-status.tmp-*",
    ".claude/worktrees/",
];
"#;
    assert_eq!(
        parse_runner_roster(real, &[]),
        Some(vec![
            ".mcp.json".to_string(),
            "agent-worktrees/".to_string(),
            ".agent-worktrees/".to_string(),
            ".coord-mcp-status".to_string(),
            ".coord-mcp-status.tmp-*".to_string(),
            ".claude/worktrees/".to_string(),
        ]),
        "the parser must read the declaration's actual shape, type sigil included"
    );

    // A reshaped or absent declaration is UNKNOWN, never an empty roster —
    // an empty parse compared against a correct list is a false mismatch, and
    // compared against an empty list is a vacuous pass.
    assert_eq!(parse_runner_roster("no such constant here", &[]), None);
    assert_eq!(
        parse_runner_roster("const MANAGED_REPO_EXCLUDES: &[&str] = &[];", &[]),
        None,
        "an empty array must read as unparseable, not as a roster of zero"
    );
}

/// The declaration's CURRENT shape (runner `a32edd4e4`): three entries are
/// paths to `coord_mcp` consts. They resolve through the supplied
/// `coord_mcp.rs`; without it, or with a const missing from it, the roster is
/// UNKNOWN — never a shorter list.
#[test]
fn the_runner_roster_parser_resolves_coord_mcp_const_paths() {
    let fleet = r#"
const MANAGED_REPO_EXCLUDES: &[&str] = &[
    crate::coord_mcp::MCP_JSON_FILE,
    "agent-worktrees/",
    ".agent-worktrees/",
    crate::coord_mcp::COORD_MCP_STATUS_FILE,
    // The breadcrumb's atomic-replace temp file (`coord_mcp::replace_breadcrumb`),
    // which a crash between its write and its rename would leave behind.
    crate::coord_mcp::COORD_MCP_STATUS_TMP_GLOB,
    ".claude/worktrees/",
];
"#;
    let coord_mcp = r#"
pub(crate) const COORD_MCP_STATUS_FILE: &str = ".coord-mcp-status";
pub(crate) const MCP_JSON_FILE: &str = ".mcp.json";
/// docs
pub(crate) const COORD_MCP_STATUS_TMP_GLOB: &str = ".coord-mcp-status.tmp-*";
"#;
    assert_eq!(
        parse_runner_roster(fleet, &[coord_mcp]),
        Some(vec![
            ".mcp.json".to_string(),
            "agent-worktrees/".to_string(),
            ".agent-worktrees/".to_string(),
            ".coord-mcp-status".to_string(),
            ".coord-mcp-status.tmp-*".to_string(),
            ".claude/worktrees/".to_string(),
        ]),
    );
    assert_eq!(
        parse_runner_roster(fleet, &[]),
        None,
        "an unresolvable const path must read as UNKNOWN, not drop the entry"
    );
    let missing_one = coord_mcp.replace("COORD_MCP_STATUS_TMP_GLOB", "SOMETHING_ELSE");
    assert_eq!(parse_runner_roster(fleet, &[missing_one.as_str()]), None);
    // A `]` inside a comment inside the array must not end it early (review
    // finding A1): that read a SHORTER roster instead of `None`.
    let commented = r#"
const MANAGED_REPO_EXCLUDES: &[&str] = &[
    crate::coord_mcp::MCP_JSON_FILE, // see [`B`] and a, comma
    "agent-worktrees/",
];
"#;
    assert_eq!(
        parse_runner_roster(commented, &[coord_mcp]),
        Some(vec![
            ".mcp.json".to_string(),
            "agent-worktrees/".to_string()
        ]),
    );
    let unclosed = "const MANAGED_REPO_EXCLUDES: &[&str] = &[\"a\", \"b\"] .iter();";
    assert_eq!(parse_runner_roster(unclosed, &[]), None);
    // A commented-out older declaration must not answer (A2).
    let stale = format!("// old: const MCP_JSON_FILE: &str = \".old.json\";\n{coord_mcp}");
    assert_eq!(
        lookup_str_const(&stale, "MCP_JSON_FILE"),
        Some(".mcp.json".to_string())
    );
    // A same-named const in fleet.rs must not shadow the coord_mcp one (A3).
    let shadow = format!("const MCP_JSON_FILE: &str = \"local\";\n{fleet}");
    assert_eq!(
        parse_runner_roster(&shadow, &[coord_mcp]).map(|r| r[0].clone()),
        Some(".mcp.json".to_string())
    );
    // An example declaration in a doc comment must not become the roster.
    let doc_example = format!("/// const MANAGED_REPO_EXCLUDES: &[&str] = &[\"x\"];\n{fleet}");
    assert_eq!(
        parse_runner_roster(&doc_example, &[coord_mcp]).map(|r| r.len()),
        Some(6)
    );
    // An unexpected module path is UNKNOWN.
    let other = fleet.replace(
        "crate::coord_mcp::MCP_JSON_FILE",
        "crate::other::MCP_JSON_FILE",
    );
    assert_eq!(parse_runner_roster(&other, &[coord_mcp]), None);
    // A prefix-sharing name must not satisfy the lookup.
    assert_eq!(
        lookup_str_const("const XMCP_JSON_FILE: &str = \"nope\";", "MCP_JSON_FILE"),
        None
    );
}

/// Guard against the roster being emptied into vacuity. Both roster tests
/// iterate the list, so a zero-length list would make them pass having checked
/// nothing.
#[test]
fn the_roster_is_not_empty() {
    assert!(
        !MACHINE_LOCAL_ARTIFACTS.is_empty(),
        "MACHINE_LOCAL_ARTIFACTS is empty, which makes every roster test \
         vacuous — they iterate it."
    );
    assert!(
        repo_root().join(".gitignore").is_file(),
        ".gitignore is missing from the repo root; the roster cannot be promoted."
    );
}
