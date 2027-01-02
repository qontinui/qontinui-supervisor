use clap::Parser;
use qontinui_types::wire::runner_kind::RunnerKind;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

use crate::build_profile::RunnerBuildProfile;

/// Runner binary filename for the current platform: `qontinui-runner.exe` on
/// Windows, `qontinui-runner` on Unix. Build/spawn/LKG/footprint paths must use
/// this (or [`std::env::consts::EXE_SUFFIX`] for derived names) instead of a
/// hardcoded `.exe`. The runner artifact has no extension on macOS/Linux, so the
/// old literal made the supervisor fail to locate a freshly-built runner there
/// (LKG promotion + `resolve_source_exe` both came up empty).
#[cfg(windows)]
pub const RUNNER_BIN_NAME: &str = "qontinui-runner.exe";
#[cfg(not(windows))]
pub const RUNNER_BIN_NAME: &str = "qontinui-runner";

/// Directory under the runner's `target/debug/` that holds one subdirectory
/// per `Temp`/`Named` runner copy ([`SupervisorConfig::runner_exe_copy_dir`]).
pub const RUNNER_COPIES_DIR: &str = "runners";

/// Cargo's own target-dir override env var. Read (never written) by the
/// supervisor so exe resolution lands on the directory cargo actually wrote to.
pub const CARGO_TARGET_DIR_ENV: &str = "CARGO_TARGET_DIR";

/// Which level of cargo's target-dir precedence produced a resolved path.
///
/// Cargo picks its target directory in this order (highest first), and so must
/// anything that wants to *find* what cargo built:
///
/// 1. `CARGO_TARGET_DIR` in the environment,
/// 2. `build.target-dir` from the `.cargo/config.toml` hierarchy that applies
///    at cargo's working directory,
/// 3. the workspace root's `target/`.
///
/// **Why this exists.** `runner_exe_path()` used to hardcode level 3. Every
/// build on this fleet exports
/// `CARGO_TARGET_DIR=<runner>/src-tauri/target` (cargo-guard.sh, the dev docs,
/// and every agent instructed to reuse the warm shared target dir), so cargo
/// wrote level 1 while the supervisor read level 3 — and level 3 still held a
/// months-old artifact from before the convention. Measured 2026-08-06 on the
/// fleet box:
///
/// ```text
/// qontinui-runner/target/debug/qontinui-runner.exe            2026-06-12 17:29  259,355,136 B
/// qontinui-runner/src-tauri/target/debug/qontinui-runner.exe  2026-08-06 02:54  340,434,432 B
/// ```
///
/// A `spawn-test {rebuild:false}` therefore launched a 54-day-old binary that
/// came up healthy and served the UI Bridge — a false green in the verification
/// path. Repointing the constant at `src-tauri/target` would have inverted the
/// bug onto every environment that sets no override, which is why resolution
/// follows cargo's precedence instead of picking a different fixed level.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TargetDirSource {
    /// Level 1 — `CARGO_TARGET_DIR` was set in the environment.
    CargoTargetDirEnv,
    /// Level 2 — `build.target-dir` from an applicable `.cargo/config.toml`.
    CargoConfigBuildTargetDir,
    /// Level 3 — cargo's default: the workspace root's `target/`.
    WorkspaceDefault,
}

impl TargetDirSource {
    /// Stable machine-readable label, mirrored in API responses and logs.
    pub fn label(self) -> &'static str {
        match self {
            TargetDirSource::CargoTargetDirEnv => "cargo_target_dir_env",
            TargetDirSource::CargoConfigBuildTargetDir => "cargo_config_build_target_dir",
            TargetDirSource::WorkspaceDefault => "workspace_default",
        }
    }
}

/// Whether [`SupervisorConfig::runner_target_dir_candidates`] consults the two
/// AMBIENT sources of a target dir — the process's `CARGO_TARGET_DIR` (level 1)
/// and the `.cargo/config.toml` hierarchy above the runner (level 2) — or only
/// the workspace default (level 3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AmbientTargetDir {
    /// Read both, on every call. Production.
    Read,
    /// Read neither. What [`SupervisorConfig::from_args`] picks in a unit-test
    /// build, so a test never resolves a runner exe through the developer's
    /// `CARGO_TARGET_DIR` or a config file above the checkout. When a session's
    /// `CARGO_TARGET_DIR` named a runner target holding a real exe, two restart
    /// tests resolved that exe and STARTED it, and the runners outlived the test
    /// run (coord finding 46f09ce5).
    ///
    /// It does not cover the candidates under the project dir itself (slots,
    /// LKG, the workspace default): a test controls those by rooting its config
    /// in a tempdir rather than a relative path. And an integration test under
    /// `tests/` links the library without `cfg(test)`, so `from_args` gives it
    /// `Read`: it builds a struct literal that sets `Ignore` instead, and
    /// `tests::no_test_config_is_rooted_at_the_working_directory` refuses a
    /// `from_args` call there.
    Ignore,
}

/// Whether and where the supervisor reaches coord — every path that does: the
/// dev-action client (the expectations GET at every mint,
/// `dev_action::prepare_action`, and the attribution watcher's snapshot POST),
/// the fleet budget publish, the serving-watchdog alert, the resource sample,
/// the CI-runner registration-token fetch and the lineage proxy. [`crate::coord_client::coord_base`] turns it into
/// a base URL, and is the only resolver.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AmbientCoord {
    /// `COORD_HTTP_URL`, else the active profile's `coord_url` in
    /// `~/.qontinui/profiles.json`. Production, and on a dev box that profile
    /// is production coord.
    Read,
    /// No coord. A mint fetches nothing, a closed window posts nothing, no budget,
    /// alert or sample is published (so no device JWT is minted from the runner),
    /// the CI-runner and lineage routes answer that coord is unconfigured, and
    /// neither the environment, `profiles.json` nor `machine.json` is read.
    /// What [`SupervisorConfig::from_args`] picks in a unit-test build, so a
    /// test's route never reads the expectations that decide its branch from
    /// production, and a test's fabricated outcome never reaches the ledger the
    /// LKG restart guard reads (coord finding ab7c97d7).
    ///
    /// An integration test under `tests/` links the library without
    /// `cfg(test)`, so `from_args` gives it `Read`: it builds a struct literal
    /// that sets `Ignore` instead, and
    /// `tests::no_test_config_reads_the_ambient_coord` holds both halves.
    Ignore,
    /// This base URL, with no ambient read. How a test plants rows. Not
    /// `#[cfg(test)]`, so an integration test can reach it too; production never
    /// builds it, which the binary's own copy of this module would flag.
    #[allow(dead_code)]
    At(String),
}

/// Whether and where the supervisor resolves the per-user directories that the
/// state of the runners it spawns, the temp-runner ledger and its own boot id
/// live in. [`AmbientUserDirs::config_dir`], [`AmbientUserDirs::data_local_dir`],
/// [`AmbientUserDirs::data_dir`], [`AmbientUserDirs::home_dir`] and
/// [`AmbientUserDirs::harness_qontinui_dir`] are the resolvers, and they cover:
///
/// - each non-primary runner's instance root, `<config>/com.qontinui.runner/instances/<id>`
///   (`process::instance_config_dir`, which the spawn, the paired-state writer,
///   the pair route, the panic-log and startup-refusal readers and the teardown
///   all go through);
/// - the app-data trees a runner writes under its instance name, which the
///   teardown removes (`process::app_data_dir_candidates`);
/// - the harness's `~/.qontinui` a subject's home is provisioned from
///   (`harness_qontinui_dir`, which follows a non-blank `$QONTINUI_HOME`), and
///   the paired-profile snapshots spawn-test copies from
///   `<home>/.qontinui/profiles` (`home_dir`, which does not: the two disagree
///   when that variable is set, as they did before this switch);
/// - the primary's paired-state dir a spawn-test snapshots
///   (`process::primary_paired_state_dir`);
/// - the temp-runner ledger (`process::temp_runner_ledger`);
/// - the supervisor's boot id (`state::load_or_create_boot_id`).
///
/// Not covered: the coord identity files (`machine.json`, the device JWT,
/// `profiles.json`), which [`AmbientCoord`] decides whether to read at all;
/// the pair route's private CLI copies and its primary pairing fallback; the
/// default panic-log path of a primary started without `--log-dir`; and
/// cargo's own home. `tests::no_user_dir_resolver_outside_ambient_user_dirs`
/// counts each of those by file, so a new resolver anywhere fails it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AmbientUserDirs {
    /// The platform's: `dirs::config_dir()`, `dirs::data_local_dir()`,
    /// `dirs::data_dir()`, `dirs::home_dir()`, and for the harness's
    /// `~/.qontinui` a non-blank `$QONTINUI_HOME` first. Production.
    Read,
    /// None of them resolves, and nothing is read: a non-primary start refuses
    /// for want of an instance root, nothing is provisioned, reaped or
    /// recorded, an absent ledger owns nothing (so the reconcile sweep kills
    /// nothing), and the boot id is minted in memory. What
    /// [`SupervisorConfig::from_args`] picks in a unit-test build, so a test
    /// writes nothing into the operator's config or data dirs and reads
    /// nothing from them: a temp start used to create its instance root under
    /// the real config dir, provision it from the operator's `profiles.json`
    /// and add a row to the box's temp-runner ledger.
    ///
    /// An integration test under `tests/` links the library without
    /// `cfg(test)`, so `from_args` gives it `Read`: it builds a struct literal
    /// that names `Ignore` or `At` instead.
    /// `tests::no_test_config_reads_the_ambient_coord` fails an integration
    /// test that calls `from_args`, and
    /// `tests::no_user_dir_resolver_outside_ambient_user_dirs` fails a per-user
    /// dir resolved outside this switch, or a `Read` named, beyond the reasoned
    /// exceptions it lists.
    Ignore,
    /// Every one of them under this directory, with no ambient read:
    /// `<dir>/config`, `<dir>/data-local`, `<dir>/data` and `<dir>/home`, whose
    /// `.qontinui` is the harness's. How a test gives a start somewhere to
    /// write: [`config_over_an_empty_runner_tree`] roots it in its tempdir.
    #[allow(dead_code)]
    At(PathBuf),
}

impl AmbientUserDirs {
    /// The per-user config dir (`dirs::config_dir()` under `Read`).
    pub fn config_dir(&self) -> Option<PathBuf> {
        match self {
            Self::Read => dirs::config_dir(),
            Self::Ignore => None,
            Self::At(root) => Some(root.join("config")),
        }
    }

    /// The per-user local data dir (`dirs::data_local_dir()` under `Read`).
    pub fn data_local_dir(&self) -> Option<PathBuf> {
        match self {
            Self::Read => dirs::data_local_dir(),
            Self::Ignore => None,
            Self::At(root) => Some(root.join("data-local")),
        }
    }

    /// The per-user (roaming, on Windows) data dir (`dirs::data_dir()` under
    /// `Read`).
    pub fn data_dir(&self) -> Option<PathBuf> {
        match self {
            Self::Read => dirs::data_dir(),
            Self::Ignore => None,
            Self::At(root) => Some(root.join("data")),
        }
    }

    /// The user's home dir (`dirs::home_dir()` under `Read`).
    pub fn home_dir(&self) -> Option<PathBuf> {
        match self {
            Self::Read => dirs::home_dir(),
            Self::Ignore => None,
            Self::At(root) => Some(root.join("home")),
        }
    }

    /// The harness's own `~/.qontinui`, the source a subject's home is
    /// provisioned from: under `Read`, `$QONTINUI_HOME` when set non-blank (the
    /// runner's `ambient::qontinui_dir` rule), else `<home>/.qontinui`; under
    /// `At`, `<dir>/home/.qontinui`.
    pub fn harness_qontinui_dir(&self) -> Option<PathBuf> {
        match self {
            Self::Read => crate::process::instance_root::harness_qontinui_dir_from(
                std::env::var_os("QONTINUI_HOME"),
                dirs::home_dir(),
            ),
            Self::Ignore | Self::At(_) => self.home_dir().map(|h| h.join(".qontinui")),
        }
    }
}

/// Resolve `p` against `base` when it is relative. Cargo resolves a relative
/// `CARGO_TARGET_DIR` against its own working directory and a relative
/// `build.target-dir` against the directory *containing* the `.cargo` dir the
/// value was read from — hence the caller-supplied base.
fn absolutize(p: &Path, base: &Path) -> PathBuf {
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        base.join(p)
    }
}

/// Build the ordered target-dir candidate list for a cargo invocation, in
/// cargo's own precedence order. Pure — every input is injected, so the
/// precedence rule is unit-testable without touching the environment or the
/// filesystem.
///
/// - `cargo_cwd` — the directory cargo is invoked from (the runner's
///   `src-tauri`). Base for a relative `CARGO_TARGET_DIR`.
/// - `workspace_root` — the cargo workspace root (the runner npm dir), whose
///   `target/` is cargo's default.
/// - `env_target_dir` — the raw `CARGO_TARGET_DIR` value, if set. Empty /
///   whitespace-only is treated as unset (that is how cargo reads it too).
/// - `config_target_dir` — `(value, base)` from the applicable
///   `.cargo/config.toml`, if any.
///
/// The workspace default is ALWAYS the last candidate, so the list is never
/// empty and an environment with no override keeps today's behavior exactly.
pub fn target_dir_candidates(
    cargo_cwd: &Path,
    workspace_root: &Path,
    env_target_dir: Option<&str>,
    config_target_dir: Option<(&Path, &Path)>,
) -> Vec<(TargetDirSource, PathBuf)> {
    let mut out: Vec<(TargetDirSource, PathBuf)> = Vec::with_capacity(3);
    if let Some(v) = env_target_dir.map(str::trim).filter(|v| !v.is_empty()) {
        out.push((
            TargetDirSource::CargoTargetDirEnv,
            absolutize(Path::new(v), cargo_cwd),
        ));
    }
    if let Some((value, base)) = config_target_dir {
        out.push((
            TargetDirSource::CargoConfigBuildTargetDir,
            absolutize(value, base),
        ));
    }
    out.push((
        TargetDirSource::WorkspaceDefault,
        workspace_root.join("target"),
    ));
    out
}

/// Parse `build.target-dir` out of a `.cargo/config.toml` body. Returns `None`
/// when the file does not set it (or is not parseable — an unreadable config is
/// "no opinion", never an error, because cargo itself would still build).
pub fn parse_build_target_dir(toml_text: &str) -> Option<PathBuf> {
    let value: toml::Value = toml::from_str(toml_text).ok()?;
    let s = value.get("build")?.get("target-dir")?.as_str()?;
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    Some(PathBuf::from(s))
}

/// Walk the `.cargo/config.toml` hierarchy at and above `start_dir` looking for
/// `build.target-dir`, exactly as cargo does — the deepest file wins, and both
/// the modern `config.toml` and the legacy extensionless `config` name are
/// honoured (cargo still reads the latter).
///
/// Returns `(value, base_dir)` where `base_dir` is the directory that CONTAINS
/// the `.cargo` dir — the anchor cargo resolves a relative value against.
pub fn read_cargo_config_target_dir(start_dir: &Path) -> Option<(PathBuf, PathBuf)> {
    for dir in start_dir.ancestors() {
        for name in ["config.toml", "config"] {
            let path = dir.join(".cargo").join(name);
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            if let Some(value) = parse_build_target_dir(&text) {
                return Some((value, dir.to_path_buf()));
            }
        }
    }
    None
}

/// Pick the winning exe candidate: the first one that exists, in precedence
/// order. When none exist, the highest-precedence candidate is returned so
/// error messages name the path cargo would have written to rather than a
/// lower-precedence path nobody uses.
///
/// Existence is injected so the choice is unit-testable with no filesystem.
///
/// **Why first-EXISTING rather than first-declared:** the supervisor's own
/// process may carry a `CARGO_TARGET_DIR` meant for something else entirely
/// (an agent's shell exports it for the supervisor's own builds). Requiring the
/// runner exe to actually be there makes a mis-aimed override degrade to the
/// next candidate instead of resolving to a path that will never hold a runner.
pub fn pick_exe_candidate<F: Fn(&Path) -> bool>(
    candidates: &[(TargetDirSource, PathBuf)],
    exists: F,
) -> (TargetDirSource, PathBuf) {
    if let Some((src, path)) = candidates.iter().find(|(_, p)| exists(p)) {
        return (*src, path.clone());
    }
    candidates
        .first()
        .cloned()
        .expect("target_dir_candidates always yields the workspace default")
}

/// Qontinui Supervisor — manages the qontinui-runner process lifecycle.
#[derive(Parser, Debug, Clone)]
#[command(name = "qontinui-supervisor")]
pub struct CliArgs {
    /// Path to qontinui-runner/src-tauri directory
    #[arg(short = 'p', long = "project-dir")]
    pub project_dir: PathBuf,

    /// Enable watchdog (implies auto-start)
    #[arg(short = 'w', long = "watchdog")]
    pub watchdog: bool,

    /// Start runner on supervisor launch
    #[arg(short = 'a', long = "auto-start")]
    pub auto_start: bool,

    /// Persistent log file for the supervisor's in-memory log buffer (append mode).
    /// Every log entry that currently lives in the ring buffer (default 500, override
    /// via `QONTINUI_SUPERVISOR_LOG_BUFFER_SIZE`) is also
    /// written here so a crash-loop can be diagnosed from historical logs.
    /// If unset but `--log-dir` is set, defaults to `<log-dir>/supervisor.log`.
    /// No rotation — the file grows unbounded; rotate it externally if needed.
    #[arg(short = 'l', long = "log-file")]
    pub log_file: Option<PathBuf>,

    /// Directory for persistent log files. When set, the supervisor writes
    /// `<log-dir>/supervisor.log` (unless `--log-file` overrides) plus one
    /// `<log-dir>/<runner-id>.log` per managed runner containing its tee'd
    /// stdout/stderr. Directory is created if it does not exist. No rotation.
    #[arg(long = "log-dir")]
    pub log_dir: Option<PathBuf>,

    /// Supervisor HTTP port
    #[arg(long = "port", default_value_t = DEFAULT_SUPERVISOR_PORT)]
    pub port: u16,

    /// Enable AI auto-debug on startup
    #[arg(long = "auto-debug")]
    pub auto_debug: bool,

    /// Path to Expo/React Native project directory
    #[arg(long = "expo-dir")]
    pub expo_dir: Option<PathBuf>,

    /// Disable post-startup build slot pre-warming (`cargo check` per slot).
    /// Also honored via env var `QONTINUI_SUPERVISOR_NO_PREWARM=1`.
    #[arg(long = "no-prewarm")]
    pub no_prewarm: bool,

    /// Disable the ambient dashboard WebView2 window that auto-registers with
    /// `supervisor-bridge/*` for UI automation (item B of the post-3J UI Bridge
    /// improvements plan).
    ///
    /// By default the supervisor spawns a small minimized WebView2 window on
    /// startup pointing at its own dashboard at `http://127.0.0.1:{port}/`.
    /// The React SPA's `CommandRelayListener` then keeps the supervisor-bridge
    /// heartbeat alive without requiring a human-opened browser tab, so
    /// `responsive: true` is reachable in headless dev loops.
    ///
    /// Use this flag (or the env var `QONTINUI_SUPERVISOR_NO_WEBVIEW=1`) to
    /// skip the window — e.g. on a CI box with no desktop, or when you prefer
    /// to drive the dashboard from your own browser tab.
    #[arg(long = "no-webview")]
    pub no_webview: bool,

