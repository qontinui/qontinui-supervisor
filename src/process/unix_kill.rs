//! Cross-platform (Unix) process-kill primitives mirroring the Windows
//! helpers in [`crate::process::windows`].
//!
//! The supervisor's kill machinery (`kill_by_pid`, `kill_by_port`,
//! `kill_by_pid_tree`, `find_pid_on_port`) was historically Windows-only —
//! every call site was gated behind `#[cfg(target_os = "windows")]` and the
//! non-Windows branch was a no-op `let _ = pid;`. On macOS/Linux that meant
//! the **reaper removed a temp runner's registry record while its OS process
//! stayed alive** (orphan leak D7): `POST /runners/<id>/stop` then 404'd
//! ("Runner not found") while the runner kept serving its port.
//!
//! This module provides the missing Unix primitives so the reaper, stop
//! path, and first-healthy watchdog terminate the owned process *as* (or
//! before) the record is dropped, and so a reconcile sweep can kill an
//! already-orphaned `test-*` process whose record is already gone.
//!
//! Killing strategy:
//! - PID lookup on a port uses `lsof -t -i :<port> -sTCP:LISTEN` (present on
//!   stock macOS and most Linux distros). If `lsof` is missing the helper
//!   returns `Err` — never a panic, and deliberately never `Ok(None)`: a probe
//!   that could not RUN leaves the port's state UNKNOWN, and reporting that as
//!   "nothing is listening" is what makes a caller conclude there is nothing to
//!   kill. Callers record it as a non-run rung and fall back to the port-free
//!   confirmation loop.
//! - The kill itself uses `libc::kill` with `SIGTERM` first, then escalates
//!   to `SIGKILL` if the PID is still alive after a short grace window.
//! - Tree-kill targets the process *group* (`kill(-pgid, ...)`); runners are
//!   spawned as the leader of their own process group
//!   ([`lead_own_process_group`], called at the runner spawn site in
//!   `manager::start_exe_mode_for_runner`), so killing the group reaps child
//!   panes/helpers that would otherwise keep the port held. Before plan
//!   `2026-11-04-linux-dev-supervisor-dies-with-its-launcher-and-orphans-its-temp-runners`
//!   Phase 1 the spawn site set a group on Windows only, so `kill(-pid, …)`
//!   here addressed no group at all.

#![cfg(not(target_os = "windows"))]

use std::process::Stdio;
use std::time::Duration;

use tokio::process::Command;
use tracing::{debug, info};

/// Poll interval while waiting for a SIGTERM'd process to exit before we
/// escalate to SIGKILL.
pub(crate) const TERM_POLL_MS: u64 = 100;
/// Total grace given to SIGTERM before escalating to SIGKILL.
pub(crate) const TERM_GRACE_MS: u64 = 1500;

/// Make the process `cmd` spawns the leader of a new process group whose id
/// is its own pid — what [`kill_by_pid_tree`]'s `kill(-pid, …)` addresses.
///
/// Called at the runner spawn site. Consequence, intended: a signal sent to the
/// SUPERVISOR's group (a terminal Ctrl-C on a foreground supervisor) no longer
/// reaches its runners; the supervisor's shutdown sweep owns stopping its temp
/// runners, and user-owned runners are not the terminal's to stop.
///
/// Known limit: a terminal HANG-UP (SIGHUP) of a hand-run foreground
/// supervisor kills the supervisor on SIGHUP's default action, without the
/// sweep, and no longer reaches its runners either; its temp runners then wait
/// for the next supervisor's ledger-gated reconcile (~30 s after it starts).
/// `supervisor-verbs.sh start` (a service unit, or `setsid nohup`) has no
/// controlling terminal, so it never gets a SIGHUP.
pub fn lead_own_process_group(cmd: &mut Command) {
    cmd.process_group(0);
}

