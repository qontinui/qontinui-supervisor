use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use tracing::{info, warn};

use crate::config::{RunnerConfig, SupervisorConfig};

#[derive(Serialize, Deserialize, Default)]
pub struct PersistentSettings {
    pub ai_provider: Option<String>,
    pub ai_model: Option<String>,
    pub auto_debug_enabled: Option<bool>,
    /// Multi-runner configurations. Empty means use default single primary runner.
    #[serde(default)]
    pub runners: Vec<RunnerConfig>,
}

/// Basename a legacy flat settings file is migrate-claimed by. The flat
/// `dev_logs_dir/supervisor-settings.json` historically belonged to the
/// DEFAULT live instance, whose `--project-dir` basename (the runner npm dir)
/// is `qontinui-runner`. ONLY an instance with this basename inherits the
/// legacy registry; every other instance (worktree / isolated test) starts
/// with a fresh empty registry. Inheriting it on a non-default instance is
/// exactly the cross-instance registry bleed this module fixes.
const DEFAULT_INSTANCE_BASENAME: &str = "qontinui-runner";

/// Derive the per-instance key used to namespace this supervisor instance's
/// mutable state under `dev_logs_dir/instances/<key>/`.
///
/// Shape: `<project-dir-basename>-<8-hex-of-canonical-abs-project-dir>`.
/// The basename (the runner npm dir name — `qontinui-runner`,
/// `qontinui-runner-wt-e2e`, …) is for human readability; the 8-hex hash of
/// the **canonicalized absolute project_dir** is for collision-proofing so two
/// same-named project dirs under different parents never share a key.
///
/// Canonicalization is best-effort: if `canonicalize()` fails (path doesn't
/// exist yet, permission error, …) we hash the raw absolute path string
/// instead. This NEVER panics.
pub fn instance_key(config: &SupervisorConfig) -> String {
    let project_dir = &config.project_dir;

    // The instance is keyed off the runner npm dir (parent of src-tauri), so a
    // `--project-dir .../qontinui-runner/src-tauri` yields the basename
    // `qontinui-runner`. Fall back to the project_dir basename, then to a
    // literal "instance", so the key is always well-formed.
    let basename = project_dir
        .parent()
        .and_then(|p| p.file_name())
        .or_else(|| project_dir.file_name())
        .map(|s| s.to_string_lossy().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "instance".to_string());

    // Hash the canonicalized absolute path. Best-effort canonicalize; on
    // failure hash the raw absolute-ish path string. The hash MUST be stable
    // for the same path across runs, so we hash the string form (not OS inode).
    let canonical = std::fs::canonicalize(project_dir).unwrap_or_else(|_| project_dir.clone());
    let canonical = strip_verbatim_prefix(canonical);
    let mut hasher = Sha256::new();
    hasher.update(canonical.to_string_lossy().as_bytes());
    let digest = hasher.finalize();
    let short_hash = hex::encode(&digest[..4]); // 8 hex chars

    format!("{basename}-{short_hash}")
}

/// Strip Windows' `\\?\` verbatim prefix so the hashed path string matches the
/// plain absolute form a human (or another code path) would compute. Mirrors
/// `config::strip_verbatim_prefix`; kept local so settings has no cross-module
/// coupling for a one-liner. No-op on non-Windows.
#[cfg(windows)]
fn strip_verbatim_prefix(path: PathBuf) -> PathBuf {
    const VERBATIM: &str = r"\\?\";
    const VERBATIM_UNC: &str = r"\\?\UNC\";
    match path.to_str() {
        Some(s) if s.starts_with(VERBATIM_UNC) => path,
        Some(s) => match s.strip_prefix(VERBATIM) {
            Some(stripped) => PathBuf::from(stripped),
            None => path,
        },
        None => path,
    }
}

#[cfg(not(windows))]
#[inline]
fn strip_verbatim_prefix(path: PathBuf) -> PathBuf {
    path
}