    /// X11 `DISPLAY` value to hand temp and named runners when the supervisor's own
    /// environment carries neither `DISPLAY` nor anything to forward — the
    /// common case for a supervisor started from a non-GUI shell (ssh, a
    /// systemd user unit, an agent's Bash tool). Linux only; ignored
    /// elsewhere. Also settable via env `QONTINUI_SUPERVISOR_TEMP_DISPLAY`
    /// (this flag wins). Without either, a temp or named spawn on such a box
    /// is refused with a `no_display:` reason instead of a GTK panic. The
    /// `temp-` in the name predates named runners being covered. See
    /// `process::env_forwarders::DisplayEnv`.
    #[arg(long = "temp-runner-display")]
    pub temp_runner_display: Option<String>,

    /// Cargo profile the PRIMARY runner is built and resolved in:
    /// `release-checked` (the default — optimized, debug assertions kept on)
    /// or `dev` (an announced opt-in to a debug primary). Also settable via
    /// env `QONTINUI_SUPERVISOR_PRIMARY_BUILD_PROFILE` (this flag wins). Temp
    /// and named runners always use `dev`. See `crate::build_profile`.
    #[arg(long = "primary-build-profile", value_parser = crate::build_profile::parse_profile_arg)]
    pub primary_build_profile: Option<crate::build_profile::RunnerBuildProfile>,
}

/// Env var equivalent of [`CliArgs::temp_runner_display`].
pub const TEMP_RUNNER_DISPLAY_ENV: &str = "QONTINUI_SUPERVISOR_TEMP_DISPLAY";

#[allow(dead_code)]
pub struct SupervisorConfig {
    pub project_dir: PathBuf,
    pub watchdog_enabled_at_start: bool,
    pub auto_start: bool,
    pub auto_debug: bool,
    pub log_file: Option<PathBuf>,
    /// Directory for persistent log files (supervisor.log + per-runner logs).
    /// None disables persistent file logging.
    pub log_dir: Option<PathBuf>,
    pub port: u16,
    pub dev_logs_dir: PathBuf,
    pub cli_args: Vec<String>,
    pub expo_dir: Option<PathBuf>,
    pub expo_port: u16,
    /// Runner configurations. If empty at startup, a default primary runner is created.
    pub runners: Vec<RunnerConfig>,
    /// Parallel cargo build pool configuration.
    pub build_pool: BuildPoolConfig,
    /// When true, skip the post-startup `cargo check` pre-warm of build slots.
    pub no_prewarm: bool,
    /// When true, skip the ambient dashboard WebView2 window (item B of the
    /// post-3J UI Bridge improvements plan). See [`CliArgs::no_webview`].
    pub no_webview: bool,
    /// `DISPLAY` to supply to temp and named runners when the supervisor's environment
    /// has none (`--temp-runner-display`, else
    /// `QONTINUI_SUPERVISOR_TEMP_DISPLAY`). Blank counts as unset.
    pub temp_runner_display: Option<String>,
    /// Whether the non-pool runner exe may resolve through `CARGO_TARGET_DIR`
    /// and `.cargo/config.toml` ([`AmbientTargetDir`]): `Read` in production,
    /// `Ignore` in a unit-test build. [`Self::from_args`] would give an
    /// integration test `Read`, so one sets `Ignore` in a struct literal.
    pub ambient_target_dir: AmbientTargetDir,
    /// Whether and where the supervisor reaches coord ([`AmbientCoord`]):
    /// `Read` in production, `Ignore` in a unit-test build. [`Self::from_args`]
    /// would give an integration test `Read`, so one sets `Ignore` in a struct
    /// literal.
    pub ambient_coord: AmbientCoord,
    /// Whether and where the per-user dirs a runner's start and teardown, the
    /// temp-runner ledger and the boot id resolve ([`AmbientUserDirs`]): `Read`
    /// in production, `Ignore` in a unit-test build, `At(<tempdir>)` from
    /// [`config_over_an_empty_runner_tree`]. [`Self::from_args`] would give an
    /// integration test `Read`, so one sets `Ignore` or `At` in a struct
    /// literal.
    pub ambient_user_dirs: AmbientUserDirs,
    /// The CONFIGURED build profile of the primary runner (default
    /// `release-checked`; `--primary-build-profile dev` /
    /// `QONTINUI_SUPERVISOR_PRIMARY_BUILD_PROFILE=dev` opt into a debug
    /// primary). See [`crate::build_profile`].
    pub primary_build_profile: crate::build_profile::PrimaryBuildProfile,
}

/// Configuration for the parallel cargo build pool.
///
/// Each slot gets its own `CARGO_TARGET_DIR` so concurrent `cargo build`s do not
/// contend on a shared `target/`. Source tree is shared (live working tree);
/// callers accept the same source-mutation race that single-build today already has.
///
/// The pool size and each slot's `CARGO_BUILD_JOBS` are derived from the machine
/// ([`crate::build_sizing`]); `source` / `derivation` / `jobs` record how, and
/// `GET /health` `build.pool` serves them.
#[derive(Debug, Clone)]
pub struct BuildPoolConfig {
    /// Number of concurrent cargo builds allowed. Derived by
    /// [`crate::build_sizing::derive_pool_size`] (capped at
    /// [`crate::build_sizing::DERIVED_POOL_SIZE_CAP`]); override via env var
    /// `QONTINUI_SUPERVISOR_BUILD_POOL_SIZE`.
    pub pool_size: usize,
    /// Whether `pool_size` was derived or set explicitly.
    pub source: crate::build_sizing::PoolSizeSource,
    /// The derivation's inputs and terms (`None` for an explicit size).
    pub derivation: Option<crate::build_sizing::PoolSizeDerivation>,
    /// The `CARGO_BUILD_JOBS` every supervisor cargo invocation carries.
    pub jobs: crate::build_sizing::SlotJobs,
    /// The one-target estimate persisted by a previous footprint walk, read at
    /// startup. The disk floor uses it whenever the cached footprint has
    /// measured no built slot.
    pub persisted_estimate: Option<crate::build_sizing::OneTargetEstimate>,
}

/// Fixed host for [`BuildPoolConfig::fixed`] (fixtures): deterministic, and no
/// sysinfo probe per fixture.
const FIXTURE_HOST: qontinui_types::host_sizing::HostCapacity =
    qontinui_types::host_sizing::HostCapacity {
        mem_bytes: Some(64 * 1024 * 1024 * 1024),
        cpus: 16,
    };

impl BuildPoolConfig {
    /// Resolve from explicit inputs (pure): the pool-size env text, the
    /// supervisor's own `CARGO_BUILD_JOBS`, the host, and the disk readings for
    /// the volume holding the pool root. A pool-size override that is not a
    /// positive integer is ignored (the size is derived), as before.
    pub fn resolve(
        pool_size_env: Option<String>,
        cargo_build_jobs_env: Option<String>,
        host: qontinui_types::host_sizing::HostCapacity,
        disk: &crate::build_sizing::DiskInputs,
        persisted_estimate: Option<crate::build_sizing::OneTargetEstimate>,
    ) -> Self {
        use crate::build_sizing::{derive_pool_size, PoolSizeSource, SlotJobs};
        let explicit = pool_size_env
            .and_then(|s| s.trim().parse::<usize>().ok())
            .filter(|n| *n >= 1);
        let (pool_size, source, derivation) = match explicit {
            Some(n) => (n, PoolSizeSource::Override, None),
            None => {
                let (n, d) = derive_pool_size(host, disk);
                (n as usize, PoolSizeSource::Derived, Some(d))
            }
        };
        let jobs = SlotJobs::resolve(
            host,
            pool_size.min(u32::MAX as usize) as u32,
            cargo_build_jobs_env,
        );
        Self {
            pool_size,
            source,
            derivation,
            jobs,
            persisted_estimate,
        }
    }

    /// Resolve from the live process: env vars, a host probe, the disk holding
    /// `pool_root` (or its nearest existing ancestor), and the one-target size
    /// estimate persisted under `pool_root` by the footprint refresh.
    pub fn for_pool_root(pool_root: &Path) -> Self {
        let probe_path = pool_root
            .ancestors()
            .find(|p| p.exists())
            .unwrap_or(pool_root);
        let usage = crate::footprint::disk_usage_for(probe_path);
        let estimate = crate::build_sizing::read_one_target_estimate(pool_root);
        let disk = crate::build_sizing::DiskInputs {
            free_bytes: usage.as_ref().map(|d| d.free_bytes),
            total_bytes: usage.as_ref().map(|d| d.total_bytes),
            one_target_bytes: estimate.as_ref().map(|e| e.bytes),
            // Read on disk now (one stat per slot), not taken from the last
            // walk, which saw only `0..pool_size` of that process.
            built_slot_ids: crate::build_sizing::built_slot_ids(pool_root),
            floor_override_gb: min_free_disk_gb_override(),
        };
        Self::resolve(
            std::env::var(crate::build_sizing::BUILD_POOL_SIZE_ENV).ok(),
            std::env::var(crate::build_sizing::CARGO_BUILD_JOBS_ENV).ok(),
            qontinui_types::host_sizing::probe(),
            &disk,
            estimate,
        )
    }

    /// An explicitly sized pool (tests and fixtures): `source: override`, jobs
    /// derived for that size on a fixed 16-cpu / 64 GiB host.
    pub fn fixed(pool_size: usize) -> Self {
        Self::resolve(
            Some(pool_size.to_string()),
            None,
            FIXTURE_HOST,
            &crate::build_sizing::DiskInputs::default(),
            None,
        )
    }
}

/// Default minimum free disk (GB) below which the pre-permit disk guard
/// refuses a build, and the floor of the derived floor: the effective value
/// follows the machine (plan `2026-10-02-cargo-jobs-…` Phase 4,
/// [`crate::build_sizing::derived_disk_floor_gb`]) and is never below this.
/// See [`min_free_disk_gb_override`].
pub const DEFAULT_MIN_FREE_DISK_GB: u64 = 30;

/// Env var overriding the pre-permit disk guard threshold, in GB.
pub const MIN_FREE_DISK_GB_ENV: &str = "QONTINUI_SUPERVISOR_MIN_FREE_DISK_GB";

/// Explicit override of the pre-permit disk guard threshold, in GB, from
/// [`MIN_FREE_DISK_GB_ENV`]. `None` (unset or malformed) means the floor is
/// DERIVED from the machine ([`crate::build_sizing::effective_disk_floor`],
/// which falls back to [`DEFAULT_MIN_FREE_DISK_GB`] on any UNKNOWN input). A
/// `0` disables the guard entirely (treat every disk state as sufficient).
pub fn min_free_disk_gb_override() -> Option<u64> {
    std::env::var(MIN_FREE_DISK_GB_ENV)
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
}

/// Default minimum free COMMIT (GB) below which the pre-permit memory guard
/// DEFERS a build. Mirrors `cargo-guard.sh`'s `MIN_FREE_GB=5` and `ci_node`'s
/// `MIN_FREE_RAM_GB`, so the supervisor lane now applies the same floor the
/// agent lane and the CI lane already did — it was the one build path without
/// one.
///
/// Why this exists: the runner's bin crate needs several GiB in a SINGLE rustc.
/// Starting it into a starved box does not fail cleanly — rustc aborts with
/// `memory allocation of N bytes failed` / `STATUS_STACK_BUFFER_OVERRUN`
/// (`0xc0000409`, Rust's `__fastfail` abort path, NOT a real buffer overrun),
/// **and that abort corrupts the slot's incremental cache**, so the next build
/// restarts from scratch and needs even MORE memory than the one that just
/// died. The failure is self-perpetuating, which is why a too-eager start is
/// worse than waiting. Observed 8x on the MSI box between 2026-07-23 and
/// 2026-07-30; the 07-30 instance is what took the runner build offline.
pub const DEFAULT_MIN_FREE_RAM_GB: u64 = 5;

/// Env var overriding the pre-permit memory guard threshold, in GB.
pub const MIN_FREE_RAM_GB_ENV: &str = "QONTINUI_SUPERVISOR_MIN_FREE_RAM_GB";

/// Minimum free commit (in GB) required before a build may acquire a build-pool
/// permit. Resolved from [`MIN_FREE_RAM_GB_ENV`], falling back to
/// [`DEFAULT_MIN_FREE_RAM_GB`]. Parse-with-default exactly like
/// [`min_free_disk_gb_override`]. A `0` disables the guard entirely.
pub fn min_free_ram_gb() -> u64 {
    std::env::var(MIN_FREE_RAM_GB_ENV)
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_MIN_FREE_RAM_GB)
}

/// Default minimum free **PHYSICAL** memory (GB) below which the pre-permit
/// memory guard DEFERS a build. A SECOND, independent floor beside
/// [`DEFAULT_MIN_FREE_RAM_GB`] — not a replacement for it — because on this
/// fleet the two pools are exhausted independently and a commit-only gate is
/// blind to half of it.
///
/// Measured on the MSI box 2026-08-29: free commit **30 GB** (six times the
/// commit floor, so that arm passed instantly) while free physical was
/// **629 MB**; one `rustc` held 7.4 GB resident and `vmmemWSL` 9.6 GB of a
/// 32.5 GB box. Two builds died — `os error 1455` (`ERROR_COMMITMENT_LIMIT`),
/// which cascaded into ~170 **bogus** compile errors in unrelated crates, then
/// `memory allocation of 1835008 bytes failed` → `rust_oom` → `0xc0000409`.
///
/// **3 GiB, not something larger, on purpose: the floor must be REACHABLE.**
/// The guard sleeps up to [`DEFAULT_MEM_WAIT_MAX_SECS`] and then builds anyway,
/// so an unreachable floor buys no protection and only delays every build by
/// the full window. Separately measured on that box: it **idles at 4.9-8.8 GB**
/// free physical and **died at 0.36-0.63 GB**. 3 clears the death band with
/// margin and still sits below the idle band, so it is reachable at rest. This
/// is a "do not ADD load to a thrashing box" gate, not a promise that a 7 GB
/// `rustc` will fit.
///
/// Mirrors `cargo-guard.sh`'s `MIN_FREE_PHYS_GB` (qontinui-claude-config PR
/// #428, 2026-08-29), which chose the same value for the same measurements —
/// but nothing in this repo can observe that lane, so this comment states the
/// shared derivation rather than claiming a pinned invariant.
pub const DEFAULT_MIN_FREE_PHYS_GB: u64 = 3;

/// Env var overriding the pre-permit memory guard's PHYSICAL threshold, in GB.
pub const MIN_FREE_PHYS_GB_ENV: &str = "QONTINUI_SUPERVISOR_MIN_FREE_PHYS_GB";

/// Minimum free physical memory (in GB) required before a build may acquire a
/// build-pool permit. Resolved from [`MIN_FREE_PHYS_GB_ENV`], falling back to
/// [`DEFAULT_MIN_FREE_PHYS_GB`]. Parse-with-default exactly like
/// [`min_free_ram_gb`].
///
/// A `0` disables the **physical arm only**, leaving the commit floor intact —
/// the two arms are separately disableable because they answer separately
/// (`cargo-guard.sh` documents the same split for
/// `CARGO_GUARD_MIN_FREE_PHYS_GB`).
pub fn min_free_phys_gb() -> u64 {
    std::env::var(MIN_FREE_PHYS_GB_ENV)
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_MIN_FREE_PHYS_GB)
}

/// Default cap (seconds) on how long the memory guard defers before building
/// anyway. Mirrors `cargo-guard.sh`'s `MEM_WAIT_MAX=900`.
pub const DEFAULT_MEM_WAIT_MAX_SECS: u64 = 900;

/// Env var overriding the memory guard's maximum defer window, in seconds.
pub const MEM_WAIT_MAX_SECS_ENV: &str = "QONTINUI_SUPERVISOR_MEM_WAIT_MAX_SECS";

/// Maximum seconds the memory guard will defer a build waiting for headroom
/// before proceeding anyway. Bounded so a mis-measuring box can never deadlock
/// the build lane.
pub fn mem_wait_max_secs() -> u64 {
    std::env::var(MEM_WAIT_MAX_SECS_ENV)
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_MEM_WAIT_MAX_SECS)
}

/// Configuration for a single managed runner instance.
///
/// The canonical discriminator is the `kind` field (a [`RunnerKind`]).
/// Pre-migration on-disk shapes (with `is_primary: bool` and no `kind`) are
/// rewritten in place at startup by `settings::migrate_settings`, so this
/// struct only ever sees the post-migration shape. The
/// `#[serde(default = "default_kind")]` attribute is retained so test fixtures
/// constructed from JSON literals without an explicit `kind` still deserialize.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunnerConfig {
    pub id: String,
    pub name: String,
    pub port: u16,
    /// Canonical runner classifier.
    #[serde(default = "default_kind")]
    pub kind: RunnerKind,
    /// When true, this runner cannot be stopped or restarted by smart rebuild,
    /// watchdog, AI sessions, or workflow loop between-iterations. Only manual
    /// API calls with `force: true` can override protection.
    #[serde(default = "default_true")]
    pub protected: bool,
    #[serde(default)]
    pub server_mode: bool,
    #[serde(default)]
    pub restate_ingress_port: Option<u16>,
    #[serde(default)]
    pub restate_admin_port: Option<u16>,
    #[serde(default)]
    pub restate_service_port: Option<u16>,
    #[serde(default)]
    pub external_restate_admin_url: Option<String>,
    #[serde(default)]
    pub external_restate_ingress_url: Option<String>,
    /// Additional environment variables forwarded to the runner child process
    /// on spawn (both exe and dev-mode paths). Useful for test runners that
    /// need a feature flag like `QONTINUI_SCRIPTED_OUTPUT=1` without requiring
    /// a supervisor restart.
    ///
    /// Applied after all hardcoded envs, so callers can override e.g.
    /// `QONTINUI_API_URL` if they need to point a temp runner at a different
    /// backend. Not persisted across supervisor restarts for temp runners
    /// (they're ephemeral); for named runners it IS persisted via the
    /// settings file.
    #[serde(default)]
    pub extra_env: std::collections::HashMap<String, String>,
    /// Plan `2026-10-17-runner-credential-for-every-account-tenant` Phase 8b:
    /// when true this subject runs under its OWN device identity. The spawn
    /// projects no `machine.json` and no paired state (neither the primary's
    /// `paired_user.json` / `auth_tokens.enc` nor a `paired_profile_id`
    /// snapshot) into the instance root, and removes `QONTINUI_MACHINE_ID`
    /// from the child env, so the runner mints a new `device_id` into
    /// `<root>/home/machine.json` at first start
    /// (`pair::ensure_device_initialized`).
    ///
    /// Persisted with the config (named runners), so a later restart of the
    /// same runner never re-projects the harness's identity over the one it
    /// minted. Omitted from the serialized form when false, so an unflagged
    /// runner's settings entry is byte-for-byte what it was before the field
    /// existed.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fresh_device_identity: bool,
}

impl RunnerConfig {
    /// Classify this runner.
    ///
    /// Mirrors the friendly display name from [`RunnerConfig::name`] onto the
    /// `Named { name }` variant so callers don't have to reach back into
    /// `RunnerConfig` for the name (the raw id carries the
    /// `named-{port}-{uuid}` form, not what UIs/logs want).
    pub fn kind(&self) -> RunnerKind {
        match &self.kind {
            RunnerKind::Named { .. } => RunnerKind::Named {
                name: self.name.clone(),
            },
            other => other.clone(),
        }
    }

    /// Create the default primary runner config.
    pub fn default_primary() -> Self {
        Self {
            id: "primary".to_string(),
            name: "Primary".to_string(),
            port: DEFAULT_RUNNER_API_PORT,
            kind: RunnerKind::Primary,
            protected: true,
            server_mode: false,
            restate_ingress_port: None,
            restate_admin_port: None,
            restate_service_port: None,
            external_restate_admin_url: None,
            external_restate_ingress_url: None,
            extra_env: std::collections::HashMap::new(),
            fresh_device_identity: false,
        }
    }