/// Return true if `pid` refers to a live process. Uses `kill(pid, 0)` which
/// performs the permission/existence check without sending a signal — which is
/// why it, with [`group_alive`], stays outside the unit-test kill guard
/// (`process::test_kill_guard`): signal 0 delivers nothing.
pub(crate) fn pid_alive(pid: u32) -> bool {
    // SAFETY: `kill` with signal 0 only probes for existence/permission and
    // never delivers a signal. `pid` is a plain integer; no memory is touched.
    let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
    if rc == 0 {
        return true;
    }
    // errno == EPERM means the process exists but we can't signal it — still
    // "alive" for our purposes. ESRCH means no such process.
    std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// Return true if any process is left in the process group `pgid`
/// (`kill(-pgid, 0)`; EPERM counts as alive). A group can outlive its leader.
/// Outside the unit-test kill guard for the same reason as [`pid_alive`]:
/// signal 0 delivers nothing.
pub(crate) fn group_alive(pgid: u32) -> bool {
    // SAFETY: signal 0 only probes; a negative pid names the group. Scalars only.
    let rc = unsafe { libc::kill(-(pgid as libc::pid_t), 0) };
    rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// Send `signal` to every process in the group `pgid`. Returns whether any
/// process received it (EPERM counts).
pub(crate) fn kill_group(pgid: u32, signal: libc::c_int) -> bool {
    raw_kill_group(pgid, signal)
}

/// Send `signal` to `pid`. Returns true if the signal was delivered (or the
/// process exists but we lacked permission), false if there is no such
/// process.
///
/// In a unit-test build it first asserts that `pid` descends from the test
/// process (`process::test_kill_guard`), and panics before signalling when it
/// does not: a unit test never signals a process it did not spawn.
fn raw_kill(pid: u32, signal: libc::c_int) -> bool {
    #[cfg(test)]
    crate::process::test_kill_guard::assert_may_signal_pid(pid);
    // SAFETY: `kill` is async-signal-safe and takes only scalar arguments.
    let rc = unsafe { libc::kill(pid as libc::pid_t, signal) };
    rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// Send `signal` to the entire process group led by `pgid` (negative-pid
/// form of `kill`).
///
/// In a unit-test build it first asserts that every live member of the group
/// descends from the test process (`process::test_kill_guard`), and panics
/// before signalling when one does not.
fn raw_kill_group(pgid: u32, signal: libc::c_int) -> bool {
    #[cfg(test)]
    crate::process::test_kill_guard::assert_may_signal_group(pgid);
    // SAFETY: negative pid targets the process group; scalar args only.
    let rc = unsafe { libc::kill(-(pgid as libc::pid_t), signal) };
    rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// Kill a single process by PID: SIGTERM, wait up to [`TERM_GRACE_MS`], then
/// SIGKILL if it is still alive. Returns true if we delivered a signal to a
/// process that existed; false if the PID was already gone.
pub async fn kill_by_pid(pid: u32) -> anyhow::Result<bool> {
    if !pid_alive(pid) {
        debug!("kill_by_pid: PID {} already gone", pid);
        return Ok(false);
    }

    raw_kill(pid, libc::SIGTERM);

    let deadline = std::time::Instant::now() + Duration::from_millis(TERM_GRACE_MS);
    while std::time::Instant::now() < deadline {
        if !pid_alive(pid) {
            info!("kill_by_pid: PID {} exited after SIGTERM", pid);
            return Ok(true);
        }
        tokio::time::sleep(Duration::from_millis(TERM_POLL_MS)).await;
    }

    // Still alive — escalate.
    raw_kill(pid, libc::SIGKILL);
    info!("kill_by_pid: SIGKILL'd PID {} after grace window", pid);
    Ok(true)
}

/// Kill a PID **and its entire process group** (mirrors Windows
/// `kill_by_pid_tree`'s `/F /T`). Runners are launched in their own process
/// group, so the group id equals the runner's PID; signalling the group
/// reaps child panes/helpers that keep the port held. Falls back to a plain
/// per-PID kill if the group signal finds nothing.
pub async fn kill_by_pid_tree(pid: u32) -> anyhow::Result<bool> {
    let group_hit = raw_kill_group(pid, libc::SIGTERM);

    let deadline = std::time::Instant::now() + Duration::from_millis(TERM_GRACE_MS);
    while std::time::Instant::now() < deadline {
        if !pid_alive(pid) {
            info!(
                "kill_by_pid_tree: process group {} exited after SIGTERM",
                pid
            );
            return Ok(true);
        }
        tokio::time::sleep(Duration::from_millis(TERM_POLL_MS)).await;
    }

    // Escalate to SIGKILL on the group, then the bare PID as a backstop.
    raw_kill_group(pid, libc::SIGKILL);
    let pid_hit = raw_kill(pid, libc::SIGKILL);
    info!(
        "kill_by_pid_tree: SIGKILL'd process group {} after grace window",
        pid
    );
    Ok(group_hit || pid_hit)
}

/// Return every distinct PID found LISTENING on `port` via `lsof`.
///
/// Three-state on purpose, mirroring the Windows `netstat` probe:
/// `Ok(vec![])` means **the probe ran and the port is idle**; `Err` means the
/// probe could NOT run (`lsof` absent or unable to execute) and the port's
/// state is therefore UNKNOWN. Collapsing the second into the first is how a
/// probe that never ran comes to read as "nothing is listening" — and then as
/// "nothing to kill".
pub(crate) async fn find_pids_on_port(port: u16) -> anyhow::Result<Vec<u32>> {
    let output = Command::new("lsof")
        .args([
            "-t",                       // terse: PIDs only, one per line
            "-nP",                      // no DNS / port-name resolution (faster)
            &format!("-iTCP:{}", port), // TCP on this port
            "-sTCP:LISTEN",             // only listeners
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .await
        .map_err(|e| {
            debug!(
                "find_pids_on_port: lsof unavailable for port {}: {}",
                port, e
            );
            anyhow::anyhow!("lsof could not be run for port {}: {}", port, e)
        })?;

    // `lsof -t` exits 1 when it simply matched nothing — that is a RAN probe
    // reporting an idle port, not a failure. Any other non-zero status means
    // lsof itself failed and the answer is unknown.
    let code = output.status.code();
    if !output.status.success() && code != Some(1) {
        anyhow::bail!("lsof exited with {:?} probing port {}", code, port);
    }

    let our_pid = std::process::id();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut pids = Vec::new();
    for line in stdout.lines() {
        if let Ok(pid) = line.trim().parse::<u32>() {
            if pid > 0 && pid != our_pid && !pids.contains(&pid) {
                pids.push(pid);
            }
        }
    }
    Ok(pids)
}

/// Kill every process listening on `port` with a plain per-PID
/// [`kill_by_pid`] — NEVER a process-group or tree kill. Used by a handoff
/// stop, where the group would include holder processes the handoff exists to
/// keep. Same `Err` contract as [`kill_by_port`].
pub async fn kill_listeners_by_port(port: u16) -> anyhow::Result<bool> {
    let mut killed_any = false;
    for pid in find_pids_on_port(port).await? {
        info!(
            "kill_listeners_by_port: killing listener PID {} on port {} (no group kill)",
            pid, port
        );
        if kill_by_pid(pid).await.unwrap_or(false) {
            killed_any = true;
        }
    }
    Ok(killed_any)
}

/// Kill every process listening on a specific port. Returns true if at least
/// one kill landed. Propagates the probe failure as `Err` so a caller that
/// records what it actually did can distinguish "the port was idle" from
/// "we could not find out" (`stop_ledger`).
pub async fn kill_by_port(port: u16) -> anyhow::Result<bool> {
    let mut killed_any = false;
    for pid in find_pids_on_port(port).await? {
        info!("kill_by_port: killing PID {} on port {}", pid, port);
        // Tree-kill so the runner's children release the port too.
        if kill_by_pid_tree(pid).await.unwrap_or(false) {
            killed_any = true;
        }
    }
    Ok(killed_any)
}