/// Directory holding this instance's mutable state, namespaced per instance:
/// `dev_logs_dir/instances/<instance-key>/`. Logs stay shared in
/// `dev_logs_dir/` (intentional — operator-friendly); only instance STATE
/// (the runner registry + AI config) moves here.
pub fn instance_state_dir(config: &SupervisorConfig) -> PathBuf {
    config
        .dev_logs_dir
        .join("instances")
        .join(instance_key(config))
}

/// Per-instance supervisor settings path:
/// `dev_logs_dir/instances/<instance-key>/supervisor-settings.json`.
///
/// This is **per supervisor instance**, not flat under `dev_logs_dir`. Two
/// supervisors managing different project dirs (e.g. the live
/// `qontinui-runner` and an isolated `qontinui-runner-wt-e2e`) compute the same
/// grandparent `dev_logs_dir` but DIFFERENT instance keys, so their runner
/// registries no longer bleed into each other (the 2026-06-05 E2E leak).
///
/// As a best-effort side effect this:
///  1. creates the instance state dir, and
///  2. one-shot migrates the legacy flat `dev_logs_dir/supervisor-settings.json`
///     INTO this instance's path — but ONLY when this instance is the historical
///     default (`qontinui-runner` basename), so the live registry follows the
///     live instance and every other instance starts fresh+empty. See
///     [`migrate_legacy_settings`].
///
/// Both side effects are idempotent and never fail the caller; on any IO error
/// they log a warning and fall through to returning the per-instance path.
pub fn settings_path(config: &SupervisorConfig) -> PathBuf {
    let dir = instance_state_dir(config);
    let path = dir.join("supervisor-settings.json");

    // Best-effort: ensure the dir exists so the first save() succeeds.
    if let Err(e) = std::fs::create_dir_all(&dir) {
        warn!(
            "settings: could not create instance state dir {:?}: {e}",
            dir
        );
    }

    // Best-effort one-shot legacy migration. No-op once the per-instance file
    // exists, or when this instance is not the default.
    migrate_legacy_settings(config, &path);

    path
}

/// One-shot migration of the legacy flat `dev_logs_dir/supervisor-settings.json`
/// into the per-instance path.
///
/// Migration rule (the crux of the isolation fix): the legacy file's contents
/// belong to the DEFAULT live instance (`qontinui-runner`). So we ONLY
/// migrate-claim it when this instance's basename is the historical default
/// [`DEFAULT_INSTANCE_BASENAME`]. Any other instance (worktree, isolated E2E)
/// is left with NO per-instance file → `load_settings` returns an empty
/// registry → it does NOT inherit the live instance's runners. Inheriting them
/// is exactly the bug.
///
/// We **copy** the legacy file and leave it in place, dropping a
/// `supervisor-settings.json.migrated-to-<key>` marker next to it (so a human
/// auditing `.dev-logs/` can see where it went and that the copy is one-shot).
/// Leaving the legacy file untouched is the conservative choice: an older
/// supervisor binary that still reads the flat path keeps working.
///
/// Best-effort throughout: any IO/parse error logs `warn!`/`info!` and returns.
/// NEVER fails the load.
fn migrate_legacy_settings(config: &SupervisorConfig, instance_path: &Path) {
    // Already migrated / instance already has state → nothing to do.
    if instance_path.exists() {
        return;
    }

    // Only the default instance may claim the legacy flat file.
    let basename = config
        .project_dir
        .parent()
        .and_then(|p| p.file_name())
        .or_else(|| config.project_dir.file_name())
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    if basename != DEFAULT_INSTANCE_BASENAME {
        return;
    }

    let legacy_path = config.dev_logs_dir.join("supervisor-settings.json");
    if !legacy_path.exists() {
        return;
    }

    let contents = match std::fs::read(&legacy_path) {
        Ok(c) => c,
        Err(e) => {
            warn!(
                "settings: legacy migration skipped, cannot read {:?}: {e}",
                legacy_path
            );
            return;
        }
    };

    if let Err(e) = crate::fs_atomic::atomic_write(instance_path, &contents) {
        warn!(
            "settings: legacy migration skipped, cannot write {:?}: {e}",
            instance_path
        );
        return;
    }

    // Drop a breadcrumb marker next to the legacy file (best-effort). The
    // legacy file itself is intentionally left in place.
    let marker = config.dev_logs_dir.join(format!(
        "supervisor-settings.json.migrated-to-{}",
        instance_key(config)
    ));
    let _ = std::fs::write(
        &marker,
        format!("migrated to {}\n", instance_path.display()),
    );

    info!(
        "settings: migrated legacy registry {:?} -> per-instance {:?}",
        legacy_path, instance_path
    );
}