    /// The primary a unit test registers: [`Self::default_primary`] on a port
    /// nothing holds and no kernel allocation hands out, so nothing a test does
    /// with it can reach the live primary on 9876 of the box the suite runs on.
    ///
    /// Every call in one test process names the same port. `unheld_port` has a
    /// fixed number of slots for the whole box, and one per call would use them
    /// up when several suites run at once. So a test that listens on its
    /// primary's port, or needs one no other test names, sets `port` itself from
    /// [`crate::test_ports`]. An integration test under `tests/` takes its
    /// primary from `tests/common` instead.
    #[cfg(test)]
    pub fn test_primary() -> Self {
        static PORT: std::sync::OnceLock<u16> = std::sync::OnceLock::new();
        Self {
            port: *PORT.get_or_init(crate::test_ports::unheld_port),
            ..Self::default_primary()
        }
    }
}

/// The primary [`SupervisorConfig::from_args`] seeds.
#[cfg(not(test))]
fn seeded_primary() -> RunnerConfig {
    RunnerConfig::default_primary()
}

/// In a unit test: [`RunnerConfig::test_primary`], so a fixture built through
/// `from_args` names no live runner's port.
#[cfg(test)]
fn seeded_primary() -> RunnerConfig {
    RunnerConfig::test_primary()
}

/// `--temp-runner-display` wins over `QONTINUI_SUPERVISOR_TEMP_DISPLAY`;
/// blank values count as unset at both levels.
fn resolve_temp_runner_display(flag: Option<String>, env: Option<String>) -> Option<String> {
    [flag, env]
        .into_iter()
        .flatten()
        .map(|v| v.trim().to_string())
        .find(|v| !v.is_empty())
}

fn default_true() -> bool {
    true
}

fn default_kind() -> RunnerKind {
    RunnerKind::Primary
}

// Port constants
pub const DEFAULT_SUPERVISOR_PORT: u16 = 9875;
pub const DEFAULT_RUNNER_API_PORT: u16 = 9876;
/// Backward compat alias
pub const RUNNER_API_PORT: u16 = DEFAULT_RUNNER_API_PORT;
pub const EXPO_PORT: u16 = 8081;

// Process constants
/// How long to wait for a runner to exit on its own after we POST the
/// graceful close-request endpoint, before falling through to child.kill().
/// Gives the runner's WindowEvent::CloseRequested handler time to run
/// teardown hooks (e.g. UsbTransport::release_all releasing adb forwards).
pub const RUNNER_GRACEFUL_STOP_TIMEOUT_MS: u64 = 3000;
/// The graceful wait used INSTEAD of [`RUNNER_GRACEFUL_STOP_TIMEOUT_MS`] when a
/// restart carries the handoff intent (`{"handoff":"holders"}` on the
/// close-request; plan
/// `2026-10-21-graceful-runner-restart-detaches-holder-panes-instead-of-killing-them`,
/// D7).
///
/// A handoff close only keeps a holder-backed pane alive if the runner's
/// teardown gets to DETACH it, and the teardown writes its
/// `handoff: N detached…` summary only once it finishes. The 3 s default is
/// shorter than that teardown is allowed to take, so a slow-but-healthy
/// teardown would be cut by the PID kill mid-detach — the panes the caller
/// asked to keep would die the crash way, and the summary line that proves
/// what happened would never be written.
///
/// Source: qontinui-runner `src-tauri/src/main.rs` `mod shutdown_budget`
/// (read at qontinui-runner `origin/main` 1b59d9316): `WORKER_BUDGET` = 22 s
/// (join 3 + drain 8 + terminal close 5 + AI kill 4 + misc 2) is the whole
/// off-thread `run_teardown` sequence, and `FORCE_EXIT_BUDGET` = 25 s
/// (`WORKER_BUDGET` + `FORCE_EXIT_MARGIN` 3 s) is the runner's own absolute
/// watchdog. 30 s clears the runner's own hard exit, so the supervisor's kill
/// is never the thing that ends a handoff teardown that is still within its
/// budget. If the runner widens those budgets, widen this with them —
/// `handoff_wait_clears_the_runner_force_exit_budget` pins the relation.
pub const RUNNER_HANDOFF_GRACEFUL_STOP_TIMEOUT_MS: u64 = 30_000;
/// The runner's `shutdown_budget::FORCE_EXIT_BUDGET` (25 s) as last read from
/// qontinui-runner `origin/main` 1b59d9316, kept here only so the relation
/// [`RUNNER_HANDOFF_GRACEFUL_STOP_TIMEOUT_MS`] must hold is checked rather than
/// restated. A copy of a value another repo owns — not an authority, and
/// test-only for that reason: nothing at runtime may branch on it.
#[cfg(test)]
pub const RUNNER_TEARDOWN_FORCE_EXIT_BUDGET_MS: u64 = 25_000;
/// Per-request timeout for the graceful close POST itself. Short because
/// the endpoint returns as soon as the event is queued — if it hangs, the
/// runner is already unhealthy and we want to fall through to kill quickly.
pub const RUNNER_GRACEFUL_STOP_REQUEST_TIMEOUT_MS: u64 = 500;
/// Per-request bound on one `GET /health` sent to a runner by a reader that
/// WAITS for it to come up: spawn-test's post-spawn probe and the spawn-test,
/// spawn-named and rebuild-and-restart (`rebuild_and_restart_latched`) wait
/// loops. Every one of them also clamps each request to its window's time
/// left ([`health_wait_request_timeout`]), so a hung `/health` cannot carry a
/// wait past its deadline. Sized above the measured tail, not
/// the median: `/health` on a loaded box has been sampled between 296 ms and
/// 10120 ms, and a bound under that tail discards a runner that IS answering
/// (plan `2026-12-13-supervisor-spawn-test-health-probe-times-out-each-request-at-500ms`:
/// a 500 ms bound made an 85 s probe stop a serving debug runner). For these
/// readers a longer bound only delays a verdict; it never manufactures one.
/// The probe additionally clamps each request to the window it has left
/// ([`RUNNER_HEALTH_PROBE_MIN_REQUEST_MS`] is the floor).
pub const RUNNER_HEALTH_WAIT_REQUEST_TIMEOUT_MS: u64 = 15_000;
/// The shortest per-request bound the post-spawn probe gives its last
/// attempt, so a window nearly spent still sends a real request rather than
/// a zero-length one.
pub const RUNNER_HEALTH_PROBE_MIN_REQUEST_MS: u64 = 250;

/// The per-request bound for one `GET /health` of a waiting reader: the time
/// its window has left, capped at [`RUNNER_HEALTH_WAIT_REQUEST_TIMEOUT_MS`]
/// and floored at [`RUNNER_HEALTH_PROBE_MIN_REQUEST_MS`].
pub fn health_wait_request_timeout(
    window: std::time::Duration,
    elapsed: std::time::Duration,
) -> std::time::Duration {
    let cap = std::time::Duration::from_millis(RUNNER_HEALTH_WAIT_REQUEST_TIMEOUT_MS);
    let floor = std::time::Duration::from_millis(RUNNER_HEALTH_PROBE_MIN_REQUEST_MS);
    window.saturating_sub(elapsed).min(cap).max(floor)
}
/// Per-request bound on one `GET /health` sent by a PERIODIC reader: the
/// health-cache refresher (`port::is_runner_responding`,
/// `health_cache::fetch_runner_health_body`) and the callers that share
/// `check_http_health`. Deliberately NOT [`RUNNER_HEALTH_WAIT_REQUEST_TIMEOUT_MS`]:
/// the refresher probes every runner in turn inside one 2 s tick, and counts
/// wedge escalation in ticks (`UNRESPONSIVE_ESCALATION_TICKS` = 15 is read as
/// ~30 s), so each request a wedged runner (port held, never answers) holds
/// open stalls every other runner's health and stretches the serving
/// watchdog's escalation by the same factor. A slow answer here is not lost:
/// the next tick asks again, and liveness is derived from the run of ticks.
pub const RUNNER_HEALTH_TICK_REQUEST_TIMEOUT_MS: u64 = 3_000;
// --- Cargo build watchdogs ---
//
// A cargo build is bounded by TWO budgets, not one wall-clock cap:
//
//   * [`build_no_progress_timeout_secs`] — the real watchdog. It fires only
//     after the build has produced NOTHING (no new cargo output, no new
//     artifact under the slot's `CARGO_TARGET_DIR`) for that long. A build
//     that is compiling is never killed by it, however slow the box is.
//   * [`build_absolute_timeout_secs`] — a pure backstop for a build that is
//     somehow producing churn forever. Deliberately far above any real build.
//
// Why the single wall-clock cap had to go. It was raised 1800 → 5400 on
// 2026-07-31 because measured cold `spawn-test {rebuild:true}` builds on this
// box are 2382s / 2974s. 5400 then killed a build at 2650 of ~2800 compile
// units with rustc actively working (2026-08-03) — the box was carrying 6-7
// concurrent peer cargo builds, so the cap was measuring LOAD, not a stuck
// build. And the kill is not merely a lost build: the failure was classified
// environmental, the slot's target dir was wiped, and the retry therefore
// started COLD and took even longer. A wall-clock cap on a shared box is a
// self-reinforcing loop; "has it made progress recently" is the question that
// actually distinguishes a wedged build from a slow one.
const DEFAULT_BUILD_NO_PROGRESS_SECS: u64 = 1200;

/// Backstop ceiling. 6h — an order of magnitude above the slowest observed
/// real build (2974s), so it can only catch a pathological build that keeps
/// emitting output forever. It must NEVER be the budget that ends a normal
/// build; that is the no-progress watchdog's job.
const DEFAULT_BUILD_ABSOLUTE_TIMEOUT_SECS: u64 = 21600;

/// Env var for the no-progress watchdog budget.
pub const BUILD_NO_PROGRESS_SECS_ENV: &str = "QONTINUI_SUPERVISOR_BUILD_NO_PROGRESS_SECS";
/// Env var for the absolute backstop. Keeps its historical name so an existing
/// operator override keeps working — but it now bounds TOTAL wall-clock as a
/// backstop, and is no longer what ends a slow-but-progressing build.
pub const BUILD_ABSOLUTE_TIMEOUT_SECS_ENV: &str = "QONTINUI_SUPERVISOR_BUILD_TIMEOUT_SECS";

/// Resolve `env_var` as a `u64`, clamped to `[lo, hi]`, falling back to
/// `default` when unset or unparseable (warning loudly on the latter).
fn env_secs_or(env_var: &str, default: u64, lo: u64, hi: u64) -> u64 {
    match std::env::var(env_var).ok() {
        None => default,
        Some(ref s) => match s.parse::<u64>() {
            Ok(n) => n.clamp(lo, hi),
            Err(_) => {
                tracing::warn!(
                    env_var,
                    value = s.as_str(),
                    default,
                    "invalid value for env var, using default"
                );
                default
            }
        },
    }
}

/// Resolved NO-PROGRESS watchdog budget in seconds, read from
/// [`BUILD_NO_PROGRESS_SECS_ENV`] at first access. Clamped to [60, 7200],
/// defaults to 1200 (20 minutes of *complete silence* — no cargo output and no
/// new artifact in the slot's target dir).
pub fn build_no_progress_timeout_secs() -> u64 {
    use std::sync::OnceLock;
    static SECS: OnceLock<u64> = OnceLock::new();
    *SECS.get_or_init(|| {
        env_secs_or(
            BUILD_NO_PROGRESS_SECS_ENV,
            DEFAULT_BUILD_NO_PROGRESS_SECS,
            60,
            7200,
        )
    })
}

/// Resolved ABSOLUTE backstop in seconds, read from
/// [`BUILD_ABSOLUTE_TIMEOUT_SECS_ENV`] at first access. Clamped to
/// [300, 86400], defaults to 21600 (6 hours).
pub fn build_absolute_timeout_secs() -> u64 {
    use std::sync::OnceLock;
    static SECS: OnceLock<u64> = OnceLock::new();
    *SECS.get_or_init(|| {
        env_secs_or(
            BUILD_ABSOLUTE_TIMEOUT_SECS_ENV,
            DEFAULT_BUILD_ABSOLUTE_TIMEOUT_SECS,
            300,
            86400,
        )
    })
}
const DEFAULT_PNPM_TIMEOUT_SECS: u64 = 1200; // 20 minutes — cold pnpm install + frontend build
const DEFAULT_GIT_TIMEOUT_SECS: u64 = 30; // git rev-parse / diff are fast; a hang means trouble

/// Resolved frontend (pnpm) build timeout in seconds, read from
/// `QONTINUI_SUPERVISOR_PNPM_TIMEOUT_SECS` at first access. Clamped to
/// [30, 3600], defaults to 1200 (20 minutes). Distinct from
/// the cargo budgets ([`build_no_progress_timeout_secs`] /
/// [`build_absolute_timeout_secs`]) because pnpm install+build has a very
/// different runtime profile; the frontend build had NO timeout before the
/// build-pipeline consolidation, which is exactly the hang this guards.
pub fn pnpm_timeout_secs() -> u64 {
    use std::sync::OnceLock;
    static SECS: OnceLock<u64> = OnceLock::new();
    *SECS.get_or_init(|| {
        let raw = std::env::var("QONTINUI_SUPERVISOR_PNPM_TIMEOUT_SECS").ok();
        match raw {
            None => DEFAULT_PNPM_TIMEOUT_SECS,
            Some(ref s) => match s.parse::<u64>() {
                Ok(n) => n.clamp(30, 3600),
                Err(_) => {
                    tracing::warn!(
                        env_var = "QONTINUI_SUPERVISOR_PNPM_TIMEOUT_SECS",
                        value = s.as_str(),
                        default = DEFAULT_PNPM_TIMEOUT_SECS,
                        "invalid value for env var, using default"
                    );
                    DEFAULT_PNPM_TIMEOUT_SECS
                }
            },
        }
    })
}

/// Resolved git-subprocess timeout in seconds, read from
/// `QONTINUI_SUPERVISOR_GIT_TIMEOUT_SECS` at first access. Clamped to
/// [5, 300], defaults to 30. Used for the best-effort `git rev-parse` calls
/// in `build_monitor` so a wedged git (network filesystem, lock contention)
/// can't hang a build forever.
pub fn git_timeout_secs() -> u64 {
    use std::sync::OnceLock;
    static SECS: OnceLock<u64> = OnceLock::new();
    *SECS.get_or_init(|| {
        let raw = std::env::var("QONTINUI_SUPERVISOR_GIT_TIMEOUT_SECS").ok();
        match raw {
            None => DEFAULT_GIT_TIMEOUT_SECS,
            Some(ref s) => match s.parse::<u64>() {
                Ok(n) => n.clamp(5, 300),
                Err(_) => {
                    tracing::warn!(
                        env_var = "QONTINUI_SUPERVISOR_GIT_TIMEOUT_SECS",
                        value = s.as_str(),
                        default = DEFAULT_GIT_TIMEOUT_SECS,
                        "invalid value for env var, using default"
                    );
                    DEFAULT_GIT_TIMEOUT_SECS
                }
            },
        }
    })
}

#[allow(dead_code)]
pub const PORT_WAIT_TIMEOUT_SECS: u64 = 120;
pub const PORT_CHECK_INTERVAL_MS: u64 = 500;

// Log constants
const DEFAULT_LOG_BUFFER_SIZE: usize = 500;
/// Default cap for the build-only log buffer. Cargo output is dense
/// (thousands of lines per rebuild), so this is intentionally much larger
/// than the supervisor-events buffer to keep the prior build's output
/// available alongside the current one. Override via
/// `QONTINUI_SUPERVISOR_BUILD_LOG_BUFFER_SIZE`.
const DEFAULT_BUILD_LOG_BUFFER_SIZE: usize = 5000;

/// Default maximum entries retained in the post-mortem `stopped_runners`
/// cache (see `process::stopped_cache`). Bumped from the original 100 to
/// give agent-driven post-mortem queries (bulk crash-summary fetches hours
/// after a stale-spawn sweep) more headroom. Override via
/// `QONTINUI_SUPERVISOR_STOPPED_CACHE_CAP`.
const DEFAULT_STOPPED_CACHE_MAX_ENTRIES: usize = 1000;

/// Default TTL in seconds for entries in the post-mortem `stopped_runners`
/// cache. Bumped from the original 600s (10 min) so post-mortem queries
/// landing an hour after a crash still find the snapshot. Override via
/// `QONTINUI_SUPERVISOR_STOPPED_CACHE_TTL_SECS`. `i64` because chrono's
/// `Duration::num_seconds()` returns `i64` at the comparison call site
/// (`process::stopped_cache::insert_and_evict`).
const DEFAULT_STOPPED_CACHE_TTL_SECS: i64 = 3600;

/// Resolved log buffer size, read from `QONTINUI_SUPERVISOR_LOG_BUFFER_SIZE`
/// env var at first access. Clamped to [100, 10000], defaults to 500.
pub fn log_buffer_size() -> usize {
    use std::sync::OnceLock;
    static SIZE: OnceLock<usize> = OnceLock::new();
    *SIZE.get_or_init(|| {
        std::env::var("QONTINUI_SUPERVISOR_LOG_BUFFER_SIZE")
            .ok()
            .and_then(|s| s.parse::<usize>().ok())
            .map(|n| n.clamp(100, 10000))
            .unwrap_or(DEFAULT_LOG_BUFFER_SIZE)
    })
}

/// Resolved build-only log buffer size, read from
/// `QONTINUI_SUPERVISOR_BUILD_LOG_BUFFER_SIZE` env var at first access.
/// Clamped to [500, 50000], defaults to 5000.
///
/// Build output (`LogSource::Build`) is segregated into its own buffer so a
/// dense cargo rebuild (thousands of lines) does not evict supervisor-side
/// events (placement preview HTTP traces, spawn lifecycle records, expo
/// status, etc.) from the main 500-cap buffer. See `LogState` in
/// `log_capture.rs`.
pub fn build_log_buffer_size() -> usize {
    use std::sync::OnceLock;
    static SIZE: OnceLock<usize> = OnceLock::new();
    *SIZE.get_or_init(|| {
        std::env::var("QONTINUI_SUPERVISOR_BUILD_LOG_BUFFER_SIZE")
            .ok()
            .and_then(|s| s.parse::<usize>().ok())
            .map(|n| n.clamp(500, 50000))
            .unwrap_or(DEFAULT_BUILD_LOG_BUFFER_SIZE)
    })
}

/// Pure helper: read `env_var`, parse as `usize`, clamp to `[min, max]`,
/// fall back to `default` on missing/unparseable. Factored out so unit
/// tests can exercise the parse/clamp logic directly without hitting the
/// `OnceLock`-cached accessors above (which memoize their first read for
/// the lifetime of the process).
pub(crate) fn parse_clamped_usize(env_var: &str, default: usize, min: usize, max: usize) -> usize {
    std::env::var(env_var)
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
        .map(|n| n.clamp(min, max))
        .unwrap_or(default)
}

/// Pure helper: read `env_var`, parse as `i64`, clamp to `[min, max]`,
/// fall back to `default` on missing/unparseable. Sibling of
/// [`parse_clamped_usize`] for the i64-typed bounds (chrono::Duration's
/// `num_seconds()` returns `i64`).
pub(crate) fn parse_clamped_i64(env_var: &str, default: i64, min: i64, max: i64) -> i64 {
    std::env::var(env_var)
        .ok()
        .and_then(|s| s.parse::<i64>().ok())
        .map(|n| n.clamp(min, max))
        .unwrap_or(default)
}

