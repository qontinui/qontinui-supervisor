//! Durable record of the temp-runner processes **this supervisor lineage
//! actually spawned**, and the pure decision the reconcile sweep makes from it.
//!
//! # Why this exists
//!
//! [`crate::process::manager::reconcile_orphaned_temp_runners`] is the safety
//! net for the D7 orphan leak: it frees a temp-runner port whose registry
//! record was dropped without a kill. Its ownership test was *"listening on
//! 9877-9899, **not in my registry**, and a `qontinui-runner` image"* — three
//! conditions a **hand-launched** runner satisfies by construction. So the
//! sweep reaped runners it had never owned, silently, on a five-minute timer.
//!
//! That cost a day of misdiagnosis on 2026-08-19 (plan
//! `2026-08-19-session-info-dropdown-mount-gaps-remediation`, D3): a runner
//! being driven through the UI Bridge died three times in ten minutes with no
//! panic, no shutdown log and no Windows error event, and the investigation
//! went looking for a webview teardown bug that did not exist.
//!
//! "Not in my registry" is the wrong question. The right one is **"did I spawn
//! it?"**, and answering that across a supervisor restart needs a record that
//! outlives the process — hence a file rather than an in-memory set. The
//! safety net keeps working: a temp runner this supervisor spawned is in the
//! ledger whether or not its registry record survived, which is exactly the
//! D7 case. What stops working is reaping strangers.
//!
//! # Fail-closed, in the direction of NOT killing
//!
//! Every uncertainty here resolves to [`SweepVerdict::LeaveUnowned`]. An
//! unreadable ledger, a missing record, a PID that does not match the recorded
//! one, a start time that says the PID was recycled, or a start time missing on
//! either side all mean *leave it alone and say why*. The cost of a false
//! negative is a leaked port, which each sweep names again and which stays
//! until someone stops the runner when its row has no start time; the cost of a
//! false positive is killing someone else's live work with no log line naming
//! the victim. Those are not symmetric.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// One temp runner this supervisor spawned.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpawnRecord {
    pub pid: u32,
    pub port: u16,
    /// The OS-reported process start time, in seconds. `None` when sysinfo
    /// could not resolve the process at record time (a spawn that died
    /// instantly, or a platform that declines to answer) — recorded as absent
    /// rather than as zero, because zero would silently match a later
    /// recycled PID whose start time also failed to resolve.
    pub start_time_secs: Option<u64>,
    /// When the supervisor wrote this row. Diagnostic only; never a predicate.
    pub recorded_at_secs: u64,
}

/// What the sweep should do with one listener it found on a temp port.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SweepVerdict {
    /// This supervisor spawned it and it is genuinely orphaned — free the port.
    Kill { reason: String },
    /// Not ours, or not provably ours. Leave it running and report why.
    LeaveUnowned { reason: String },
}

impl SweepVerdict {
    pub fn is_kill(&self) -> bool {
        matches!(self, SweepVerdict::Kill { .. })
    }

    pub fn reason(&self) -> &str {
        match self {
            SweepVerdict::Kill { reason } | SweepVerdict::LeaveUnowned { reason } => reason,
        }
    }
}