pub fn load_settings(path: &Path) -> PersistentSettings {
    // Best-effort one-shot rewrite of pre-RunnerKind on-disk shape. NEVER
    // fails the load — any IO/parse error inside the migrator falls through
    // and the read+deserialize below proceeds against whatever's there.
    migrate_settings(path);

    match std::fs::read_to_string(path) {
        Ok(content) => serde_json::from_str(&content).unwrap_or_default(),
        Err(_) => PersistentSettings::default(),
    }
}

/// Serializes every load-modify-save of the settings file in this process.
/// Without it two writers interleave — a spawn-named's `add_runner` loads
/// `[B]`, a `DELETE` of B saves `[]`, the spawn saves `[B, new]` — and a
/// deleted row comes back, which the name-collision refusal then turns into a
/// lasting 409 for B's name. Hold the guard from the load to the save, and
/// never across an `.await`.
pub(crate) fn settings_rmw_lock() -> std::sync::MutexGuard<'static, ()> {
    static SETTINGS_RMW: std::sync::Mutex<()> = std::sync::Mutex::new(());
    SETTINGS_RMW
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// [`load_settings`] for a writer that must not mistake an unreadable file for
/// an empty one: a missing file is the default, but a file that exists and
/// does not read or parse is an error, so a save cannot overwrite every
/// persisted row on the strength of a failed read.
pub(crate) fn load_settings_for_write(path: &Path) -> Result<PersistentSettings, String> {
    migrate_settings(path);
    match std::fs::read_to_string(path) {
        Ok(content) => serde_json::from_str(&content).map_err(|e| format!("parse {:?}: {e}", path)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(PersistentSettings::default()),
        Err(e) => Err(format!("read {:?}: {e}", path)),
    }
}

pub fn save_settings(path: &Path, settings: &PersistentSettings) {
    if let Err(e) = try_save_settings(path, settings) {
        warn!("Failed to save settings: {}", e);
    }
}

/// Save settings, returning an error on failure instead of logging a warning.
pub fn try_save_settings(path: &Path, settings: &PersistentSettings) -> Result<(), String> {
    let json = serde_json::to_string_pretty(settings).map_err(|e| format!("serialize: {e}"))?;
    crate::fs_atomic::atomic_write(path, json.as_bytes())
        .map_err(|e| format!("write {:?}: {e}", path))?;
    Ok(())
}

/// Idempotent on-disk rewrite of pre-`RunnerKind` settings shape.
///
/// Walks `runners[]` and, for each entry that has `is_primary` but no `kind`,
/// derives a `RunnerKind`-shaped `kind` (per shape A: `{"type": "primary"}` etc.)
/// from the legacy probe + id prefix and strips `is_primary`. If no entry
/// needs rewriting the file is left untouched (zero-cost no-op path).
///
/// Failure mode: best-effort. Any IO/parse error logs `warn!` and returns —
/// the migrator MUST NOT block `load_settings`.
fn migrate_settings(path: &Path) {
    // 1. Read raw JSON. Missing file is a normal no-op; other read errors warn.
    let content = match std::fs::read_to_string(path) {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
        Err(e) => {
            warn!("settings: migrate skipped, cannot read {:?}: {e}", path);
            return;
        }
    };

    // 2. Parse as Value so we can rewrite without round-tripping through the
    //    typed `PersistentSettings` (which would silently apply serde defaults
    //    and lose the "old shape" signal we're keying off).
    let mut value: serde_json::Value = match serde_json::from_str(&content) {
        Ok(v) => v,
        Err(e) => {
            warn!("settings: migrate skipped, cannot parse {:?}: {e}", path);
            return;
        }
    };

    // 3. Locate the runners array. Anything else (top-level not-an-object,
    //    no `runners` key, `runners` not an array) is a no-op.
    let runners = match value.get_mut("runners").and_then(|v| v.as_array_mut()) {
        Some(arr) => arr,
        None => return,
    };

    let mut rewritten = 0usize;
    for entry in runners.iter_mut() {
        let obj = match entry.as_object_mut() {
            Some(o) => o,
            None => continue,
        };

        // Only migrate entries that have `is_primary` AND no `kind` field.
        let has_is_primary = obj.contains_key("is_primary");
        let has_kind = obj.contains_key("kind");
        if !has_is_primary || has_kind {
            continue;
        }

        // Derive the kind variant. `is_primary: true` always wins; otherwise
        // dispatch on the id prefix.
        let is_primary = obj
            .get("is_primary")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let id = obj
            .get("id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let name = obj
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();

        let kind_value = if is_primary || id == "primary" {
            serde_json::json!({"type": "primary"})
        } else if id.starts_with("test-") {
            serde_json::json!({"type": "temp", "id": id})
        } else if id.starts_with("named-") {
            serde_json::json!({"type": "named", "name": name})
        } else {
            serde_json::json!({"type": "external"})
        };

        obj.insert("kind".to_string(), kind_value);
        obj.remove("is_primary");
        rewritten += 1;
    }

    // 4. Idempotency: if nothing changed, don't touch disk.
    if rewritten == 0 {
        return;
    }

    // 5. Re-serialize and atomically replace.
    let pretty = match serde_json::to_string_pretty(&value) {
        Ok(s) => s,
        Err(e) => {
            warn!("settings: migrate skipped, cannot serialize: {e}");
            return;
        }
    };
    if let Err(e) = crate::fs_atomic::atomic_write(path, pretty.as_bytes()) {
        warn!(
            "settings: migrate skipped, cannot atomic_write {:?}: {e}",
            path
        );
        return;
    }

    info!(
        "settings: migrated {} runner entries from is_primary -> kind",
        rewritten
    );
}

// --- Runner CRUD helpers ---

/// Add a runner config to persistent settings.
///
/// Refuses ([`crate::error::SupervisorError::RunnerNameCollision`]) a config
/// whose name collides with a persisted row's
/// ([`crate::process::instance_name_collision_key`]) and writes nothing: two
/// such rows would come back at the next supervisor start as two runners
/// sharing one `instance-<name>` app-data tree. A row with the same id is not
/// a collision with itself.
pub fn add_runner(path: &Path, config: &RunnerConfig) -> Result<(), crate::error::SupervisorError> {
    let _rmw = settings_rmw_lock();
    let mut settings = load_settings_for_write(path).map_err(|e| unreadable(&config.name, e))?;
    refuse_collision_in(&settings, Some(&config.id), &config.name)?;
    settings.runners.push(config.clone());
    try_save_settings(path, &settings).map_err(|e| {
        crate::error::SupervisorError::Other(format!(
            "failed to persist runner '{}' to settings: {e}",
            config.id
        ))
    })
}

fn unreadable(name: &str, e: String) -> crate::error::SupervisorError {
    crate::error::SupervisorError::Other(format!(
        "refusing to persist runner '{name}': the settings file is unreadable ({e})"
    ))
}

/// Refuse `name` when a persisted non-primary row other than `except_id`
/// collides with it ([`crate::process::instance_name_collision_key`]).
fn refuse_collision_in(
    settings: &PersistentSettings,
    except_id: Option<&str>,
    name: &str,
) -> Result<(), crate::error::SupervisorError> {
    let key = crate::process::instance_name_collision_key(name);
    match settings.runners.iter().find(|r| {
        Some(r.id.as_str()) != except_id
            && !r.kind().is_primary()
            && crate::process::instance_name_collision_key(&r.name) == key
    }) {
        Some(existing) => Err(crate::error::SupervisorError::RunnerNameCollision {
            name: name.to_string(),
            sanitized: crate::process::sanitize_instance_name(name),
            existing_id: existing.id.clone(),
        }),
        None => Ok(()),
    }
}

/// The check half of [`add_runner`], which writes no row: refuse `name` when a
/// persisted row collides with it, or when the settings file exists and is
/// unreadable. (Its load may run the one-shot on-disk shape migration, as every
/// load does.)
/// spawn-named runs it before it builds or starts anything; `add_runner`
/// after the start stays the final authority.
pub fn refuse_persisted_name_collision(
    path: &Path,
    name: &str,
) -> Result<(), crate::error::SupervisorError> {
    let _rmw = settings_rmw_lock();
    let settings = load_settings_for_write(path).map_err(|e| {
        crate::error::SupervisorError::Other(format!(
            "cannot check runner name '{name}' against the persisted runners: the settings file \
             is unreadable ({e})"
        ))
    })?;
    refuse_collision_in(&settings, None, name)
}

/// Remove a runner config by ID from persistent settings. An unreadable file
/// is an error, not an empty list to save back, and so is a failed save: a row
/// that outlives its registry entry would refuse its own name after the next
/// spawn's start.
pub fn remove_runner(path: &Path, id: &str) -> Result<(), String> {
    let _rmw = settings_rmw_lock();
    let mut settings = load_settings_for_write(path)?;
    let before = settings.runners.len();
    settings.runners.retain(|r| r.id != id);
    if settings.runners.len() == before {
        // No row to remove: nothing to write.
        return Ok(());
    }
    try_save_settings(path, &settings)
}

/// Update a runner config by ID in persistent settings.
#[allow(dead_code)]
pub fn update_runner(path: &Path, config: &RunnerConfig) {
    let _rmw = settings_rmw_lock();
    let mut settings = match load_settings_for_write(path) {
        Ok(settings) => settings,
        Err(e) => {
            warn!("Not updating runner '{}' in settings: {e}", config.id);
            return;
        }
    };
    if let Some(existing) = settings.runners.iter_mut().find(|r| r.id == config.id) {
        *existing = config.clone();
    }
    save_settings(path, &settings);
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn write_fixture(path: &Path, contents: &str) {
        std::fs::write(path, contents).unwrap();
    }

    fn read_value(path: &Path) -> serde_json::Value {
        let s = std::fs::read_to_string(path).unwrap();
        serde_json::from_str(&s).unwrap()
    }

    fn named_config(id: &str, name: &str, port: u16) -> RunnerConfig {
        let mut config = RunnerConfig::default_primary();
        config.id = id.to_string();
        config.name = name.to_string();
        config.port = port;
        config.kind = qontinui_types::wire::runner_kind::RunnerKind::Named {
            name: name.to_string(),
        };
        config
    }

    /// Concurrent adds and removes do not lose or resurrect a row: every
    /// load-modify-save holds `settings_rmw_lock`. Unserialized, a remove's
    /// save lands between an add's load and save and the removed row returns.
    #[test]
    fn concurrent_settings_writers_neither_lose_nor_resurrect_a_row() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("supervisor-settings.json");
        for i in 0..16u16 {
            add_runner(
                &path,
                &named_config(&format!("old-{i}"), &format!("old-{i}"), 9000 + i),
            )
            .expect("seed row");
        }
        std::thread::scope(|scope| {
            for i in 0..16u16 {
                let path = &path;
                scope.spawn(move || remove_runner(path, &format!("old-{i}")).expect("remove"));
                scope.spawn(move || {
                    add_runner(
                        path,
                        &named_config(&format!("new-{i}"), &format!("new-{i}"), 9100 + i),
                    )
                    .expect("a distinct name is accepted")
                });
            }
        });
        let mut ids: Vec<String> = load_settings(&path)
            .runners
            .into_iter()
            .map(|r| r.id)
            .collect();
        ids.sort();
        let mut want: Vec<String> = (0..16).map(|i| format!("new-{i}")).collect();
        want.sort();
        assert_eq!(ids, want);
    }

    /// A settings file that exists and does not parse is not read as empty:
    /// an add or a remove is refused and the file is left as it was, instead
    /// of being overwritten.
    #[test]
    fn add_runner_refuses_an_unparseable_settings_file_and_leaves_it() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("supervisor-settings.json");
        std::fs::write(&path, b"{ not json").unwrap();
        let err = add_runner(&path, &named_config("named-9877-a", "a", 9877))
            .expect_err("an unreadable file must refuse the write");
        assert!(
            matches!(err, crate::error::SupervisorError::Other(_)),
            "{err:?}"
        );
        assert_eq!(std::fs::read(&path).unwrap(), b"{ not json");
        remove_runner(&path, "named-9877-a").expect_err("so must a remove");
        assert_eq!(std::fs::read(&path).unwrap(), b"{ not json");
    }

    /// A second row whose name collides with a persisted one (the same name,
    /// one the sanitizer folds to it, or one differing only in case) is
    /// refused and nothing is written: the file still holds exactly one row.
    #[test]
    fn add_runner_refuses_a_colliding_name_and_leaves_one_row() {
        for (first, second) in [("foo", "foo"), ("a_b", "a b"), ("foo", "Foo")] {
            let dir = TempDir::new().unwrap();
            let path = dir.path().join("supervisor-settings.json");
            add_runner(&path, &named_config("named-9877-a", first, 9877))
                .expect("the first row is accepted");
            let err = add_runner(&path, &named_config("named-9878-b", second, 9878))
                .expect_err("a colliding second row must be refused");
            match err {
                crate::error::SupervisorError::RunnerNameCollision { existing_id, .. } => {
                    assert_eq!(existing_id, "named-9877-a", "{first} / {second}")
                }
                other => panic!("{first} / {second}: wrong refusal {other:?}"),
            }
            let rows = load_settings(&path).runners;
            assert_eq!(rows.len(), 1, "{first} / {second}: {rows:?}");
            assert_eq!(rows[0].id, "named-9877-a");
        }
        // A name that does not collide is accepted beside it.
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("supervisor-settings.json");
        add_runner(&path, &named_config("named-9877-a", "foo", 9877)).unwrap();
        add_runner(&path, &named_config("named-9878-b", "foo-2", 9878)).unwrap();
        assert_eq!(load_settings(&path).runners.len(), 2);
    }

    #[test]
    fn migrate_settings_handles_primary_entry() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("supervisor-settings.json");
        write_fixture(
            &path,
            r#"{
              "ai_provider": "claude",
              "runners": [
                {
                  "id": "primary",
                  "name": "Primary",
                  "port": 9876,
                  "is_primary": true,
                  "protected": true,
                  "server_mode": false,
                  "extra_env": {}
                }
              ]
            }"#,
        );

        migrate_settings(&path);

        let v = read_value(&path);
        let entry = &v["runners"][0];
        assert!(
            entry.get("is_primary").is_none(),
            "is_primary should be stripped, got: {entry}"
        );
        assert_eq!(entry["kind"], serde_json::json!({"type": "primary"}));
    }

    #[test]
    fn migrate_settings_handles_named_entry() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("supervisor-settings.json");
        write_fixture(
            &path,
            r#"{
              "runners": [
                {
                  "id": "named-9879-19dcb942443-4",
                  "name": "target",
                  "port": 9879,
                  "is_primary": false,
                  "protected": true,
                  "server_mode": false,
                  "extra_env": {}
                }
              ]
            }"#,
        );

        migrate_settings(&path);

        let v = read_value(&path);
        let entry = &v["runners"][0];
        assert!(entry.get("is_primary").is_none());
        assert_eq!(
            entry["kind"],
            serde_json::json!({"type": "named", "name": "target"})
        );
    }

    #[test]
    fn migrate_settings_handles_temp_entry() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("supervisor-settings.json");
        write_fixture(
            &path,
            r#"{
              "runners": [
                {
                  "id": "test-abc123",
                  "name": "test-9877",
                  "port": 9877,
                  "is_primary": false,
                  "protected": false,
                  "server_mode": false,
                  "extra_env": {}
                }
              ]
            }"#,
        );

        migrate_settings(&path);

        let v = read_value(&path);
        let entry = &v["runners"][0];
        assert!(entry.get("is_primary").is_none());
        assert_eq!(
            entry["kind"],
            serde_json::json!({"type": "temp", "id": "test-abc123"})
        );
    }

    #[test]
    fn migrate_settings_idempotent() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("supervisor-settings.json");
        write_fixture(
            &path,
            r#"{
              "runners": [
                {
                  "id": "primary",
                  "name": "Primary",
                  "port": 9876,
                  "is_primary": true,
                  "protected": true,
                  "server_mode": false,
                  "extra_env": {}
                },
                {
                  "id": "named-9879-foo",
                  "name": "target",
                  "port": 9879,
                  "is_primary": false,
                  "protected": true,
                  "server_mode": false,
                  "extra_env": {}
                }
              ]
            }"#,
        );

        // First run rewrites the file.
        migrate_settings(&path);
        let after_first = std::fs::read_to_string(&path).unwrap();
        let mtime_first = std::fs::metadata(&path).unwrap().modified().unwrap();

        // Second run must be a no-op (no rewrite, mtime unchanged, content
        // unchanged).
        std::thread::sleep(std::time::Duration::from_millis(20));
        migrate_settings(&path);
        let after_second = std::fs::read_to_string(&path).unwrap();
        let mtime_second = std::fs::metadata(&path).unwrap().modified().unwrap();

        assert_eq!(
            after_first, after_second,
            "second migrate must not change file contents"
        );
        assert_eq!(
            mtime_first, mtime_second,
            "second migrate must not touch mtime"
        );
    }

    #[test]
    fn migrate_settings_no_op_on_missing_file() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("does-not-exist.json");
        // Must not panic, must not create the file.
        migrate_settings(&path);
        assert!(!path.exists());
    }

    #[test]
    fn migrate_settings_no_op_when_already_migrated() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("supervisor-settings.json");
        write_fixture(
            &path,
            r#"{
              "runners": [
                {
                  "id": "primary",
                  "name": "Primary",
                  "port": 9876,
                  "kind": {"type": "primary"},
                  "protected": true,
                  "server_mode": false,
                  "extra_env": {}
                }
              ]
            }"#,
        );
        let before = std::fs::read_to_string(&path).unwrap();
        migrate_settings(&path);
        let after = std::fs::read_to_string(&path).unwrap();
        assert_eq!(before, after);
    }

    #[test]
    fn load_settings_after_migration_round_trips_to_runner_kind() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("supervisor-settings.json");
        write_fixture(
            &path,
            r#"{
              "runners": [
                {
                  "id": "primary",
                  "name": "Primary",
                  "port": 9876,
                  "is_primary": true,
                  "protected": true,
                  "server_mode": false,
                  "extra_env": {}
                },
                {
                  "id": "named-9879-x",
                  "name": "target",
                  "port": 9879,
                  "is_primary": false,
                  "protected": true,
                  "server_mode": false,
                  "extra_env": {}
                }
              ]
            }"#,
        );

        let settings = load_settings(&path);
        assert_eq!(settings.runners.len(), 2);
        assert!(settings.runners[0].kind().is_primary());
        assert!(settings.runners[1].kind().is_named());
    }
}
