use qontinui_supervisor::config::*;

#[test]
fn test_default_ports() {
    assert_eq!(DEFAULT_SUPERVISOR_PORT, 9875);
    assert_eq!(RUNNER_API_PORT, 9876);
    assert_eq!(EXPO_PORT, 8081);
}

#[test]
fn test_config_from_fields() {
    use std::path::PathBuf;

    let config = SupervisorConfig {
        project_dir: PathBuf::from("/tmp/runner/src-tauri"),
        watchdog_enabled_at_start: false,
        auto_start: false,
        auto_debug: false,
        log_file: None,
        log_dir: None,
        port: 9875,
        dev_logs_dir: PathBuf::from("/tmp/.dev-logs"),
        cli_args: vec!["supervisor".to_string()],
        expo_dir: None,
        expo_port: 8081,
        runners: vec![RunnerConfig::default_primary()],
        build_pool: qontinui_supervisor::config::BuildPoolConfig::fixed(1),
        no_prewarm: false,
        no_webview: true,
        temp_runner_display: None,
        ambient_target_dir: qontinui_supervisor::config::AmbientTargetDir::Ignore,
        ambient_coord: qontinui_supervisor::config::AmbientCoord::Ignore,
        ambient_user_dirs: qontinui_supervisor::config::AmbientUserDirs::Ignore,
        primary_build_profile: Default::default(),
    };

    assert!(!config.watchdog_enabled_at_start);
    assert!(!config.auto_start);
    assert_eq!(config.port, 9875);
    assert_eq!(config.expo_port, 8081);
    assert!(config.expo_dir.is_none());
}

#[test]
fn test_config_runner_exe_path() {
    use std::path::PathBuf;

    let config = SupervisorConfig {
        project_dir: PathBuf::from("/tmp/runner/src-tauri"),
        watchdog_enabled_at_start: false,
        auto_start: false,
        auto_debug: false,
        log_file: None,
        log_dir: None,
        port: 9875,
        dev_logs_dir: PathBuf::from("/tmp/.dev-logs"),
        cli_args: vec![],
        expo_dir: None,
        expo_port: 8081,
        runners: vec![RunnerConfig::default_primary()],
        build_pool: qontinui_supervisor::config::BuildPoolConfig::fixed(1),
        no_prewarm: false,
        no_webview: true,
        temp_runner_display: None,
        ambient_target_dir: qontinui_supervisor::config::AmbientTargetDir::Ignore,
        ambient_coord: qontinui_supervisor::config::AmbientCoord::Ignore,
        ambient_user_dirs: qontinui_supervisor::config::AmbientUserDirs::Ignore,
        primary_build_profile: Default::default(),
    };

    let exe_path =
        config.runner_exe_path(qontinui_supervisor::build_profile::RunnerBuildProfile::Dev);
    // Platform-aware: `qontinui-runner.exe` on Windows, bare `qontinui-runner`
    // on macOS/Linux. Asserting the literal `.exe` here would fail the
    // Linux-only merge gate for exactly the reason `RUNNER_BIN_NAME` exists.
    assert!(exe_path.ends_with(RUNNER_BIN_NAME));
    assert!(exe_path.to_string_lossy().contains("target"));
    assert!(exe_path.to_string_lossy().contains("debug"));
}

#[test]
fn test_config_runner_npm_dir() {
    use std::path::PathBuf;

    let config = SupervisorConfig {
        project_dir: PathBuf::from("/tmp/runner/src-tauri"),
        watchdog_enabled_at_start: false,
        auto_start: false,
        auto_debug: false,
        log_file: None,
        log_dir: None,
        port: 9875,
        dev_logs_dir: PathBuf::from("/tmp/.dev-logs"),
        cli_args: vec![],
        expo_dir: None,
        expo_port: 8081,
        runners: vec![RunnerConfig::default_primary()],
        build_pool: qontinui_supervisor::config::BuildPoolConfig::fixed(1),
        no_prewarm: false,
        no_webview: true,
        temp_runner_display: None,
        ambient_target_dir: qontinui_supervisor::config::AmbientTargetDir::Ignore,
        ambient_coord: qontinui_supervisor::config::AmbientCoord::Ignore,
        ambient_user_dirs: qontinui_supervisor::config::AmbientUserDirs::Ignore,
        primary_build_profile: Default::default(),
    };

    let npm_dir = config.runner_npm_dir();
    assert_eq!(npm_dir, PathBuf::from("/tmp/runner"));
}

#[test]
fn test_ai_models_defined() {
    assert!(!AI_MODELS.is_empty());
    // Verify each model has all fields
    for (provider, key, model_id, display_name) in AI_MODELS {
        assert!(!provider.is_empty());
        assert!(!key.is_empty());
        assert!(!model_id.is_empty());
        assert!(!display_name.is_empty());
    }
}