/// Default upper bound on a **temp** runner's lifetime, in seconds: 24 hours.
///
/// Deliberately generous. The bound exists to catch the abandoned-orphan case
/// the 2026-08-08 incident evidenced (an unowned `requester_id: None` temp
/// still alive with 31 live PTYs **two days** after it was spawned), not to
/// police normal use — a temp runner outliving a working session is the
/// anomaly, and reaping one an operator is actively driving is the worse
/// failure. Override via `QONTINUI_SUPERVISOR_TEMP_RUNNER_MAX_AGE_SECS`.
const DEFAULT_TEMP_RUNNER_MAX_AGE_SECS: u64 = 24 * 60 * 60;

/// Resolved max-age bound for temp runners, read from
/// `QONTINUI_SUPERVISOR_TEMP_RUNNER_MAX_AGE_SECS` at first access.
///
/// - unset / unparseable → the 24h default;
/// - `0` → **disabled**, `None`; no temp runner is ever reaped for age. The
///   explicit off-switch matters because this is the one sweep rule that kills
///   a *healthy* process, so an operator running a long-lived temp needs a way
///   to turn it off without a rebuild (same posture as
///   `QONTINUI_SUPERVISOR_MIN_FREE_RAM_GB=0` and
///   `QONTINUI_SUPERVISOR_NO_CRASH_RESTART=1`);
/// - anything else → clamped to `[3600, 604_800]` (1 hour – 7 days). The floor
///   is set ABOVE the observed cold-build ceiling: a cold
///   `spawn-test {rebuild:true}` runs 40–50 min (2382s and 2974s measured — the
///   same evidence that raised [`DEFAULT_BUILD_TIMEOUT_SECS`] to 5400s), so
///   3600s is the smallest floor at which a legal setting cannot reap a runner
///   that has only just finished building. The age itself is measured from
///   `RunnerState::started_at` (see
///   [`crate::process::manager::resolve_temp_runner_age`]), so build time is
///   not charged to the runner's lifetime either — floor and clock are two
///   independent guards against the same mistake.
///
/// Applies to `RunnerKind::Temp` only — see
/// `process::manager::reap_stale_test_runners`.
///
/// Memoized via `OnceLock`, so later env changes are ignored after the first
/// read. Tests drive [`parse_temp_runner_max_age`] directly to avoid the cache.
pub fn temp_runner_max_age() -> Option<std::time::Duration> {
    use std::sync::OnceLock;
    static AGE: OnceLock<Option<std::time::Duration>> = OnceLock::new();
    *AGE.get_or_init(|| {
        parse_temp_runner_max_age(
            std::env::var("QONTINUI_SUPERVISOR_TEMP_RUNNER_MAX_AGE_SECS").ok(),
        )
    })
}

/// Default serving-restart threshold: 300 s of a HELD PORT WITH A SILENT API
/// before the serving watchdog will consider a restart.
///
/// Five minutes is chosen against the measured costs on both sides. A real
/// wedge has run 12 h to 5 days with zero recoveries, so ≤5 min plus one
/// restart is a rounding error against that. A 4-minute GC pause or a `/health`
/// tail (sampled to 10 120 ms on a loaded box) costs nothing — the 30 s wedge
/// escalation still logs, the restart simply does not fire.
const DEFAULT_SERVING_RESTART_AFTER_SECS: u64 = 300;

/// How long a runner holding its port must have been silent, since its last answer
/// or this spawn's start, whichever is later, before the serving watchdog will
/// restart it.
///
/// Env: `QONTINUI_SUPERVISOR_SERVING_RESTART_AFTER_SECS`. Default
/// [`DEFAULT_SERVING_RESTART_AFTER_SECS`], clamped to `[60, 86_400]`.
///
/// **`0` is NOT "disabled" here.** The off-switch is a separate variable
/// (`QONTINUI_SUPERVISOR_NO_SERVING_RESTART=1`), because a threshold that
/// doubles as a kill-switch means a fat-fingered `0` silently removes the
/// protection instead of setting a fast one.
///
/// The 60 s floor is not cosmetic: `UNRESPONSIVE_ESCALATION_TICKS × 2 s = 30 s`
/// must have elapsed (so the wedge has been escalated at least once) PLUS
/// `READINESS_TIMEOUT = 15 s` (so one full readiness probe has had time to
/// fail) before a restart can be correct. 60 s is the smallest round number
/// above that sum.
///
/// Memoized via `OnceLock`; tests drive [`parse_serving_restart_after`].
pub fn serving_restart_after_secs() -> u64 {
    use std::sync::OnceLock;
    static SECS: OnceLock<u64> = OnceLock::new();
    *SECS.get_or_init(|| {
        parse_serving_restart_after(
            std::env::var("QONTINUI_SUPERVISOR_SERVING_RESTART_AFTER_SECS").ok(),
        )
    })
}

/// Pure parse/clamp core behind [`serving_restart_after_secs`].
pub(crate) fn parse_serving_restart_after(raw: Option<String>) -> u64 {
    const MIN_SECS: u64 = 60;
    const MAX_SECS: u64 = 24 * 60 * 60;
    match raw.as_deref().map(str::trim).map(str::parse::<u64>) {
        Some(Ok(n)) => n.clamp(MIN_SECS, MAX_SECS),
        // Missing OR unparseable → the default. An unreadable knob must never
        // silently disarm the watchdog, and `0` clamps UP to the floor rather
        // than meaning "immediately" or "never".
        _ => DEFAULT_SERVING_RESTART_AFTER_SECS,
    }
}

/// Pure decision core behind [`temp_runner_max_age`]; see it for the contract.
/// Takes the raw env value so the parse/clamp/disable logic is unit-testable
/// without the `OnceLock` (which memoizes its first read process-wide) and
/// without mutating the environment (which races every other test).
pub(crate) fn parse_temp_runner_max_age(raw: Option<String>) -> Option<std::time::Duration> {
    // Above the measured cold-build ceiling (2974s) — see the doc on
    // `temp_runner_max_age`. A lower floor would advertise a legal setting that
    // reaps a runner right after a cold `spawn-test {rebuild:true}` finishes.
    const MIN_SECS: u64 = 3600;
    const MAX_SECS: u64 = 7 * 24 * 60 * 60;
    let secs = match raw.as_deref().map(str::trim).map(str::parse::<u64>) {
        Some(Ok(0)) => return None,
        Some(Ok(n)) => n.clamp(MIN_SECS, MAX_SECS),
        // Missing OR unparseable → the default. An unreadable knob must not
        // silently disable the bound.
        _ => DEFAULT_TEMP_RUNNER_MAX_AGE_SECS,
    };
    Some(std::time::Duration::from_secs(secs))
}

/// Resolved maximum entries for the post-mortem `stopped_runners` cache
/// (see `process::stopped_cache`), read from
/// `QONTINUI_SUPERVISOR_STOPPED_CACHE_CAP` env var at first access.
/// Clamped to `[100, 100_000]`, defaults to 1000.
///
/// Memoized via `OnceLock`, so subsequent env-var changes are ignored
/// after the first read. Tests should drive [`parse_clamped_usize`]
/// directly to avoid the cache.
pub fn stopped_cache_max_entries() -> usize {
    use std::sync::OnceLock;
    static SIZE: OnceLock<usize> = OnceLock::new();
    *SIZE.get_or_init(|| {
        parse_clamped_usize(
            "QONTINUI_SUPERVISOR_STOPPED_CACHE_CAP",
            DEFAULT_STOPPED_CACHE_MAX_ENTRIES,
            100,
            100_000,
        )
    })
}

/// Resolved TTL (seconds) for entries in the post-mortem
/// `stopped_runners` cache (see `process::stopped_cache`), read from
/// `QONTINUI_SUPERVISOR_STOPPED_CACHE_TTL_SECS` env var at first access.
/// Clamped to `[60, 86_400]`, defaults to 3600 (60 min). Returns `i64`
/// because the consumer compares against `chrono::Duration::num_seconds()`.
///
/// Memoized via `OnceLock`, so subsequent env-var changes are ignored
/// after the first read. Tests should drive [`parse_clamped_i64`]
/// directly to avoid the cache.
pub fn stopped_cache_ttl_secs() -> i64 {
    use std::sync::OnceLock;
    static SECS: OnceLock<i64> = OnceLock::new();
    *SECS.get_or_init(|| {
        parse_clamped_i64(
            "QONTINUI_SUPERVISOR_STOPPED_CACHE_TTL_SECS",
            DEFAULT_STOPPED_CACHE_TTL_SECS,
            60,
            86_400,
        )
    })
}

// AI model definitions: (provider, key, model_id, display_name)
pub const AI_MODELS: &[(&str, &str, &str, &str)] = &[
    ("claude", "opus", "claude-opus-4-6", "Claude Opus 4.6"),
    (
        "claude",
        "sonnet",
        "claude-sonnet-4-5-20250929",
        "Claude Sonnet 4.5",
    ),
    (
        "gemini",
        "flash",
        "gemini-3-flash-preview",
        "Gemini 3 Flash",
    ),
    ("gemini", "pro", "gemini-3-pro-preview", "Gemini 3 Pro"),
];

/// Resolve the full model ID string from a (provider, key) pair.
/// Returns `None` if the combination is not found in `AI_MODELS`.
pub fn resolve_model_id(provider: &str, model_key: &str) -> Option<String> {
    AI_MODELS
        .iter()
        .find(|(p, k, _, _)| *p == provider && *k == model_key)
        .map(|(_, _, model_id, _)| model_id.to_string())
}

impl SupervisorConfig {
    /// Build the config from the command line. `ambient_target_dir`,
    /// `ambient_coord` and `ambient_user_dirs` are `Ignore` in a unit-test build
    /// and `Read` everywhere else, an integration test under `tests/` included,
    /// which is why no file there calls this (see [`AmbientTargetDir::Ignore`],
    /// [`AmbientCoord::Ignore`] and [`AmbientUserDirs::Ignore`]). The primary it
    /// seeds follows the same split: [`RunnerConfig::test_primary`] in a unit-test
    /// build, [`RunnerConfig::default_primary`] everywhere else.
    pub fn from_args(args: CliArgs) -> Self {
        let auto_start = args.auto_start || args.watchdog;
        let dev_logs_dir = args
            .project_dir
            .parent()
            .unwrap_or(&args.project_dir)
            .parent()
            .unwrap_or(&args.project_dir)
            .join(".dev-logs");

        let cli_args = std::env::args().collect();

        let no_prewarm = args.no_prewarm
            || std::env::var("QONTINUI_SUPERVISOR_NO_PREWARM")
                .ok()
                .map(|s| s == "1" || s.eq_ignore_ascii_case("true"))
                .unwrap_or(false);

        // Honor the env var for headless CI boxes.
        let no_webview = args.no_webview
            || std::env::var("QONTINUI_SUPERVISOR_NO_WEBVIEW")
                .ok()
                .map(|s| s == "1" || s.eq_ignore_ascii_case("true"))
                .unwrap_or(false);

        // Resolve effective supervisor log file:
        //   1. explicit --log-file
        //   2. --log-dir/supervisor.log
        //   3. None (no persistent logging)
        let log_file = args
            .log_file
            .clone()
            .or_else(|| args.log_dir.as_ref().map(|d| d.join("supervisor.log")));

        let temp_runner_display = resolve_temp_runner_display(
            args.temp_runner_display,
            std::env::var(TEMP_RUNNER_DISPLAY_ENV).ok(),
        );
        let primary_build_profile = crate::build_profile::PrimaryBuildProfile::resolve(
            args.primary_build_profile,
            std::env::var(crate::build_profile::PRIMARY_BUILD_PROFILE_ENV).ok(),
        );

        let mut config = SupervisorConfig {
            project_dir: args.project_dir,
            watchdog_enabled_at_start: args.watchdog,
            auto_start,
            auto_debug: args.auto_debug,
            log_file,
            log_dir: args.log_dir,
            port: args.port,
            dev_logs_dir,
            cli_args,
            expo_dir: args.expo_dir,
            expo_port: EXPO_PORT,
            // Default: single primary runner; settings may override later
            runners: vec![seeded_primary()],
            // Placeholder; derived just below once the pool root is known.
            build_pool: BuildPoolConfig::fixed(1),
            no_prewarm,
            no_webview,
            temp_runner_display,
            ambient_target_dir: if cfg!(test) {
                AmbientTargetDir::Ignore
            } else {
                AmbientTargetDir::Read
            },
            ambient_coord: if cfg!(test) {
                AmbientCoord::Ignore
            } else {
                AmbientCoord::Read
            },
            ambient_user_dirs: if cfg!(test) {
                AmbientUserDirs::Ignore
            } else {
                AmbientUserDirs::Read
            },
            primary_build_profile,
        };
        config.build_pool =
            BuildPoolConfig::for_pool_root(&config.runner_npm_dir().join("target-pool"));
        config
    }

    /// Target directory for a given build slot.
    ///
    /// Each slot gets its own `target-pool/slot-{k}/` under the runner npm dir
    /// (workspace root). Cargo respects `CARGO_TARGET_DIR` and writes all
    /// artifacts here, so slots never contend on the same `target/`.
    pub fn runner_slot_target_dir(&self, slot_id: usize) -> PathBuf {
        self.runner_npm_dir()
            .join("target-pool")
            .join(format!("slot-{}", slot_id))
    }

    /// Path to the runner executable inside a specific slot's target dir.
    /// Used by the binary copy step after a per-slot cargo build completes.
    ///
    /// Pool slots only ever hold the `dev` profile (the primary's optimized
    /// builds go to [`Self::primary_target_dir`]), so this is
    /// `slot-N/debug/<RUNNER_BIN_NAME>` by construction.
    pub fn runner_exe_path_for_slot(&self, slot_id: usize) -> PathBuf {
        RunnerBuildProfile::Dev.runner_exe(&self.runner_slot_target_dir(slot_id))
    }

    /// The primary runner's dedicated `CARGO_TARGET_DIR`,
    /// `target-pool/primary/` — never a pool slot, so no slot holds two
    /// profiles. See [`crate::build_profile`].
    pub fn primary_target_dir(&self) -> PathBuf {
        crate::build_profile::primary_target_dir(&self.runner_npm_dir())
    }

    /// The runner exe a primary build in `profile` produces:
    /// `target-pool/primary/<profile-dir>/<RUNNER_BIN_NAME>`.
    pub fn primary_exe_path(&self, profile: RunnerBuildProfile) -> PathBuf {
        profile.runner_exe(&self.primary_target_dir())
    }

    /// The root of every last-known-good store, `target-pool/lkg/`.
    ///
    /// Before per-profile LKGs existed this directory itself held the (debug)
    /// LKG exe and `lkg.json`; such a flat LKG is still read, as a `dev` LKG
    /// only (see [`Self::legacy_lkg_metadata_path`]).
    pub fn lkg_root(&self) -> PathBuf {
        self.runner_npm_dir().join("target-pool").join("lkg")
    }

    /// Last-known-good directory for `profile`: `target-pool/lkg/<profile-dir>/`.
    /// Holds a copy of the most recent successfully built runner exe of that
    /// profile plus a `lkg.json` sidecar (which records the `profile`).
    /// Survives any subsequent failed build that overwrites or deletes the
    /// build dir's exe.
    pub fn lkg_dir(&self, profile: RunnerBuildProfile) -> PathBuf {
        self.lkg_root().join(profile.dir_name())
    }

    /// Path to the LKG runner exe for `profile`. Replaced atomically on every
    /// successful build of that profile via copy-to-temp + rename.
    pub fn lkg_exe_path(&self, profile: RunnerBuildProfile) -> PathBuf {
        self.lkg_dir(profile).join(RUNNER_BIN_NAME)
    }

    /// Path to the LKG metadata sidecar for `profile` (`built_at`,
    /// `source_slot`, `exe_size`, `sha`, `source`, `profile`). Loaded at
    /// supervisor startup so the in-memory LKG survives restarts.
    pub fn lkg_metadata_path(&self, profile: RunnerBuildProfile) -> PathBuf {
        self.lkg_dir(profile).join("lkg.json")
    }

    /// The pre-per-profile flat LKG sidecar, `target-pool/lkg/lkg.json`.
    /// Transitional: it can only ever describe a `dev` build (nothing else was
    /// ever written there), carries no `profile` field, and is read as a `dev`
    /// LKG — never upgraded to any other profile. Delete once no box can still
    /// hold one (the first successful dev build writes `lkg/debug/`).
    pub fn legacy_lkg_metadata_path(&self) -> PathBuf {
        self.lkg_root().join("lkg.json")
    }

    /// The exe beside [`Self::legacy_lkg_metadata_path`].
    pub fn legacy_lkg_exe_path(&self) -> PathBuf {
        self.lkg_root().join(RUNNER_BIN_NAME)
    }

    /// The directory cargo is invoked from for runner builds (`src-tauri`),
    /// absolute. Base for a relative `CARGO_TARGET_DIR` and the starting point
    /// for the `.cargo/config.toml` hierarchy walk.
    pub fn runner_cargo_cwd(&self) -> PathBuf {
        let dir = self.project_dir.clone();
        let canonical = dir.canonicalize().unwrap_or(dir);
        strip_verbatim_prefix(canonical)
    }

    /// The ordered target-dir candidates for a runner build, in cargo's own
    /// precedence order (`CARGO_TARGET_DIR` → `build.target-dir` → workspace
    /// default). See [`TargetDirSource`] for why this is a ladder and not a
    /// constant.
    ///
    /// Reads the environment and the `.cargo/config.toml` hierarchy on every
    /// call — deliberately, so an operator who exports a different
    /// `CARGO_TARGET_DIR` and rebuilds does not need to restart the supervisor
    /// for resolution to follow. Both reads are cheap and off any hot path
    /// (resolution runs once per runner start). With
    /// [`AmbientTargetDir::Ignore`] (a unit-test build) neither is read, and the
    /// workspace default is the only candidate.
    pub fn runner_target_dir_candidates(&self) -> Vec<(TargetDirSource, PathBuf)> {
        self.runner_target_dir_candidates_with(|| std::env::var(CARGO_TARGET_DIR_ENV).ok())
    }

    /// [`Self::runner_target_dir_candidates`] with the `CARGO_TARGET_DIR` read
    /// passed in, so a test can stand in for the environment without setting
    /// process-global state. `read_env` is called only under
    /// [`AmbientTargetDir::Read`].
    fn runner_target_dir_candidates_with(
        &self,
        read_env: impl FnOnce() -> Option<String>,
    ) -> Vec<(TargetDirSource, PathBuf)> {
        let cargo_cwd = self.runner_cargo_cwd();
        let (env_value, config_value) = match self.ambient_target_dir {
            AmbientTargetDir::Read => (read_env(), read_cargo_config_target_dir(&cargo_cwd)),
            AmbientTargetDir::Ignore => (None, None),
        };
        target_dir_candidates(
            &cargo_cwd,
            &self.runner_npm_dir(),
            env_value.as_deref(),
            config_value
                .as_ref()
                .map(|(v, base)| (v.as_path(), base.as_path())),
        )
    }

    /// The same ladder as [`Self::runner_target_dir_candidates`], expressed as
    /// runner-exe paths for `profile` (`<target-dir>/<profile-dir>/<RUNNER_BIN_NAME>`).
    ///
    /// The profile is a PARAMETER, never a literal: pointing this at `release`
    /// by hand once caused `spawn-test {rebuild:true}` to rebuild debug and
    /// then silently launch a stale release binary. Callers pass the profile
    /// they are resolving FOR (`dev` for temp/named runners, the configured
    /// primary profile for the primary), so the build that just ran and the
    /// artifact resolution read the same directory.
    pub fn runner_exe_candidates(
        &self,
        profile: RunnerBuildProfile,
    ) -> Vec<(TargetDirSource, PathBuf)> {
        self.runner_target_dir_candidates()
            .into_iter()
            .map(|(src, dir)| (src, profile.runner_exe(&dir)))
            .collect()
    }