/// The whole decision, as a pure function of what was observed and what was
/// recorded — so every branch is unit-testable with no process, no port and no
/// filesystem.
///
/// `observed_start_secs` is the live process's start time, `None` when it could
/// not be read. A `None` on **either** side means the PID-reuse check cannot be
/// made, and the listener is left alone. The `(port, pid)` match does not make
/// up for it: once the number has been used again, `(port, pid)` names another
/// process, so killing on it would widen the kill set to a stranger. The
/// runner's own reclaim (`process_capture/orphan_state.rs`) refuses in the same
/// case.
pub fn classify_listener(
    pid: u32,
    port: u16,
    observed_start_secs: Option<u64>,
    records: &[SpawnRecord],
) -> SweepVerdict {
    let Some(record) = records.iter().find(|r| r.port == port) else {
        return SweepVerdict::LeaveUnowned {
            reason: format!(
                "no spawn record for port {port} — this supervisor lineage never spawned a \
                 temp runner here (a hand-launched runner looks exactly like this)"
            ),
        };
    };

    if record.pid != pid {
        return SweepVerdict::LeaveUnowned {
            reason: format!(
                "port {port} was spawned by PID {} but the live listener is PID {pid} — \
                 something this supervisor did not spawn is holding the port",
                record.pid
            ),
        };
    }

    let (recorded, observed) = match (record.start_time_secs, observed_start_secs) {
        (Some(recorded), Some(observed)) => (recorded, observed),
        (recorded, observed) => {
            let missing = match (recorded, observed) {
                (None, None) => "neither the spawn record nor the live process has a start time",
                (None, _) => "the spawn record has no start time",
                _ => "the live process's start time could not be read",
            };
            return SweepVerdict::LeaveUnowned {
                reason: format!(
                    "PID {pid} on port {port} matches a spawn record, but {missing} — whether \
                     the PID has been recycled cannot be told, so it is left alone"
                ),
            };
        }
    };
    if recorded != observed {
        return SweepVerdict::LeaveUnowned {
            reason: format!(
                "PID {pid} on port {port} started at {observed}, but the runner this \
                 supervisor spawned there started at {recorded} — the PID has been \
                 recycled and this is a different process"
            ),
        };
    }

    SweepVerdict::Kill {
        reason: format!(
            "PID {pid} on port {port} is a temp runner this supervisor spawned \
             (recorded at {}) whose registry record is gone",
            record.recorded_at_secs
        ),
    }
}

/// The OS-reported start time of a live process, in seconds. `None` when the
/// process is gone or sysinfo declines to answer. Opens and
/// reads only this process, though sysinfo still lists the table to find it.
pub fn process_start_time_secs(pid: u32) -> Option<u64> {
    use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};
    let pid = Pid::from_u32(pid);
    let mut system = System::new();
    system.refresh_processes_specifics(
        ProcessesToUpdate::Some(&[pid]),
        true,
        ProcessRefreshKind::new(),
    );
    system
        .process(pid)
        .and_then(|p| known_start_time(p.start_time()))
}

/// sysinfo answers 0 for a process it may not open (Windows). That is no start
/// time: two of them would compare equal.
fn known_start_time(secs: u64) -> Option<u64> {
    (secs != 0).then_some(secs)
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Where the ledger lives: under `dirs`' data-local dir, the state's
/// `config.ambient_user_dirs` ([`crate::config::AmbientUserDirs`]), so a unit
/// test's spawn records into its tempdir and never into the box's ledger.
/// `None` when no per-user data directory resolves — in which case ownership
/// is UNKNOWN for every listener and the sweep leaves them all alone, which is
/// the correct fail-closed direction.
pub fn ledger_path(dirs: &crate::config::AmbientUserDirs) -> Option<PathBuf> {
    dirs.data_local_dir().map(|d| {
        d.join("com.qontinui.supervisor")
            .join("spawned-temp-runners.json")
    })
}

/// Read the ledger. An absent or unreadable file is an empty ledger — which,
/// via [`classify_listener`], means "own nothing, kill nothing".
pub fn load(dirs: &crate::config::AmbientUserDirs) -> Vec<SpawnRecord> {
    let Some(path) = ledger_path(dirs) else {
        return Vec::new();
    };
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return Vec::new();
    };
    serde_json::from_str(&raw).unwrap_or_else(|e| {
        tracing::warn!(
            "temp-runner ledger at {} is unreadable ({}); treating it as empty, so the \
             reconcile sweep will kill nothing this pass",
            path.display(),
            e
        );
        Vec::new()
    })
}

fn store(dirs: &crate::config::AmbientUserDirs, records: &[SpawnRecord]) {
    let Some(path) = ledger_path(dirs) else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    match serde_json::to_string_pretty(records) {
        Ok(json) => {
            if let Err(e) = std::fs::write(&path, json) {
                tracing::warn!(
                    "could not write the temp-runner ledger at {}: {} — the reconcile sweep \
                     will not recognise this spawn as ours",
                    path.display(),
                    e
                );
            }
        }
        Err(e) => tracing::warn!("could not serialize the temp-runner ledger: {}", e),
    }
}