    /// Resolve the non-pool runner exe, reporting WHICH precedence level won.
    ///
    /// Callers that surface the path to an operator (logs, spawn responses,
    /// refusal messages) should use this rather than [`Self::runner_exe_path`]:
    /// the whole reason the stale-binary incident went unnoticed is that
    /// nothing ever reported where the binary came from.
    pub fn runner_exe_path_resolved(
        &self,
        profile: RunnerBuildProfile,
    ) -> (TargetDirSource, PathBuf) {
        let candidates = self.runner_exe_candidates(profile);
        pick_exe_candidate(&candidates, |p| p.exists())
    }

    /// Path to the runner executable (for exe mode), resolved through cargo's
    /// target-dir precedence. Convenience wrapper over
    /// [`Self::runner_exe_path_resolved`] for call sites that only need the path.
    pub fn runner_exe_path(&self, profile: RunnerBuildProfile) -> PathBuf {
        self.runner_exe_path_resolved(profile).1
    }

    /// The build profile a runner of this config is built and resolved in:
    /// the configured [`Self::primary_build_profile`] for the `Primary`, `dev`
    /// for every other kind (temp and named runners are the iteration loop).
    pub fn runner_profile(&self, config: &RunnerConfig) -> RunnerBuildProfile {
        if config.kind().is_primary() {
            self.primary_build_profile.profile
        } else {
            RunnerBuildProfile::Dev
        }
    }

    /// Per-runner copy DIRECTORY for `Temp` and `Named` runners:
    /// `<runner>/target/debug/runners/<pool-name>/`, where `<pool-name>` is
    /// `qontinui-runner-test-{port}` / `qontinui-runner-named-{port}`.
    /// `None` for `Primary`, `External` and any future kind, whose copy stays
    /// flat in `target/debug/`.
    ///
    /// **Why a directory per runner.** The runner resolves its helper
    /// binaries (the `qontinui-shim` identity stub, the `qontinui-pr` session
    /// CLI, the git credential helper) from `current_exe().parent()`, and the
    /// supervisor deploys them beside the copy
    /// ([`crate::process::manager::deploy_sidecar`]).
    /// With a flat copy that "beside" was the SHARED `target/debug/` of the
    /// live tree, so every temp spawn overwrote the primary's sidecars. A
    /// directory per runner keeps each runner's sidecars its own, and lets
    /// stop-time cleanup remove the whole directory.
    ///
    /// **Pool naming.** The directory is keyed off the runner's port rather
    /// than its unique id, which gives a stable, bounded set of exe paths
    /// (23 test slots × the named port set) so Windows Firewall rules
    /// registered against those paths keep matching across spawn-test
    /// invocations. Without the pool naming, each spawn produced a new binary
    /// path, every cold spawn triggered an "Allow this app through firewall?"
    /// prompt, and the firewall-rule helper had to be re-run after every
    /// cargo build.
    pub fn runner_exe_copy_dir(&self, config: &RunnerConfig) -> Option<PathBuf> {
        let pool_name = match &config.kind {
            RunnerKind::Temp { .. } => format!("qontinui-runner-test-{}", config.port),
            RunnerKind::Named { .. } => format!("qontinui-runner-named-{}", config.port),
            _ => return None,
        };
        // Temp and named runners are always dev-built (`runner_profile`).
        Some(
            RunnerBuildProfile::Dev
                .artifact_dir(&self.runner_npm_dir().join("target"))
                .join(RUNNER_COPIES_DIR)
                .join(pool_name),
        )
    }

    /// The flat `target/debug/qontinui-runner-named-{port}[.exe]` copy path a
    /// `Named` runner used before the per-runner-directory layout
    /// ([`Self::runner_exe_copy_dir`]); `None` for every other kind.
    ///
    /// Transitional, for identity only: a named runner is user-owned and
    /// survives a supervisor restart, so one started by a supervisor build
    /// that predates the layout is still running from this path when the new
    /// supervisor's orphan scan classifies it. Without this the scan would
    /// read the operator's runner as unowned. Nothing copies to it any more;
    /// delete it once no such runner can remain.
    pub fn legacy_flat_named_exe_copy_path(&self, config: &RunnerConfig) -> Option<PathBuf> {
        match &config.kind {
            RunnerKind::Named { .. } => Some(
                RunnerBuildProfile::Dev
                    .artifact_dir(&self.runner_npm_dir().join("target"))
                    .join(format!(
                        "qontinui-runner-named-{}{}",
                        config.port,
                        std::env::consts::EXE_SUFFIX
                    )),
            ),
            _ => None,
        }
    }

    /// Path to a copied runner executable. Every runner runs from a copy so
    /// the build artifact is never locked and dev-mode rebuilds succeed.
    ///
    /// * `Temp` / `Named`: `target/debug/runners/<pool-name>/qontinui-runner[.exe]`
    ///   — see [`Self::runner_exe_copy_dir`] for why each has its own
    ///   directory and why it is port-keyed.
    /// * `Primary` / `External`: flat `target/debug/qontinui-runner-<id>[.exe]`
    ///   — primary's id is already a stable `"primary"`, and external runners
    ///   are user-managed (the supervisor only observes them). Any future
    ///   `RunnerKind` variant (the enum is `#[non_exhaustive]`) takes this arm.
    ///
    /// The flat arm sits in the profile dir of the runner's configured profile
    /// ([`Self::runner_profile`]): `target/release-checked/qontinui-runner-primary[.exe]`
    /// for the default primary, `target/debug/...` for a `dev` one. A start that
    /// deploys an artifact of a DIFFERENT profile (the unattended dev-LKG
    /// fallback) copies to [`Self::runner_exe_copy_path_for`] of that profile,
    /// so a copy's directory always names what it holds.
    pub fn runner_exe_copy_path(&self, config: &RunnerConfig) -> PathBuf {
        self.runner_exe_copy_path_for(config, self.runner_profile(config))
    }

    /// [`Self::runner_exe_copy_path`] for an explicit artifact profile. Only
    /// the flat (`Primary` / `External`) arm depends on it; the per-runner
    /// `Temp` / `Named` directories are always dev-built.
    pub fn runner_exe_copy_path_for(
        &self,
        config: &RunnerConfig,
        profile: RunnerBuildProfile,
    ) -> PathBuf {
        if let Some(dir) = self.runner_exe_copy_dir(config) {
            return dir.join(RUNNER_BIN_NAME);
        }
        let sfx = std::env::consts::EXE_SUFFIX;
        profile
            .artifact_dir(&self.runner_npm_dir().join("target"))
            .join(format!("qontinui-runner-{}{}", config.id, sfx))
    }

    /// Every image path a live process of this runner may be running from —
    /// the identity set for the orphan scan and the stop path.
    ///
    /// For the `Primary` that is its copy path in EVERY profile dir: a primary
    /// started before the profile switch (or by the unattended dev-LKG
    /// fallback) runs from `target/debug/qontinui-runner-primary[.exe]` while the
    /// configured copy path is under `target/release-checked/`, and a stop or
    /// orphan scan that knew only the configured path would read the
    /// operator's runner as unowned. A `Named` runner adds its pre-layout flat
    /// path ([`Self::legacy_flat_named_exe_copy_path`]). The configured path is
    /// always first.
    pub fn runner_exe_identity_paths(&self, config: &RunnerConfig) -> Vec<PathBuf> {
        let mut out = vec![self.runner_exe_copy_path(config)];
        if config.kind().is_primary() {
            for profile in RunnerBuildProfile::ALL {
                let p = self.runner_exe_copy_path_for(config, profile);
                if !out.contains(&p) {
                    out.push(p);
                }
            }
        }
        out.extend(self.legacy_flat_named_exe_copy_path(config));
        out
    }

    /// Path to the runner npm project root (parent of src-tauri).
    ///
    /// Absolute whenever the parent exists on disk: `canonicalize` fails on a
    /// path that does not, and the path is then returned as given. A project
    /// dir of `.` has the parent `""`, so it returns `""`, and every slot, LKG
    /// and target path built on it resolves against the working directory.
    ///
    /// When the supervisor was launched with a relative `--project-dir`
    /// (e.g. `../qontinui-runner/src-tauri`), the parent resolves to
    /// `../qontinui-runner` — still relative. If that relative path is later
    /// passed to cargo via `CARGO_TARGET_DIR`, cargo resolves it from its own
    /// CWD (`src-tauri`), producing a double-nested path like
    /// `qontinui-runner/qontinui-runner/target-pool/slot-0/`. The
    /// `canonicalize()` call prevents this by expanding to an absolute path at
    /// the first call site.
    ///
    /// On Windows, `std::fs::canonicalize` returns verbatim paths with the
    /// `\\?\` UNC prefix. Third-party build scripts (notably `libusb1-sys`)
    /// panic when that prefix appears in `CARGO_TARGET_DIR`. Strip it so
    /// the returned path is a plain absolute Windows path.
    pub fn runner_npm_dir(&self) -> PathBuf {
        let npm = self
            .project_dir
            .parent()
            .unwrap_or(&self.project_dir)
            .to_path_buf();
        let canonical = npm.canonicalize().unwrap_or(npm);
        strip_verbatim_prefix(canonical)
    }
}

/// Strip Windows' `\\?\` verbatim prefix from a path when it represents a
/// simple absolute path (drive-letter root, no reserved characters). Returns
/// the input unchanged on non-Windows platforms or when the prefix is
/// genuinely needed (UNC paths, long paths where short form would collide).
#[cfg(windows)]
fn strip_verbatim_prefix(path: PathBuf) -> PathBuf {
    const VERBATIM: &str = r"\\?\";
    const VERBATIM_UNC: &str = r"\\?\UNC\";
    match path.to_str() {
        // UNC (`\\?\UNC\server\share\...`) MUST keep the prefix — stripping
        // it yields `UNC\...` which isn't a valid path.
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

/// A config over a fresh, EMPTY runner tree in a tempdir: no build slot, no LKG
/// and no workspace-default exe, so a runner start fails at exe resolution
/// wherever the test process runs and whatever its environment holds. Hold the
/// returned `TempDir` for the test's lifetime. A relative project dir (`.`)
/// resolves those candidates against the working directory instead, which
/// [`AmbientTargetDir::Ignore`] does not touch: a test binary run from a runner
/// checkout would find that checkout's slot exe and start it. That is the
/// incident class of coord finding 46f09ce5, which went through
/// `CARGO_TARGET_DIR`.
///
/// Its per-user dirs are [`AmbientUserDirs::At`] `<tempdir>/user-dirs`, so a
/// start that gets past exe resolution (a stub) writes its instance root and
/// ledger row there, and its teardown removes them from there.
#[cfg(test)]
pub(crate) fn config_over_an_empty_runner_tree() -> (SupervisorConfig, tempfile::TempDir) {
    let root = tempfile::TempDir::new().expect("tempdir");
    let src_tauri = root.path().join("qontinui-runner").join("src-tauri");
    std::fs::create_dir_all(&src_tauri).expect("mkdir src-tauri");
    let project_dir = src_tauri.to_string_lossy().into_owned();
    let mut config = SupervisorConfig::from_args(CliArgs::parse_from([
        "test",
        "--project-dir",
        project_dir.as_str(),
    ]));
    config.ambient_user_dirs = AmbientUserDirs::At(root.path().join("user-dirs"));
    (config, root)
}

#[cfg(test)]
mod tests {
    use super::*;

    // --- Handoff graceful wait ---

    /// The handoff wait must outlast the runner's own hard exit, or the
    /// supervisor's PID kill can end a handoff teardown that is still inside
    /// its budget — killing the panes the caller asked to keep. And it must be
    /// strictly longer than the default wait, or the handoff mode changes
    /// nothing.
    #[test]
    fn handoff_wait_clears_the_runner_force_exit_budget() {
        const {
            assert!(RUNNER_HANDOFF_GRACEFUL_STOP_TIMEOUT_MS > RUNNER_TEARDOWN_FORCE_EXIT_BUDGET_MS);
            assert!(RUNNER_HANDOFF_GRACEFUL_STOP_TIMEOUT_MS > RUNNER_GRACEFUL_STOP_TIMEOUT_MS);
        }
    }

    // --- Serving-restart threshold ---

    #[test]
    fn serving_restart_after_defaults_and_never_silently_disarms() {
        assert_eq!(
            parse_serving_restart_after(None),
            DEFAULT_SERVING_RESTART_AFTER_SECS
        );
        // Unreadable knob → default, never "off" and never "immediately".
        for junk in ["", "  ", "abc", "-1", "12.5", "1e6"] {
            assert_eq!(
                parse_serving_restart_after(Some(junk.to_string())),
                DEFAULT_SERVING_RESTART_AFTER_SECS,
                "{junk:?} must fall back to the default"
            );
        }
    }

    #[test]
    fn serving_restart_after_clamps_to_the_escalation_plus_probe_floor() {
        // `0` is NOT a disable — the off-switch is a separate env var. It
        // clamps UP to the floor, which sits above
        // UNRESPONSIVE_ESCALATION_TICKS*2s + READINESS_TIMEOUT = 45s.
        assert_eq!(parse_serving_restart_after(Some("0".to_string())), 60);
        assert_eq!(parse_serving_restart_after(Some("1".to_string())), 60);
        assert_eq!(parse_serving_restart_after(Some("45".to_string())), 60);
        assert_eq!(parse_serving_restart_after(Some("60".to_string())), 60);
        assert_eq!(parse_serving_restart_after(Some(" 900 ".to_string())), 900);
        assert_eq!(
            parse_serving_restart_after(Some("999999".to_string())),
            24 * 60 * 60
        );
    }

    // --- Temp-runner max-age bound ---

    /// Missing or unreadable knob → the default bound, never "disabled".
    /// An unparseable value silently turning the safety bound off is the
    /// failure mode worth pinning (`silent-empty-is-unknown`).
    #[test]
    fn temp_runner_max_age_defaults_to_24h_and_never_silently_disables() {
        let want = std::time::Duration::from_secs(DEFAULT_TEMP_RUNNER_MAX_AGE_SECS);
        assert_eq!(parse_temp_runner_max_age(None), Some(want));
        for junk in ["", "  ", "abc", "-1", "12.5", "1e6"] {
            assert_eq!(
                parse_temp_runner_max_age(Some(junk.to_string())),
                Some(want),
                "unparseable {junk:?} must fall back to the default bound, not disable it"
            );
        }
        assert_eq!(DEFAULT_TEMP_RUNNER_MAX_AGE_SECS, 86_400);
    }

    /// `0` is the explicit off-switch — the one way to get `None`.
    #[test]
    fn temp_runner_max_age_zero_disables_the_bound() {
        assert_eq!(parse_temp_runner_max_age(Some("0".to_string())), None);
        assert_eq!(parse_temp_runner_max_age(Some(" 0 ".to_string())), None);
    }

    /// Clamped to [1 hour, 7 days]. The floor sits ABOVE the measured cold
    /// `spawn-test {rebuild:true}` ceiling (2382s and 2974s observed — the same
    /// evidence behind `DEFAULT_BUILD_TIMEOUT_SECS = 5400`), so no legal
    /// setting can reap a runner that has only just finished building.
    #[test]
    fn temp_runner_max_age_clamps_to_a_safe_range() {
        assert_eq!(
            parse_temp_runner_max_age(Some("1".to_string())),
            Some(std::time::Duration::from_secs(3600))
        );
        assert_eq!(
            parse_temp_runner_max_age(Some("3599".to_string())),
            Some(std::time::Duration::from_secs(3600))
        );
        assert_eq!(
            parse_temp_runner_max_age(Some("7200".to_string())),
            Some(std::time::Duration::from_secs(7200))
        );
        assert_eq!(
            parse_temp_runner_max_age(Some(u64::MAX.to_string())),
            Some(std::time::Duration::from_secs(7 * 24 * 60 * 60))
        );
    }

    /// The floor must clear the slowest cold build the repo has measured,
    /// otherwise a legal setting reaps a runner the moment it finishes
    /// building. Tied to `DEFAULT_BUILD_TIMEOUT_SECS` so raising the build
    /// timeout without revisiting this floor fails here.
    #[test]
    fn temp_runner_max_age_floor_clears_the_observed_cold_build() {
        const OBSERVED_COLD_BUILD_SECS: u64 = 2974;
        let floor = parse_temp_runner_max_age(Some("1".to_string()))
            .expect("a non-zero setting must yield a bound");
        assert!(
            floor.as_secs() > OBSERVED_COLD_BUILD_SECS,
            "the max-age floor ({}s) must exceed the slowest observed cold \
             `spawn-test {{rebuild:true}}` ({OBSERVED_COLD_BUILD_SECS}s), or an operator can \
             legally configure a bound that reaps a runner right after it builds",
            floor.as_secs()
        );
    }

    // --- Port constant tests ---

    #[test]
    fn test_default_supervisor_port() {
        assert_eq!(DEFAULT_SUPERVISOR_PORT, 9875);
    }

    #[test]
    fn test_runner_api_port() {
        assert_eq!(RUNNER_API_PORT, 9876);
    }

    #[test]
    fn test_expo_port() {
        assert_eq!(EXPO_PORT, 8081);
    }

    // --- Process constant tests ---

    #[test]
    fn test_build_watchdog_defaults() {
        // The no-progress budget is what actually ends a wedged build: 20
        // minutes of NO cargo output and NO new artifact. It must stay well
        // under the absolute backstop, or the backstop becomes the de-facto
        // wall-clock cap this design exists to remove.
        assert_eq!(DEFAULT_BUILD_NO_PROGRESS_SECS, 1200);
        assert_eq!(DEFAULT_BUILD_ABSOLUTE_TIMEOUT_SECS, 21600);
        // Ordering + headroom expressed with `min`/`max` rather than a bare
        // `assert!(A < B)`: the latter is a constant expression, which clippy
        // (correctly) flags as an assertion that can never fail at runtime.
        assert_eq!(
            DEFAULT_BUILD_NO_PROGRESS_SECS.min(DEFAULT_BUILD_ABSOLUTE_TIMEOUT_SECS),
            DEFAULT_BUILD_NO_PROGRESS_SECS,
            "the no-progress budget must be the tighter of the two budgets"
        );
        // The absolute backstop must clear the slowest observed real build
        // (2974s on this box) by a wide margin — it is a backstop, not a cap.
        assert_eq!(
            DEFAULT_BUILD_ABSOLUTE_TIMEOUT_SECS.max(4 * 2974),
            DEFAULT_BUILD_ABSOLUTE_TIMEOUT_SECS,
            "the absolute backstop must sit far above the slowest real build"
        );
    }

    #[test]
    fn test_build_watchdog_defaults_are_within_their_clamps() {
        // Each default must survive its own clamp, or the resolver would
        // silently return something other than the declared default.
        assert!((60..=7200).contains(&DEFAULT_BUILD_NO_PROGRESS_SECS));
        assert!((300..=86400).contains(&DEFAULT_BUILD_ABSOLUTE_TIMEOUT_SECS));
    }

    #[test]
    fn test_memory_guard_defaults() {
        // These are literals, and a literal is all this test can honestly
        // assert: it cannot see `cargo-guard.sh` or the runner's `ci_node`, so
        // it must not claim to pin them. (The comment here used to say it
        // mirrored both — and `ci_node`'s floor is 4, not 5, which nothing
        // detected because nothing could. Converging that lane is the runner's
        // half of §A3 of plan
        // `2026-08-02-fleet-resource-telemetry-and-ci-allocation`.)
        //
        // What IS pinned in-repo is the QUANTITY, by
        // `memory_guard_floor_and_published_sample_read_one_field` below.
        assert_eq!(DEFAULT_MIN_FREE_RAM_GB, 5);
        assert_eq!(DEFAULT_MEM_WAIT_MAX_SECS, 900);
        // Same honesty applies to the physical floor: this is a literal, and a
        // literal is all it asserts. It does NOT pin `cargo-guard.sh`'s
        // `MIN_FREE_PHYS_GB`, which happens to be 3 for the same measurements
        // and which nothing here can read.
        assert_eq!(DEFAULT_MIN_FREE_PHYS_GB, 3);
    }

    #[test]
    fn the_physical_floor_is_reachable_at_this_boxs_measured_idle() {
        // A REAL invariant, not a restated literal: an unreachable floor
        // protects nothing. `check_ram_guard` sleeps up to
        // `DEFAULT_MEM_WAIT_MAX_SECS` and then builds ANYWAY, so a floor above
        // the band the box idles in converts every build into a full-window
        // delay followed by the same build. Measured on the MSI box
        // 2026-08-29: idles at 4.9-8.8 GB free physical, died at 0.36-0.63 GB.
        // The floor must sit strictly inside that gap, at both ends.
        //
        // Both are `const` assertions on purpose: they are decidable at compile
        // time, so a future edit to the floor fails the BUILD rather than
        // waiting for someone to run the suite.
        const MEASURED_DEATH_BAND_CEILING_GB: u64 = 1; // 0.36-0.63 rounds under 1
        const MEASURED_IDLE_FLOOR_GB: u64 = 4; // 4.9 at the low end
        const {
            assert!(
                DEFAULT_MIN_FREE_PHYS_GB > MEASURED_DEATH_BAND_CEILING_GB,
                "the physical floor must clear the band where builds actually died"
            );
        }
        const {
            assert!(
                DEFAULT_MIN_FREE_PHYS_GB <= MEASURED_IDLE_FLOOR_GB,
                "the physical floor must be reachable at this box's measured idle, or \
                 every build eats the whole mem_wait_max window and then builds anyway"
            );
        }
    }

    #[test]
    fn the_physical_probe_is_windows_only_and_paired_with_its_total() {
        // The observable in-repo invariant for the new arm. Two halves:
        //
        // 1. Availability and total agree about whether this platform answers
        //    at all — a reading with no denominator cannot be rendered as
        //    "0.61 of 31.71 GB", which is the whole point of the pair.
        // 2. Off Windows the arm is INERT BY DESIGN, not broken: there
        //    `available_commit_bytes` already reads MemAvailable (physical
        //    available), so a second probe would apply two floors to one
        //    quantity. `None` there is the correct answer, and the guard's
        //    fail-open contract turns it into "this arm contributes nothing".
        let avail = crate::build_monitor::available_phys_bytes();
        let total = crate::build_monitor::total_phys_bytes();
        assert_eq!(
            avail.is_some(),
            total.is_some(),
            "the physical reading and its ceiling must come from the same probe"
        );
        if cfg!(windows) {
            assert!(
                avail.is_some(),
                "on Windows the physical probe must answer — a silently-None probe \
                 disarms this arm on exactly the box it exists to protect"
            );
        } else {
            assert!(
                avail.is_none(),
                "off Windows this arm must stay inert; available_commit_bytes already \
                 reads physical-available there"
            );
        }
    }

    #[test]
    fn memory_guard_floor_and_published_sample_read_one_field() {
        // The observable invariant this repo CAN assert: the floor
        // `check_ram_guard` enforces and the `commit_available_bytes` field
        // published in every resource sample are the same probe, not two
        // measurements that happen to agree today. A lane that drifted onto
        // physical-available memory (which on Windows is a different number
        // entirely) would fail here instead of silently rendering a headroom
        // figure no guard enforces.
        let guard_probe = crate::build_monitor::available_commit_bytes();
        let published = crate::footprint::memory_snapshot();
        assert_eq!(
            guard_probe.is_some(),
            published.commit_available_bytes.is_some(),
            "the guard's probe and the published sample field must be the same probe"
        );
        // Windows commit-available and physical-available are DIFFERENT
        // numbers, so the published pair must not collapse into one field:
        // that collapse is precisely how a lane drifts onto the wrong quantity
        // without anything noticing. (Values are not compared across the two
        // probes — a live counter moves between reads and that would flake;
        // what is pinned is that both fields exist and are sourced separately.)
        //
        // Physical-available is published too, but as its OWN named field — the
        // point of A3 is that a divergence is visible, not that it is erased.
        assert!(
            published.mem_available_bytes.is_some(),
            "mem_available_bytes must be published alongside, under its own name"
        );
    }

    #[test]
    fn test_memory_guard_resolvers_fall_back_to_defaults() {
        // A test driving a real build switches these floors off while it holds
        // this lock; reading them here without it would race that window.
        let _env = crate::test_env::BUILD_GUARD_ENV.blocking_lock();
        // Only assert the no-override path when the env is genuinely unset —
        // asserting unconditionally would fail for an operator who has set a
        // per-machine override, and reading an absent var as "default" is the
        // silent-empty-is-unknown trap.
        if std::env::var(MIN_FREE_RAM_GB_ENV).is_err() {
            assert_eq!(min_free_ram_gb(), DEFAULT_MIN_FREE_RAM_GB);
        }
        if std::env::var(MEM_WAIT_MAX_SECS_ENV).is_err() {
            assert_eq!(mem_wait_max_secs(), DEFAULT_MEM_WAIT_MAX_SECS);
        }
        if std::env::var(MIN_FREE_PHYS_GB_ENV).is_err() {
            assert_eq!(min_free_phys_gb(), DEFAULT_MIN_FREE_PHYS_GB);
        }
    }

    #[test]
    fn test_build_watchdog_budgets_resolve() {
        // No env override in unit-test env → returns the default.
        // (Resolved values are memoized; this still exercises the parse path.)
        assert!((60..=7200).contains(&build_no_progress_timeout_secs()));
        assert!((300..=86400).contains(&build_absolute_timeout_secs()));
    }

    #[test]
    fn test_env_secs_or_clamps_and_falls_back() {
        // Unset → default.
        assert_eq!(
            env_secs_or("QONTINUI_SUPERVISOR_NO_SUCH_VAR_FOR_TESTS", 42, 1, 100),
            42
        );
    }

    // --- AI_MODELS tests ---

    #[test]
    fn test_ai_models_has_expected_count() {
        assert_eq!(AI_MODELS.len(), 4);
    }

    #[test]
    fn test_ai_models_contains_claude_opus() {
        assert!(AI_MODELS
            .iter()
            .any(|(provider, key, _, _)| *provider == "claude" && *key == "opus"));
    }

    #[test]
    fn test_ai_models_contains_claude_sonnet() {
        assert!(AI_MODELS
            .iter()
            .any(|(provider, key, _, _)| *provider == "claude" && *key == "sonnet"));
    }

    #[test]
    fn test_ai_models_contains_gemini_flash() {
        assert!(AI_MODELS
            .iter()
            .any(|(provider, key, _, _)| *provider == "gemini" && *key == "flash"));
    }

    #[test]
    fn test_ai_models_contains_gemini_pro() {
        assert!(AI_MODELS
            .iter()
            .any(|(provider, key, _, _)| *provider == "gemini" && *key == "pro"));
    }

    #[test]
    fn test_ai_models_all_have_model_ids() {
        for (_, _, model_id, _) in AI_MODELS {
            assert!(!model_id.is_empty(), "Model ID should not be empty");
        }
    }

    #[cfg(windows)]
    #[test]
    fn test_strip_verbatim_prefix_plain_drive_path() {
        let p = PathBuf::from(r"\\?\D:\qontinui-root\qontinui-runner");
        assert_eq!(
            strip_verbatim_prefix(p),
            PathBuf::from(r"D:\qontinui-root\qontinui-runner"),
        );
    }

    #[cfg(windows)]
    #[test]
    fn test_strip_verbatim_prefix_preserves_unc() {
        let p = PathBuf::from(r"\\?\UNC\server\share\dir");
        assert_eq!(strip_verbatim_prefix(p.clone()), p);
    }

    #[cfg(windows)]
    #[test]
    fn test_strip_verbatim_prefix_no_prefix_unchanged() {
        let p = PathBuf::from(r"D:\some\path");
        assert_eq!(strip_verbatim_prefix(p.clone()), p);
    }

    #[test]
    fn test_ai_models_all_have_display_names() {
        for (_, _, _, display_name) in AI_MODELS {
            assert!(!display_name.is_empty(), "Display name should not be empty");
        }
    }

    // --- SupervisorConfig tests ---

    fn make_test_args(watchdog: bool, auto_start: bool) -> CliArgs {
        CliArgs {
            project_dir: PathBuf::from("/tmp/qontinui-runner/src-tauri"),
            watchdog,
            auto_start,
            log_file: None,
            log_dir: None,
            port: DEFAULT_SUPERVISOR_PORT,
            auto_debug: false,
            expo_dir: None,
            no_prewarm: false,
            no_webview: false,
            temp_runner_display: None,
            // Explicit, so an ambient QONTINUI_SUPERVISOR_PRIMARY_BUILD_PROFILE
            // cannot change what these fixtures resolve.
            primary_build_profile: Some(RunnerBuildProfile::ReleaseChecked),
        }
    }

    #[test]
    fn test_from_args_basic() {
        let args = make_test_args(false, false);
        let config = SupervisorConfig::from_args(args);
        assert_eq!(
            config.project_dir,
            PathBuf::from("/tmp/qontinui-runner/src-tauri")
        );
        assert!(!config.watchdog_enabled_at_start);
        assert!(!config.auto_start);
        assert!(!config.auto_debug);
        assert_eq!(config.port, DEFAULT_SUPERVISOR_PORT);
        assert_eq!(config.expo_port, EXPO_PORT);
        assert!(config.expo_dir.is_none());
        // Default single primary runner
        assert_eq!(config.runners.len(), 1);
        assert_eq!(config.runners[0].id, "primary");
        assert!(config.runners[0].kind().is_primary());
    }

    #[test]
    fn temp_runner_display_flag_wins_and_blank_is_unset() {
        assert_eq!(
            resolve_temp_runner_display(Some(":1".into()), Some(":0".into())),
            Some(":1".to_string())
        );
        assert_eq!(
            resolve_temp_runner_display(None, Some(" :0 ".into())),
            Some(":0".to_string())
        );
        assert_eq!(
            resolve_temp_runner_display(Some("  ".into()), Some(":0".into())),
            Some(":0".to_string())
        );
        assert_eq!(resolve_temp_runner_display(Some(String::new()), None), None);
        assert_eq!(resolve_temp_runner_display(None, None), None);
    }

    #[test]
    fn test_from_args_watchdog_implies_auto_start() {
        let args = make_test_args(true, false);
        let config = SupervisorConfig::from_args(args);
        assert!(config.watchdog_enabled_at_start);
        assert!(config.auto_start, "watchdog should imply auto_start");
    }

    #[test]
    fn test_from_args_auto_start_without_watchdog() {
        let args = make_test_args(false, true);
        let config = SupervisorConfig::from_args(args);
        assert!(!config.watchdog_enabled_at_start);
        assert!(config.auto_start);
    }

    #[test]
    fn test_runner_exe_path() {
        let args = make_test_args(false, false);
        let config = SupervisorConfig::from_args(args);
        let exe_path = config.runner_exe_path(RunnerBuildProfile::Dev);
        assert!(exe_path.ends_with(format!("target/debug/{}", RUNNER_BIN_NAME)));
        let rc = config.runner_exe_path(RunnerBuildProfile::ReleaseChecked);
        assert!(rc.ends_with(format!("target/release-checked/{}", RUNNER_BIN_NAME)));
    }

    /// Phase 5 (plan 2026-10-19-primary-runner-is-a-debug-build-and-nothing-shows-it):
    /// every path the primary's profile reaches, asserted as a LITERAL suffix.
    #[test]
    fn primary_and_lkg_paths_are_per_profile_and_slots_stay_debug() {
        let config = SupervisorConfig::from_args(make_test_args(false, false));
        let npm = config.runner_npm_dir();
        let rel = |p: PathBuf| {
            p.strip_prefix(&npm)
                .expect("under the runner npm dir")
                .to_string_lossy()
                .replace('\\', "/")
        };
        let exe = RUNNER_BIN_NAME;
        assert_eq!(rel(config.primary_target_dir()), "target-pool/primary");
        assert_eq!(
            rel(config.primary_exe_path(RunnerBuildProfile::ReleaseChecked)),
            format!("target-pool/primary/release-checked/{exe}")
        );
        assert_eq!(
            rel(config.runner_exe_path_for_slot(0)),
            format!("target-pool/slot-0/debug/{exe}")
        );
        assert_eq!(
            rel(config.lkg_exe_path(RunnerBuildProfile::ReleaseChecked)),
            format!("target-pool/lkg/release-checked/{exe}")
        );
        assert_eq!(
            rel(config.lkg_metadata_path(RunnerBuildProfile::Dev)),
            "target-pool/lkg/debug/lkg.json"
        );
        assert_eq!(
            rel(config.legacy_lkg_metadata_path()),
            "target-pool/lkg/lkg.json"
        );
        assert_eq!(
            rel(config.legacy_lkg_exe_path()),
            format!("target-pool/lkg/{exe}")
        );
    }

    #[test]
    fn runner_profile_is_the_configured_one_for_the_primary_only() {
        let mut config = SupervisorConfig::from_args(make_test_args(false, false));
        let primary = RunnerConfig::test_primary();
        let mut temp = RunnerConfig::test_primary();
        temp.id = "test-abc".to_string();
        temp.kind = RunnerKind::Temp {
            id: "test-abc".to_string(),
        };
        assert_eq!(
            config.runner_profile(&primary),
            RunnerBuildProfile::ReleaseChecked
        );
        assert_eq!(config.runner_profile(&temp), RunnerBuildProfile::Dev);
        config.primary_build_profile =
            crate::build_profile::PrimaryBuildProfile::resolve(Some(RunnerBuildProfile::Dev), None);
        assert_eq!(config.runner_profile(&primary), RunnerBuildProfile::Dev);
    }

    /// The primary's copy follows its profile, and its identity set covers
    /// EVERY profile dir so a primary started from `target/debug/` before the
    /// switch is still recognised as the operator's.
    #[test]
    fn primary_copy_path_follows_the_profile_and_identity_covers_both() {
        let mut config = SupervisorConfig::from_args(make_test_args(false, false));
        let target = config.runner_npm_dir().join("target");
        let primary = RunnerConfig::test_primary();
        let name = format!("qontinui-runner-primary{}", std::env::consts::EXE_SUFFIX);
        let rc_copy = target.join("release-checked").join(&name);
        let dev_copy = target.join("debug").join(&name);
        assert_eq!(config.runner_exe_copy_path(&primary), rc_copy);
        assert_eq!(
            config.runner_exe_identity_paths(&primary),
            vec![rc_copy.clone(), dev_copy.clone()]
        );
        config.primary_build_profile =
            crate::build_profile::PrimaryBuildProfile::resolve(Some(RunnerBuildProfile::Dev), None);
        assert_eq!(config.runner_exe_copy_path(&primary), dev_copy);
        assert_eq!(
            config.runner_exe_identity_paths(&primary),
            vec![dev_copy, rc_copy]
        );
        // A temp runner's identity is its one dev-built copy.
        let mut temp = RunnerConfig::test_primary();
        temp.id = "test-abc".to_string();
        temp.port = 9877;
        temp.kind = RunnerKind::Temp {
            id: "test-abc".to_string(),
        };
        assert_eq!(
            config.runner_exe_identity_paths(&temp),
            vec![target
                .join("debug")
                .join("runners")
                .join("qontinui-runner-test-9877")
                .join(RUNNER_BIN_NAME)]
        );
    }

    /// S-2: `Temp` and `Named` copies each get their own port-pooled
    /// directory under `target/debug/runners/`, so the sidecars deployed
    /// beside them never land in the shared `target/debug/`. `Primary` keeps
    /// its flat id-named copy.
    #[test]
    fn exe_copy_path_is_per_runner_dir_for_temp_and_named_only() {
        let config = SupervisorConfig::from_args(make_test_args(false, false));
        let debug = config.runner_npm_dir().join("target").join("debug");

        let mut temp = RunnerConfig::test_primary();
        temp.id = "test-abc".to_string();
        temp.port = 9877;
        temp.kind = RunnerKind::Temp {
            id: "test-abc".to_string(),
        };
        let temp_dir = debug.join("runners").join("qontinui-runner-test-9877");
        assert_eq!(config.runner_exe_copy_dir(&temp), Some(temp_dir.clone()));
        assert_eq!(
            config.runner_exe_copy_path(&temp),
            temp_dir.join(RUNNER_BIN_NAME)
        );

        let mut named = RunnerConfig::test_primary();
        named.id = "named-9880-x".to_string();
        named.port = 9880;
        named.kind = RunnerKind::Named {
            name: "feat".to_string(),
        };
        assert_eq!(
            config.runner_exe_copy_path(&named),
            debug
                .join("runners")
                .join("qontinui-runner-named-9880")
                .join(RUNNER_BIN_NAME)
        );

        // The default primary is release-checked, so its flat copy is under
        // `target/release-checked/` (see the profile tests below).
        let primary = RunnerConfig::test_primary();
        assert_eq!(config.runner_exe_copy_dir(&primary), None);
        assert_eq!(
            config.runner_exe_copy_path(&primary),
            config
                .runner_npm_dir()
                .join("target")
                .join("release-checked")
                .join(format!(
                    "qontinui-runner-primary{}",
                    std::env::consts::EXE_SUFFIX
                ))
        );
    }

    // --- Cargo target-dir precedence (the stale-exe defect) ---
    //
    // Every case drives the pure core with injected inputs: no env mutation
    // (which races other tests in the same process) and no filesystem.

    fn cwd() -> PathBuf {
        PathBuf::from("/ws/qontinui-runner/src-tauri")
    }
    fn ws_root() -> PathBuf {
        PathBuf::from("/ws/qontinui-runner")
    }

    #[test]
    fn cargo_target_dir_env_wins_over_the_workspace_default() {
        // The measured defect: the fleet exports CARGO_TARGET_DIR at
        // `<runner>/src-tauri/target` and cargo writes there, while the old
        // resolution read `<runner>/target` and found a 54-day-old exe.
        let env = "/ws/qontinui-runner/src-tauri/target";
        let candidates = target_dir_candidates(&cwd(), &ws_root(), Some(env), None);
        assert_eq!(candidates[0].0, TargetDirSource::CargoTargetDirEnv);
        assert_eq!(candidates[0].1, PathBuf::from(env));
        // The default is still present as the last-resort candidate.
        assert_eq!(
            candidates.last().unwrap(),
            &(
                TargetDirSource::WorkspaceDefault,
                PathBuf::from("/ws/qontinui-runner/target")
            )
        );
    }

    #[test]
    fn a_test_build_resolves_no_runner_exe_through_the_ambient_target_dir() {
        // Whatever this process's CARGO_TARGET_DIR or a config file above the
        // checkout says, a test's config never consults them: the developer's
        // environment must not hand a test a real runner exe to start.
        let config = SupervisorConfig::from_args(make_test_args(false, false));
        assert_eq!(config.ambient_target_dir, AmbientTargetDir::Ignore);
        let candidates = config
            .runner_target_dir_candidates_with(|| panic!("a test build read CARGO_TARGET_DIR"));
        assert_eq!(
            candidates,
            vec![(
                TargetDirSource::WorkspaceDefault,
                config.runner_npm_dir().join("target")
            )]
        );
    }

    #[test]
    fn ignoring_the_ambient_target_dir_drops_the_cargo_target_dir_rung() {
        // The environment is passed in, so this holds wherever the suite runs,
        // CI included, where CARGO_TARGET_DIR is unset. `Read` takes the rung;
        // `Ignore` never even reads it.
        let mut config = SupervisorConfig::from_args(make_test_args(false, false));

        config.ambient_target_dir = AmbientTargetDir::Read;
        let read = config.runner_target_dir_candidates_with(|| Some("elsewhere".to_string()));
        assert_eq!(read[0].0, TargetDirSource::CargoTargetDirEnv, "{read:?}");
        assert!(read[0].1.ends_with("elsewhere"), "{read:?}");

        config.ambient_target_dir = AmbientTargetDir::Ignore;
        let ignored = config.runner_target_dir_candidates_with(|| panic!("Ignore read the env"));
        assert_eq!(ignored.len(), 1, "{ignored:?}");
        assert_eq!(ignored[0].0, TargetDirSource::WorkspaceDefault);
    }

    #[test]
    fn ignoring_the_ambient_target_dir_drops_the_cargo_config_rung() {
        // The same checkout under a config file that names a target dir: `Read`
        // takes that rung, `Ignore` does not. A file rather than the
        // environment, so the test sets no process-global state.
        let tmp = tempfile::tempdir().unwrap();
        let src_tauri = tmp.path().join("qontinui-runner").join("src-tauri");
        std::fs::create_dir_all(&src_tauri).unwrap();
        std::fs::create_dir_all(tmp.path().join(".cargo")).unwrap();
        std::fs::write(
            tmp.path().join(".cargo").join("config.toml"),
            "[build]\ntarget-dir = \"shared-target\"\n",
        )
        .unwrap();
        let mut config = SupervisorConfig::from_args(make_test_args(false, false));
        config.project_dir = src_tauri;

        config.ambient_target_dir = AmbientTargetDir::Read;
        let read = config.runner_target_dir_candidates();
        assert!(
            read.iter()
                .any(|(src, _)| *src == TargetDirSource::CargoConfigBuildTargetDir),
            "{read:?}"
        );

        config.ambient_target_dir = AmbientTargetDir::Ignore;
        let ignored = config.runner_target_dir_candidates();
        assert_eq!(ignored.len(), 1, "{ignored:?}");
        assert_eq!(ignored[0].0, TargetDirSource::WorkspaceDefault);
    }

    /// Every `.rs` file under this crate's `src/` and `tests/`. A directory
    /// that cannot be listed panics rather than being skipped: a silent skip
    /// would let the scan below rot into a no-op.
    fn crate_sources() -> Vec<PathBuf> {
        let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
        let mut out = Vec::new();
        let mut stack = vec![manifest.join("src"), manifest.join("tests")];
        while let Some(dir) = stack.pop() {
            let entries =
                std::fs::read_dir(&dir).unwrap_or_else(|e| panic!("cannot list {dir:?}: {e}"));
            for entry in entries {
                let path = entry
                    .unwrap_or_else(|e| panic!("cannot read an entry of {dir:?}: {e}"))
                    .path();
                if path.is_dir() {
                    stack.push(path);
                } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
                    out.push(path);
                }
            }
        }
        out
    }

    /// The spellings of a test config rooted at the working directory, with
    /// whitespace removed. Built here rather than written out, so this file
    /// never contains them.
    fn working_directory_needles() -> Vec<String> {
        let (dot, empty) = (".", "");
        let mut needles = vec![
            format!("\"--project-dir\",\"{dot}\""),
            format!("\"--project-dir\",\"{dot}/\""),
            format!("\"--project-dir={dot}\""),
            format!("\"-p\",\"{dot}\""),
            format!("\"-p{dot}\""),
        ];
        let values = [
            format!("PathBuf::from(\"{dot}\")"),
            format!("std::path::PathBuf::from(\"{dot}\")"),
            "PathBuf::new()".to_string(),
            "std::path::PathBuf::new()".to_string(),
            format!("\"{dot}\".into()"),
            format!("\"{empty}\".into()"),
        ];
        // A struct-literal field, and an assignment (`config.project_dir = …`).
        for bind in ["project_dir:", "project_dir="] {
            needles.extend(values.iter().map(|value| format!("{bind}{value}")));
        }
        needles
    }

    /// A `from_args` call, whitespace removed. An integration test links the
    /// library without `cfg(test)`, so this call hands it every ambient `Read`.
    fn from_args_needle() -> Vec<String> {
        vec!["::from_args(".to_string()]
    }

    /// Source text with its whitespace removed, so a call split across lines
    /// matches the same needle as one written on a single line, plus the line
    /// each kept byte came from, so a match is reported where it is.
    struct Squeezed {
        text: String,
        lines: Vec<usize>,
    }

    impl Squeezed {
        fn new(source: &str) -> Self {
            let mut text = String::with_capacity(source.len());
            let mut lines = Vec::with_capacity(source.len());
            for (idx, line) in source.lines().enumerate() {
                for c in line.chars().filter(|c| !c.is_whitespace()) {
                    text.push(c);
                    lines.extend(std::iter::repeat_n(idx + 1, c.len_utf8()));
                }
            }
            Self { text, lines }
        }

        /// The line of every match of any needle, in source order.
        fn lines_matching(&self, needles: &[String]) -> Vec<usize> {
            let mut at: Vec<usize> = needles
                .iter()
                .flat_map(|n| self.text.match_indices(n.as_str()).map(|(i, _)| i))
                .collect();
            at.sort_unstable();
            at.into_iter().map(|i| self.lines[i]).collect()
        }
    }

    #[test]
    fn the_working_directory_scan_flags_each_spelling_and_nothing_else() {
        // The needles prove nothing unless they match real source, so each
        // one is checked against a sample written the way a test would write
        // it, with its whitespace, the split-across-lines form included. The
        // samples are built here for the same reason the needles are, and
        // written out separately from them, so a broken escape in a needle
        // shows up as a needle no sample matches.
        let needles = working_directory_needles();
        let (dot, empty) = (".", "");
        let mut flagged = vec![
            (
                format!(
                    "let a = 1;\nlet args = CliArgs::parse_from([\n    \"test\",\n    \
                     \"--project-dir\",\n    \"{dot}\",\n]);\n"
                ),
                vec![4],
            ),
            (
                format!("CliArgs::parse_from([\"test\", \"--project-dir\", \"{dot}/\"]);\n"),
                vec![1],
            ),
            (
                format!("CliArgs::parse_from([\"test\", \"--project-dir={dot}\"]);\n"),
                vec![1],
            ),
            (
                format!("CliArgs::parse_from([\"test\", \"-p\", \"{dot}\"]);\n"),
                vec![1],
            ),
            (
                format!("CliArgs::parse_from([\"test\", \"-p{dot}\"]);\n"),
                vec![1],
            ),
        ];
        let values = [
            format!("PathBuf::from(\"{dot}\")"),
            format!("std::path::PathBuf::from(\"{dot}\")"),
            "PathBuf::new()".to_string(),
            "std::path::PathBuf::new()".to_string(),
            format!("\"{dot}\".into()"),
            format!("\"{empty}\".into()"),
        ];
        for value in &values {
            flagged.push((
                format!("SupervisorConfig {{\n    project_dir: {value},\n}}\n"),
                vec![2],
            ));
            flagged.push((format!("\n\nconfig.project_dir = {value};\n"), vec![3]));
        }
        for (sample, lines) in &flagged {
            assert_eq!(
                Squeezed::new(sample).lines_matching(&needles),
                *lines,
                "{sample}"
            );
        }
        for needle in &needles {
            assert!(
                flagged
                    .iter()
                    .any(|(sample, _)| Squeezed::new(sample).text.contains(needle.as_str())),
                "no sample exercises the needle {needle}"
            );
        }

        // Near misses are not flagged: the helper's own form, an assignment
        // from a variable, an absolute root, and a `.` that is not a project
        // dir (`symbol_watcher`'s watch roots).
        let clean = format!(
            "let config = SupervisorConfig::from_args(CliArgs::parse_from([\n    \
             \"test\",\n    \"--project-dir\",\n    project_dir.as_str(),\n]));\n\
             config.project_dir = src_tauri;\n\
             SupervisorConfig {{ project_dir: PathBuf::from(\"/tmp/x\") }};\n\
             WatcherConfig::build(vec![PathBuf::from(\"{dot}\")], None);\n"
        );
        assert_eq!(
            Squeezed::new(&clean).lines_matching(&needles),
            Vec::<usize>::new(),
            "{clean}"
        );
    }

    #[test]
    fn no_test_config_is_rooted_at_the_working_directory() {
        // A project dir of `.` resolves the slot, LKG and workspace-default
        // candidates against the working directory (see `runner_npm_dir`),
        // which `AmbientTargetDir::Ignore` does not cover: run from a runner
        // checkout, a test that reaches a runner start finds that checkout's
        // exe and starts it. #253 moved the two states that reach a start onto
        // `config_over_an_empty_runner_tree`; this keeps the pattern from
        // coming back at another. It also holds the half `Ignore` cannot
        // reach: an integration test links the library without `cfg(test)`,
        // so `from_args` gives it `Read`. No file under `tests/` calls it;
        // they build a struct literal that names `Ignore`.
        let needles = working_directory_needles();
        let helper_call = format!("{}()", "config_over_an_empty_runner_tree");
        let tests_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");

        let mut offenders = Vec::new();
        let mut reading_the_ambient_target_dir = Vec::new();
        let mut files_scanned = 0usize;
        let mut integration_files_scanned = 0usize;
        let mut helper_call_sites = 0usize;
        for path in crate_sources() {
            let source = std::fs::read_to_string(&path)
                .unwrap_or_else(|e| panic!("cannot read {path:?}: {e}"));
            files_scanned += 1;
            let squeezed = Squeezed::new(&source);
            helper_call_sites += squeezed.text.matches(helper_call.as_str()).count()
                - squeezed.text.matches(&format!("fn{helper_call}")).count();
            for line in squeezed.lines_matching(&needles) {
                offenders.push(format!("{}:{line}", path.display()));
            }
            if path.starts_with(&tests_dir) {
                integration_files_scanned += 1;
                for line in squeezed.lines_matching(&from_args_needle()) {
                    reading_the_ambient_target_dir.push(format!("{}:{line}", path.display()));
                }
            }
        }

        // Vacuity guards: a scan that read almost nothing, or that missed the
        // integration tests, would pass while asserting nothing about them.
        assert!(
            files_scanned > 20,
            "scanned only {files_scanned} source file(s)"
        );
        assert!(
            integration_files_scanned > 0,
            "scanned no file under tests/ — the scan no longer covers the integration tests"
        );
        assert!(
            helper_call_sites > 0,
            "no test state builds its config through `{helper_call}` — either the scan \
             is broken or the states stopped using it"
        );
        assert!(
            offenders.is_empty(),
            "these test configs use the working directory as the runner project dir; \
             build them with `config::config_over_an_empty_runner_tree` (or another \
             tempdir root) instead:\n  {}",
            offenders.join("\n  ")
        );
        assert!(
            reading_the_ambient_target_dir.is_empty(),
            "these integration tests call `from_args`, which gives them \
             `AmbientTargetDir::Read` (`cfg(test)` is not set for the library they \
             link); build a `SupervisorConfig` literal with \
             `ambient_target_dir: AmbientTargetDir::Ignore` instead:\n  {}",
            reading_the_ambient_target_dir.join("\n  ")
        );
    }

    /// Where `squeezed` initialises or assigns the `ambient_coord` field to an
    /// expression naming the `Read` variant. See [`ambient_read_sites`].
    fn ambient_coord_read_sites(squeezed: &Squeezed) -> Vec<usize> {
        ambient_read_sites(squeezed, "ambient_coord", "AmbientCoord")
    }

    /// Where `squeezed` initialises or assigns `field` to an expression naming the
    /// `Read` variant of `ambient`, however the path is qualified, as byte offsets
    /// into its text. The expression ends at the next `,` or `;`, so `from_args`'
    /// `if cfg!(test) { … } else { … }` counts as one, and a bare mention of the
    /// variant passed as a value (the resolver's own tests) does not.
    fn ambient_read_sites(squeezed: &Squeezed, field: &str, ambient: &str) -> Vec<usize> {
        let read = format!("{ambient}::{}", "Read");
        let mut at = Vec::new();
        for bind in [":", "="] {
            let needle = format!("{field}{bind}");
            for (i, _) in squeezed.text.match_indices(needle.as_str()) {
                let value = &squeezed.text[i + needle.len()..];
                let end = value.find([',', ';']).unwrap_or(value.len());
                if value[..end].contains(read.as_str()) {
                    at.push(i);
                }
            }
        }
        at.sort_unstable();
        at
    }

    /// The byte range of `from_args` in a squeezed `config.rs`.
    fn from_args_span(squeezed: &Squeezed) -> std::ops::Range<usize> {
        let start = squeezed
            .text
            .find("pubfnfrom_args(")
            .expect("config.rs defines from_args");
        let len = squeezed.text[start + 1..]
            .find("pubfn")
            .expect("a function follows from_args");
        start..start + 1 + len
    }

    #[test]
    fn a_test_build_reads_no_ambient_coord() {
        let config = SupervisorConfig::from_args(make_test_args(false, false));
        assert_eq!(config.ambient_coord, AmbientCoord::Ignore);
        assert_eq!(
            crate::coord_client::coord_base_with(
                &config.ambient_coord,
                || panic!("read COORD_HTTP_URL"),
                || panic!("read the profiles file"),
            ),
            None
        );
    }

    #[test]
    fn no_test_config_reads_the_ambient_coord() {
        // `AmbientCoord::Read` in a test config would send that test's mint to
        // whatever the box's `COORD_HTTP_URL` or `profiles.json` names, and its
        // closed window into the ledger the LKG restart guard reads. The one
        // field init that names the variant is `from_args`' production arm.
        let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
        let config_rs = manifest.join("src").join("config.rs");
        let tests_dir = manifest.join("tests");

        // The scan proves nothing unless it matches the forms a config would
        // write. Built here, so this file holds none of them outside `from_args`.
        let (field, read) = ("ambient_coord", format!("AmbientCoord::{}", "Read"));
        for flagged in [
            format!("SupervisorConfig {{\n    {field}: {read},\n}}"),
            format!("SupervisorConfig {{ {field}: crate::config::{read} }};"),
            format!("{field}: qontinui_supervisor::config::{read},"),
            format!("config.{field} = {read};"),
        ] {
            assert_eq!(
                ambient_coord_read_sites(&Squeezed::new(&flagged)).len(),
                1,
                "{flagged}"
            );
        }
        for clean in [
            format!("coord_base_with(&{read}, env, profiles)"),
            format!("{field}: AmbientCoord::Ignore,\nlet a = {read};"),
            format!("{field}: AmbientCoord::At(stub.base.clone()),"),
            format!("pub {field}: AmbientCoord,"),
        ] {
            assert_eq!(
                ambient_coord_read_sites(&Squeezed::new(&clean)),
                Vec::<usize>::new(),
                "{clean}"
            );
        }

        let mut outside_from_args = Vec::new();
        let mut calling_from_args = Vec::new();
        let mut inside_from_args = 0usize;
        let mut files_scanned = 0usize;
        let mut integration_files_scanned = 0usize;
        for path in crate_sources() {
            let source = std::fs::read_to_string(&path)
                .unwrap_or_else(|e| panic!("cannot read {path:?}: {e}"));
            files_scanned += 1;
            let squeezed = Squeezed::new(&source);
            let from_args = (path == config_rs).then(|| from_args_span(&squeezed));
            for at in ambient_coord_read_sites(&squeezed) {
                if from_args.as_ref().is_some_and(|s| s.contains(&at)) {
                    inside_from_args += 1;
                } else {
                    outside_from_args.push(format!("{}:{}", path.display(), squeezed.lines[at]));
                }
            }
            if path.starts_with(&tests_dir) {
                integration_files_scanned += 1;
                for line in squeezed.lines_matching(&from_args_needle()) {
                    calling_from_args.push(format!("{}:{line}", path.display()));
                }
            }
        }

        assert!(
            files_scanned > 20,
            "scanned only {files_scanned} source file(s)"
        );
        assert!(
            integration_files_scanned > 0,
            "scanned no file under tests/ — the scan no longer covers the integration tests"
        );
        assert_eq!(
            inside_from_args, 1,
            "`from_args` must pick the ambient coord for production exactly once"
        );
        assert!(
            outside_from_args.is_empty(),
            "these configs read the ambient coord; name `AmbientCoord::Ignore`, or \
             `AmbientCoord::At` to plant rows:\n  {}",
            outside_from_args.join("\n  ")
        );
        assert!(
            calling_from_args.is_empty(),
            "these integration tests call `from_args`, which gives them the ambient coord \
             (`cfg(test)` is not set for the library they link); build a `SupervisorConfig` \
             literal that names `AmbientCoord::Ignore` instead:\n  {}",
            calling_from_args.join("\n  ")
        );
    }

    /// One spelling of an ambient coord resolution (whitespace removed), and
    /// the exact number of times each sanctioned file may carry it. Every
    /// other file under `src/` and `tests/` must carry it zero times.
    struct CoordNeedle {
        needle: String,
        allowed: Vec<(PathBuf, usize)>,
    }

    /// The spellings of an ambient coord resolution, built here so this file
    /// holds none of them. In order:
    ///
    /// - a string literal of the coord HTTP-URL variable the resolver reads;
    /// - a literal ENDING in the profiles file name, with or without a
    ///   directory before it;
    /// - the profile's coord-URL key as a string literal (a serde rename, a
    ///   JSON key, a projection list);
    /// - a field of that name followed by its colon, whatever its type;
    /// - a literal ending in the generic coord-URL variable suffix, so the
    ///   QONTINUI-prefixed variable and a bare one both match;
    /// - the name of `fleet`'s machine-file reader, called or passed as a
    ///   reader (the box's device identity);
    /// - a path call of the ambient `DeviceSources` constructor (the box's
    ///   seeded JWTs and the primary runner's mint), through the type or
    ///   through `Self`.
    ///
    /// The counts are exact, so a second resolver added to a sanctioned file
    /// fails the scan as surely as one added anywhere else.
    fn ambient_coord_needles() -> Vec<CoordNeedle> {
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let resolver = src.join("coord_client.rs");
        let instance_root = src.join("process").join("instance_root.rs");
        let symbol_watcher = src.join("symbol_watcher");
        let fleet = src.join("fleet.rs");
        let ingest = src.join("dev_action").join("ingest.rs");
        let coord_url = ["coord", "url"].join("_");
        let needle =
            |needle: String, allowed: Vec<(PathBuf, usize)>| CoordNeedle { needle, allowed };
        vec![
            // The one resolver reads the variable.
            needle(
                format!("\"{}\"", ["COORD", "HTTP", "URL"].join("_")),
                vec![(resolver.clone(), 1)],
            ),
            // The resolver joins the path (and names it in two test panics);
            // `instance_root` projects the file into a spawned runner's home,
            // never to resolve a base for the supervisor.
            needle(
                format!("{}\"", ["profiles", "json"].join(".")),
                vec![(resolver.clone(), 3), (instance_root.clone(), 11)],
            ),
            // JSON keys in the resolver's tests; `instance_root`'s projected
            // keys and their tests.
            needle(
                format!("\"{coord_url}\""),
                vec![(resolver.clone(), 2), (instance_root, 5)],
            ),
            // The resolver's profile subset; `symbol_watcher`'s own config.
            needle(
                format!("{coord_url}:"),
                vec![(resolver, 1), (symbol_watcher.join("mod.rs"), 1)],
            ),
            // `symbol_watcher` is a separate CLI subcommand outside the
            // switch, with its own variable (and a test that sets it).
            needle(
                format!("{}\"", ["COORD", "URL"].join("_")),
                vec![
                    (symbol_watcher.join("mod.rs"), 1),
                    (symbol_watcher.join("tests.rs"), 2),
                ],
            ),
            // `fleet`: the definition, `DeviceSources::ambient`'s reader and
            // one doc mention. `dev_action::ingest`: its own private reader
            // (definition and two calls), reached only after
            // `coord_client::coord_base` resolved a base.
            needle(
                ["load", "machine", "file"].join("_"),
                vec![(fleet.clone(), 3), (ingest, 3)],
            ),
            // `DeviceSources::for_access`, under `AmbientCoord::Read` only.
            needle(format!("::{}(", ["amb", "ient"].concat()), vec![(fleet, 1)]),
        ]
    }

    #[test]
    fn no_ambient_coord_resolver_outside_coord_base() {
        // Every path that reaches coord resolves its base through
        // `coord_client::coord_base`, and every device-authed publish takes
        // its identity from `fleet::DeviceSources::for_access`, so
        // `AmbientCoord::Ignore` (and `At`) keep a test off production coord
        // and off this box's identity on all of them. A second resolver would
        // read the environment, the profile or `machine.json` with no switch,
        // which is how the fleet budget, the serving-watchdog alert, the
        // resource sample and the CI-runner and lineage routes did until plan
        // `2026-11-03-supervisor-dev-action-residuals-…` Phase 2.
        let needles = ambient_coord_needles();

        // The needles prove nothing unless they match the forms a resolver
        // would write, split across lines or not. One sample per needle, in
        // order.
        let coord_url = ["coord", "url"].join("_");
        let samples = [
            format!(
                "let u = std::env::var(\n    \"{}\",\n);",
                ["COORD", "HTTP", "URL"].join("_")
            ),
            format!(
                "home.join(\".qontinui/{}\")",
                ["profiles", "json"].join(".")
            ),
            format!("#[serde(rename = \"{coord_url}\")]"),
            format!("pub {coord_url}:\n    String,"),
            format!(
                "const ENV: &str = \"{}\";",
                ["QONTINUI", "COORD", "URL"].join("_")
            ),
            format!("machine: {},", ["load", "machine", "file"].join("_")),
            format!("fleet::DeviceSources::{}()", ["amb", "ient"].concat()),
        ];
        assert_eq!(samples.len(), needles.len(), "one sample per needle");
        for (sample, n) in samples.iter().zip(&needles) {
            assert!(
                Squeezed::new(sample).text.contains(n.needle.as_str()),
                "{} does not match {sample}",
                n.needle
            );
        }

        let mut offenders = Vec::new();
        let mut seen: Vec<Vec<usize>> = needles.iter().map(|n| vec![0; n.allowed.len()]).collect();
        let mut files_scanned = 0usize;
        for path in crate_sources() {
            let source = std::fs::read_to_string(&path)
                .unwrap_or_else(|e| panic!("cannot read {path:?}: {e}"));
            files_scanned += 1;
            let squeezed = Squeezed::new(&source);
            for (n, seen) in needles.iter().zip(seen.iter_mut()) {
                let found = squeezed.lines_matching(std::slice::from_ref(&n.needle));
                match n.allowed.iter().position(|(p, _)| *p == path) {
                    Some(i) => seen[i] = found.len(),
                    None => offenders.extend(
                        found
                            .into_iter()
                            .map(|line| format!("{}:{line} ({})", path.display(), n.needle)),
                    ),
                }
            }
        }

        assert!(
            files_scanned > 20,
            "scanned only {files_scanned} source file(s)"
        );
        assert!(
            offenders.is_empty(),
            "these files resolve a coord base or this box's identity outside \
             `coord_client::coord_base` / `fleet::DeviceSources::for_access`; \
             call them with the config's `ambient_coord` instead:\n  {}",
            offenders.join("\n  ")
        );
        let drifted: Vec<String> = needles
            .iter()
            .zip(&seen)
            .flat_map(|(n, seen)| {
                n.allowed
                    .iter()
                    .zip(seen)
                    .filter(|((_, want), got)| want != *got)
                    .map(move |((p, want), got)| {
                        format!("{} in {}: {got}, allowed {want}", n.needle, p.display())
                    })
            })
            .collect();
        assert!(
            drifted.is_empty(),
            "a sanctioned file no longer carries exactly its allowed count — a second \
             resolver was added there, or one moved and the table must follow it:\n  {}",
            drifted.join("\n  ")
        );
    }

    #[test]
    fn a_test_build_resolves_no_user_dir() {
        let dirs = SupervisorConfig::from_args(make_test_args(false, false)).ambient_user_dirs;
        assert_eq!(dirs, AmbientUserDirs::Ignore);
        assert_eq!(
            [
                dirs.config_dir(),
                dirs.data_local_dir(),
                dirs.data_dir(),
                dirs.home_dir(),
                dirs.harness_qontinui_dir(),
            ],
            [None, None, None, None, None]
        );
        // The helper every stub test builds its state on gives its tempdir's.
        let (config, root) = config_over_an_empty_runner_tree();
        assert_eq!(
            config.ambient_user_dirs,
            AmbientUserDirs::At(root.path().join("user-dirs"))
        );
    }

    #[test]
    fn at_resolves_every_user_dir_under_its_root_and_read_is_the_platforms() {
        let root = PathBuf::from("/user-dirs-root");
        let at = AmbientUserDirs::At(root.clone());
        let mut resolved: Vec<PathBuf> = [at.config_dir(), at.data_local_dir(), at.data_dir()]
            .into_iter()
            .chain([at.home_dir()])
            .map(|dir| dir.expect("At resolves every dir"))
            .collect();
        for dir in &resolved {
            assert!(dir.starts_with(&root), "{dir:?} lies outside {root:?}");
        }
        resolved.sort();
        resolved.dedup();
        assert_eq!(resolved.len(), 4, "each dir is distinct under At");
        assert_eq!(
            at.harness_qontinui_dir(),
            Some(root.join("home").join(".qontinui"))
        );

        // Production resolves exactly what it resolved before the switch.
        let read = AmbientUserDirs::Read;
        assert_eq!(read.config_dir(), dirs::config_dir());
        assert_eq!(read.data_local_dir(), dirs::data_local_dir());
        assert_eq!(read.data_dir(), dirs::data_dir());
        assert_eq!(read.home_dir(), dirs::home_dir());
        assert_eq!(
            read.harness_qontinui_dir(),
            crate::process::instance_root::harness_qontinui_dir_from(
                std::env::var_os("QONTINUI_HOME"),
                dirs::home_dir(),
            )
        );
    }

    /// How many times the code of `text` names the path `a::b`, comments and
    /// string literals excluded (so a doc mention is not a resolution).
    fn code_paths(text: &str, a: &str, b: &str) -> usize {
        use crate::source_scan::TokenKind;
        let tokens = crate::source_scan::tokens(text).expect("the source lexes");
        tokens
            .windows(3)
            .filter(|w| {
                w[0].kind == TokenKind::Ident
                    && w[0].text == a
                    && w[1].text == "::"
                    && w[2].kind == TokenKind::Ident
                    && w[2].text == b
            })
            .count()
    }

    #[test]
    fn no_user_dir_resolver_outside_ambient_user_dirs() {
        // Every per-user dir the supervisor resolves goes through
        // `AmbientUserDirs`, so a unit-test build (`Ignore`) or a test's
        // tempdir (`At`) holds for all of them. A second resolver would read
        // the platform's dirs with no switch, which is how a temp start came
        // to write its instance root under the operator's config dir, provision
        // it from the operator's `profiles.json` and add a row to the box's
        // ledger, from a unit test. `AmbientUserDirs::Read` is counted too: a
        // test that names it resolves the operator's dirs. An integration test
        // that calls `from_args` gets `Read` without naming it, which
        // `no_test_config_reads_the_ambient_coord` already refuses.
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let (crate_dirs, user_dirs) = (["di", "rs"].concat(), ["Ambient", "UserDirs"].concat());
        let read = ["Re", "ad"].concat();
        let file = |rel: &str| src.join(rel);
        // (path, a::b, exact count in that file, why it is not the switch's).
        let allowed: Vec<(PathBuf, &str, &str, usize)> = vec![
            // The resolver itself (and `from_args`, and its own tests above).
            (file("config.rs"), crate_dirs.as_str(), "config_dir", 2),
            (file("config.rs"), crate_dirs.as_str(), "data_local_dir", 2),
            (file("config.rs"), crate_dirs.as_str(), "data_dir", 2),
            (file("config.rs"), crate_dirs.as_str(), "home_dir", 4),
            (file("config.rs"), user_dirs.as_str(), read.as_str(), 2),
            // The boot id keeps its `.` fallback for a box with no data dir.
            (file("state.rs"), user_dirs.as_str(), read.as_str(), 1),
            // The legacy Windows WebView2 folder, resolved by qontinui-types
            // from `%LOCALAPPDATA%`, is removed only under `Read`.
            (
                file("process/manager.rs"),
                user_dirs.as_str(),
                read.as_str(),
                1,
            ),
            // `AmbientCoord` decides whether these identity files are read.
            (file("coord_client.rs"), crate_dirs.as_str(), "home_dir", 1),
            (file("fleet.rs"), crate_dirs.as_str(), "home_dir", 2),
            (
                file("dev_action/ingest.rs"),
                crate_dirs.as_str(),
                "home_dir",
                1,
            ),
            // A separate CLI subcommand with its own config.
            (
                file("symbol_watcher/mod.rs"),
                crate_dirs.as_str(),
                "home_dir",
                1,
            ),
            // Cargo's own home, read by the sccache probe of a build.
            (file("sccache_guard.rs"), crate_dirs.as_str(), "home_dir", 1),
            // A primary started without `--log-dir`: the runner's default.
            (
                file("process/panic_log.rs"),
                crate_dirs.as_str(),
                "data_local_dir",
                1,
            ),
            // The pair route's private CLI copies and its primary pairing
            // fallback (and a test of that path), and the pair CLI's
            // `machine.json`. Not reached by a runner start or teardown.
            (
                file("routes/runners_pair.rs"),
                crate_dirs.as_str(),
                "data_local_dir",
                3,
            ),
            (
                file("routes/runners_pair.rs"),
                crate_dirs.as_str(),
                "home_dir",
                1,
            ),
        ];
        let needles: Vec<(&str, &str)> = ["config_dir", "data_local_dir", "data_dir", "home_dir"]
            .into_iter()
            .map(|b| (crate_dirs.as_str(), b))
            .chain([(user_dirs.as_str(), read.as_str())])
            .collect();

        // The scan proves nothing unless it finds the forms a resolver writes,
        // and skips a comment or a string that only names one.
        let sample = format!(
            "let a = {crate_dirs}::config_dir();\n// {crate_dirs}::home_dir()\n\
             let b = \"{crate_dirs}::data_dir()\";\nlet c = {crate_dirs}\n    ::data_local_dir();\n\
             let d = crate::config::{user_dirs}::{read};\n"
        );
        for (a, b) in &needles {
            let want = usize::from(*b != "home_dir" && *b != "data_dir");
            assert_eq!(code_paths(&sample, a, b), want, "{a}::{b} in {sample}");
        }

        let mut offenders = Vec::new();
        let mut drifted = Vec::new();
        let mut files_scanned = 0usize;
        for path in crate_sources() {
            let source = std::fs::read_to_string(&path)
                .unwrap_or_else(|e| panic!("cannot read {path:?}: {e}"));
            files_scanned += 1;
            for (a, b) in &needles {
                let found = code_paths(&source, a, b);
                match allowed
                    .iter()
                    .find(|(p, na, nb, _)| *p == path && na == a && nb == b)
                {
                    Some((_, _, _, want)) if *want != found => drifted.push(format!(
                        "{}: {a}::{b} {found} time(s), allowed {want}",
                        path.display()
                    )),
                    Some(_) => {}
                    None if found > 0 => {
                        offenders.push(format!("{}: {a}::{b} {found} time(s)", path.display()))
                    }
                    None => {}
                }
            }
        }
        assert!(
            files_scanned > 20,
            "scanned only {files_scanned} source file(s)"
        );
        assert!(
            offenders.is_empty(),
            "these files resolve a per-user dir outside `AmbientUserDirs`, or name its \
             `Read` arm; take the state's `config.ambient_user_dirs` instead (a test: \
             `AmbientUserDirs::At(<tempdir>)`):\n  {}",
            offenders.join("\n  ")
        );
        assert!(
            drifted.is_empty(),
            "a sanctioned file no longer carries exactly its allowed count — a second \
             resolver was added there, or one moved and the table must follow it:\n  {}",
            drifted.join("\n  ")
        );
    }

    #[test]
    fn unset_cargo_target_dir_resolves_to_the_workspace_default() {
        // The inverse of the bug: an environment with no override must keep
        // resolving exactly where it does today. This is what repointing the
        // constant at `src-tauri/target` would have broken.
        let candidates = target_dir_candidates(&cwd(), &ws_root(), None, None);
        assert_eq!(candidates.len(), 1);
        assert_eq!(
            candidates[0],
            (
                TargetDirSource::WorkspaceDefault,
                PathBuf::from("/ws/qontinui-runner/target")
            )
        );
    }

    #[test]
    fn empty_cargo_target_dir_is_treated_as_unset() {
        let candidates = target_dir_candidates(&cwd(), &ws_root(), Some("   "), None);
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].0, TargetDirSource::WorkspaceDefault);
    }

    #[test]
    fn relative_cargo_target_dir_resolves_against_the_cargo_cwd() {
        // Cargo resolves a relative CARGO_TARGET_DIR against its own working
        // directory, which for the runner is `src-tauri` — NOT the workspace
        // root. Getting this backwards is how a "../target" override lands one
        // directory off.
        let candidates = target_dir_candidates(&cwd(), &ws_root(), Some("target"), None);
        assert_eq!(
            candidates[0].1,
            PathBuf::from("/ws/qontinui-runner/src-tauri/target")
        );
    }

    #[test]
    fn build_target_dir_from_cargo_config_is_honoured_below_the_env() {
        let value = PathBuf::from("cargo-out");
        let base = PathBuf::from("/ws/qontinui-runner/src-tauri");
        let candidates = target_dir_candidates(
            &cwd(),
            &ws_root(),
            None,
            Some((value.as_path(), base.as_path())),
        );
        assert_eq!(candidates[0].0, TargetDirSource::CargoConfigBuildTargetDir);
        // Config-relative paths anchor at the dir CONTAINING `.cargo`.
        assert_eq!(
            candidates[0].1,
            PathBuf::from("/ws/qontinui-runner/src-tauri/cargo-out")
        );
        assert_eq!(candidates[1].0, TargetDirSource::WorkspaceDefault);

        // With BOTH set, the env still wins — cargo's own order.
        let both = target_dir_candidates(
            &cwd(),
            &ws_root(),
            Some("/env/target"),
            Some((value.as_path(), base.as_path())),
        );
        assert_eq!(
            both.iter().map(|(s, _)| *s).collect::<Vec<_>>(),
            vec![
                TargetDirSource::CargoTargetDirEnv,
                TargetDirSource::CargoConfigBuildTargetDir,
                TargetDirSource::WorkspaceDefault,
            ]
        );
    }

    #[test]
    fn parse_build_target_dir_reads_both_spellings_and_ignores_the_rest() {
        assert_eq!(
            parse_build_target_dir("[build]\ntarget-dir = \"out\"\n"),
            Some(PathBuf::from("out"))
        );
        assert_eq!(
            parse_build_target_dir("build.target-dir = \"out\"\n"),
            Some(PathBuf::from("out"))
        );
        // The runner's real config sets [env] + rustflags but no target-dir —
        // it must read as "no opinion", not as an empty override.
        assert_eq!(
            parse_build_target_dir("[env]\nFOO = \"bar\"\n[build]\nrustflags = []\n"),
            None
        );
        assert_eq!(parse_build_target_dir("not = valid = toml"), None);
        assert_eq!(parse_build_target_dir("[build]\ntarget-dir = \"\"\n"), None);
    }

    #[test]
    fn pick_exe_candidate_takes_the_first_that_exists() {
        let candidates = target_dir_candidates(
            &cwd(),
            &ws_root(),
            Some("/ws/qontinui-runner/src-tauri/target"),
            None,
        )
        .into_iter()
        .map(|(s, d)| (s, d.join("debug").join(RUNNER_BIN_NAME)))
        .collect::<Vec<_>>();

        // Both present → the env override wins (the fresh artifact).
        let (src, _) = pick_exe_candidate(&candidates, |_| true);
        assert_eq!(src, TargetDirSource::CargoTargetDirEnv);

        // Override aimed somewhere that holds no runner (e.g. a shell that
        // exported CARGO_TARGET_DIR for a DIFFERENT crate) → degrade to the
        // default rather than resolve to a path that will never hold a runner.
        let default_exe = candidates.last().unwrap().1.clone();
        let (src, path) = pick_exe_candidate(&candidates, |p| p == default_exe);
        assert_eq!(src, TargetDirSource::WorkspaceDefault);
        assert_eq!(path, default_exe);

        // Nothing exists → report the highest-precedence candidate, i.e. where
        // cargo would have written, so the error names a useful path.
        let (src, _) = pick_exe_candidate(&candidates, |_| false);
        assert_eq!(src, TargetDirSource::CargoTargetDirEnv);
    }

    #[test]
    fn read_cargo_config_target_dir_walks_up_and_anchors_relative_values() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let src_tauri = root.join("qontinui-runner").join("src-tauri");
        std::fs::create_dir_all(src_tauri.join(".cargo")).unwrap();
        // No target-dir here — the deepest config must not shadow an ancestor
        // that DOES set one just by existing.
        std::fs::write(
            src_tauri.join(".cargo").join("config.toml"),
            "[env]\nFOO = \"bar\"\n",
        )
        .unwrap();
        std::fs::create_dir_all(root.join(".cargo")).unwrap();
        std::fs::write(
            root.join(".cargo").join("config.toml"),
            "[build]\ntarget-dir = \"shared-target\"\n",
        )
        .unwrap();

        let (value, base) = read_cargo_config_target_dir(&src_tauri).expect("ancestor config");
        assert_eq!(value, PathBuf::from("shared-target"));
        assert_eq!(base, root);
    }

    #[test]
    fn test_runner_npm_dir() {
        let args = make_test_args(false, false);
        let config = SupervisorConfig::from_args(args);
        let npm_dir = config.runner_npm_dir();
        // src-tauri's parent is qontinui-runner
        assert!(
            npm_dir.ends_with("qontinui-runner")
                || npm_dir.to_string_lossy().contains("qontinui-runner")
        );
    }

    #[test]
    fn test_dev_logs_dir_is_computed() {
        let args = make_test_args(false, false);
        let config = SupervisorConfig::from_args(args);
        // project_dir = /tmp/qontinui-runner/src-tauri
        // dev_logs_dir = project_dir.parent().parent().join(".dev-logs") = /tmp/.dev-logs
        assert!(config.dev_logs_dir.ends_with(".dev-logs"));
    }

    #[test]
    fn test_from_args_with_expo_dir() {
        let mut args = make_test_args(false, false);
        args.expo_dir = Some(PathBuf::from("/tmp/qontinui-mobile"));
        let config = SupervisorConfig::from_args(args);
        assert_eq!(config.expo_dir, Some(PathBuf::from("/tmp/qontinui-mobile")));
        assert_eq!(config.expo_port, EXPO_PORT);
    }
}