/// Pure upsert: one record per port, newest wins. Extracted so the
/// replace-don't-append rule is testable without touching a file.
pub fn upsert(records: &mut Vec<SpawnRecord>, record: SpawnRecord) {
    records.retain(|r| r.port != record.port);
    records.push(record);
}

/// How often [`record_spawn`] reads the start time, and the pause between two
/// reads. The pauses add up to a tenth of a second at most, on the one spawn
/// path, and only while no read answers.
const START_TIME_READS: usize = 5;
const START_TIME_READ_GAP: std::time::Duration = std::time::Duration::from_millis(25);

/// `read` until it answers, at most [`START_TIME_READS`] times.
fn read_with_retry(mut read: impl FnMut() -> Option<u64>) -> Option<u64> {
    for attempt in 0..START_TIME_READS {
        if attempt > 0 {
            std::thread::sleep(START_TIME_READ_GAP);
        }
        if let Some(secs) = read() {
            return Some(secs);
        }
    }
    None
}

/// Record that this supervisor spawned a temp runner. Called at the one spawn
/// site, for temp runners only — a named or primary runner is outside the
/// swept port range and has no business in this file.
///
/// A row without a start time can never authorize a kill, so the read is tried
/// again for a moment before the row is written without one. The caller still
/// holds the child, so its number cannot pass to another process meanwhile.
pub fn record_spawn(dirs: &crate::config::AmbientUserDirs, pid: u32, port: u16) {
    let start_time_secs = read_with_retry(|| process_start_time_secs(pid));
    if start_time_secs.is_none() {
        tracing::warn!(
            "no start time could be read for the temp runner spawned as PID {} on port {}; \
             if its registry record is lost, the reconcile sweep will leave it running",
            pid,
            port
        );
    }
    let record = SpawnRecord {
        pid,
        port,
        start_time_secs,
        recorded_at_secs: now_secs(),
    };
    let mut records = load(dirs);
    upsert(&mut records, record);
    store(dirs, &records);
}

/// Drop the record for a port once its process is confirmed gone. Best-effort:
/// a stale row is harmless because [`classify_listener`] re-checks the live
/// PID and start time before killing anything.
pub fn forget_port(dirs: &crate::config::AmbientUserDirs, port: u16) {
    let mut records = load(dirs);
    let before = records.len();
    records.retain(|r| r.port != port);
    if records.len() != before {
        store(dirs, &records);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(pid: u32, port: u16, start: Option<u64>) -> SpawnRecord {
        SpawnRecord {
            pid,
            port,
            start_time_secs: start,
            recorded_at_secs: 1_700_000_000,
        }
    }

    #[test]
    fn a_hand_launched_runner_is_never_killed() {
        // The 2026-08-19 incident, as a test: a runner nobody spawned through
        // the supervisor is listening on a temp port. The old predicate killed
        // it. The new one must not.
        let v = classify_listener(4242, 9899, Some(500), &[]);
        assert!(!v.is_kill(), "an unrecorded listener must survive: {v:?}");
        assert!(v.reason().contains("no spawn record for port 9899"));
        assert!(
            v.reason().contains("hand-launched"),
            "the reason must name the case an operator will actually hit: {}",
            v.reason()
        );
    }

    #[test]
    fn a_spawned_runner_whose_record_is_gone_is_killed() {
        // This is the D7 orphan the sweep exists for, and it must keep working.
        let v = classify_listener(4242, 9899, Some(500), &[rec(4242, 9899, Some(500))]);
        assert!(v.is_kill(), "{v:?}");
        assert!(v.reason().contains("registry record is gone"));
    }

    #[test]
    fn a_different_pid_on_a_recorded_port_is_left_alone() {
        let v = classify_listener(7777, 9899, Some(500), &[rec(4242, 9899, Some(500))]);
        assert!(!v.is_kill(), "{v:?}");
        assert!(v.reason().contains("spawned by PID 4242"));
        assert!(v.reason().contains("PID 7777"));
    }

    #[test]
    fn a_recycled_pid_is_left_alone_and_says_so() {
        let v = classify_listener(4242, 9899, Some(900), &[rec(4242, 9899, Some(500))]);
        assert!(!v.is_kill(), "{v:?}");
        assert!(v.reason().contains("recycled"));
        assert!(v.reason().contains("900"));
        assert!(v.reason().contains("500"));
    }

    #[test]
    fn an_unknown_start_time_on_either_side_leaves_the_listener_alone() {
        // Without both start times nobody can tell this process from a later
        // one that was given the same number, so nothing is stopped.
        for (observed, recorded, names) in [
            (None, Some(500), "live process's start time"),
            (Some(500), None, "spawn record has no start time"),
            (None, None, "neither"),
        ] {
            let v = classify_listener(4242, 9899, observed, &[rec(4242, 9899, recorded)]);
            assert!(!v.is_kill(), "{observed:?}/{recorded:?}: {v:?}");
            assert!(v.reason().contains(names), "{}", v.reason());
            assert!(v.reason().contains("cannot be told"), "{}", v.reason());
        }
    }

    #[test]
    fn a_start_time_of_zero_is_no_start_time() {
        assert_eq!(known_start_time(0), None);
        assert_eq!(known_start_time(500), Some(500));
    }

    #[test]
    fn the_start_time_is_read_again_until_it_answers() {
        let mut reads = 0;
        let got = read_with_retry(|| {
            reads += 1;
            (reads == 3).then_some(500)
        });
        assert_eq!((got, reads), (Some(500), 3));

        let mut reads = 0;
        let got = read_with_retry(|| {
            reads += 1;
            None
        });
        assert_eq!((got, reads), (None, START_TIME_READS));
    }

    #[test]
    fn an_unknown_start_time_never_widens_the_kill_set_to_an_unrecorded_pid() {
        assert!(!classify_listener(9999, 9899, None, &[rec(4242, 9899, None)]).is_kill());
    }

    #[test]
    fn a_record_for_another_port_does_not_authorize_this_one() {
        let v = classify_listener(4242, 9899, Some(500), &[rec(4242, 9877, Some(500))]);
        assert!(!v.is_kill(), "{v:?}");
        assert!(v.reason().contains("no spawn record for port 9899"));
    }

    #[test]
    fn upsert_keeps_one_row_per_port_newest_wins() {
        let mut records = vec![rec(1, 9877, Some(10)), rec(2, 9878, Some(20))];
        upsert(&mut records, rec(3, 9877, Some(30)));
        assert_eq!(records.len(), 3 - 1);
        let row = records.iter().find(|r| r.port == 9877).unwrap();
        assert_eq!(row.pid, 3);
        assert_eq!(row.start_time_secs, Some(30));
        // The unrelated port survives untouched.
        assert_eq!(records.iter().find(|r| r.port == 9878).unwrap().pid, 2);
    }

    /// A spawn is recorded into, and forgotten from, the ledger under the dirs
    /// it was given; with no dirs nothing is written and nothing is owned.
    #[test]
    fn the_ledger_lives_under_the_dirs_it_is_given() {
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let dirs = crate::config::AmbientUserDirs::At(tmp.path().to_path_buf());
        let path = ledger_path(&dirs).expect("At has a data-local dir");
        assert!(path.starts_with(tmp.path()), "{path:?}");

        let own = std::process::id();
        record_spawn(&dirs, own, 27_999);
        let records = load(&dirs);
        assert_eq!(records.len(), 1, "{records:?}");
        assert_eq!((records[0].pid, records[0].port), (own, 27_999));
        // A row without it can never authorize a kill.
        assert!(records[0].start_time_secs.is_some(), "{records:?}");
        assert_eq!(records[0].start_time_secs, process_start_time_secs(own));
        assert!(path.is_file(), "the row is written at {path:?}");

        forget_port(&dirs, 27_999);
        assert!(load(&dirs).is_empty());

        let none = crate::config::AmbientUserDirs::Ignore;
        assert_eq!(ledger_path(&none), None);
        record_spawn(&none, own, 27_999);
        assert!(
            load(&none).is_empty(),
            "no dirs: nothing recorded, nothing owned"
        );
    }

    #[test]
    fn a_record_round_trips_through_json() {
        // The ledger outlives the process, so its shape is a wire contract.
        let record = rec(4242, 9899, Some(500));
        let json = serde_json::to_string(&record).unwrap();
        let back: SpawnRecord = serde_json::from_str(&json).unwrap();
        assert_eq!(back, record);
    }
}
