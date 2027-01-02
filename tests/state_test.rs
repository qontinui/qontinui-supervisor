mod common;

use std::path::PathBuf;
use std::sync::Arc;

use qontinui_supervisor::config::SupervisorConfig;
use qontinui_supervisor::health_cache::CachedPortHealth;

fn test_config() -> SupervisorConfig {
    SupervisorConfig {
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
        expo_port: 8081,
        runners: vec![common::test_primary()],
        build_pool: qontinui_supervisor::config::BuildPoolConfig::fixed(1),
        no_prewarm: false,
        no_webview: true,
        temp_runner_display: None,
        ambient_target_dir: qontinui_supervisor::config::AmbientTargetDir::Ignore,
        ambient_coord: qontinui_supervisor::config::AmbientCoord::Ignore,
        ambient_user_dirs: qontinui_supervisor::config::AmbientUserDirs::Ignore,
        primary_build_profile: Default::default(),
    }
}

/// The library is compiled here without `cfg(test)`, so only `tests/common`
/// keeps a test off the live runner's port.
#[tokio::test]
async fn a_fresh_integration_test_state_is_off_the_live_port() {
    let live = qontinui_supervisor::config::RUNNER_API_PORT;
    let state = common::new_state(test_config());
    assert_ne!(state.runner_api_port, live);
    for runner in state.runners.read().await.values() {
        assert_ne!(runner.config.port, live);
    }
    let refused = std::net::TcpStream::connect(("127.0.0.1", state.runner_api_port))
        .expect_err("nothing listens");
    assert_eq!(refused.kind(), std::io::ErrorKind::ConnectionRefused);
}

#[tokio::test]
async fn test_state_creation() {
    let state = common::new_state(test_config());

    // Runner starts as not running
    let runner = state.runner.read().await;
    assert!(!runner.running);
    assert!(runner.pid.is_none());
    assert!(runner.started_at.is_none());
    drop(runner);

    // Watchdog starts disabled (per config)
    let watchdog = state.watchdog.read().await;
    assert!(!watchdog.enabled);
    assert_eq!(watchdog.restart_attempts, 0);
    assert!(watchdog.crash_history.is_empty());
    drop(watchdog);

    // Build starts clean
    let build = state.build.read().await;
    assert!(!build.build_in_progress);
    assert!(!build.build_error_detected);
    drop(build);

    // AI starts with defaults
    let ai = state.ai.read().await;
    assert_eq!(ai.provider, "claude");
    assert_eq!(ai.model, "opus");
    assert!(!ai.auto_debug_enabled);
    drop(ai);

    // Expo starts as not running
    let expo = state.expo.read().await;
    assert!(!expo.running);
    assert_eq!(expo.port, 8081);
}

#[tokio::test]
async fn test_notify_health_change() {
    let state = Arc::new(common::new_state(test_config()));
    let mut rx = state.health_tx.subscribe();

    // Sending should not panic even with a subscriber
    state.notify_health_change();

    let result = rx.try_recv();
    assert!(result.is_ok());
}

#[tokio::test]
async fn test_health_broadcast_multiple_receivers() {
    let state = Arc::new(common::new_state(test_config()));
    let mut rx1 = state.health_tx.subscribe();
    let mut rx2 = state.health_tx.subscribe();

    state.notify_health_change();

    assert!(rx1.try_recv().is_ok());
    assert!(rx2.try_recv().is_ok());
}

#[tokio::test]
async fn test_cached_health_default() {
    let state = common::new_state(test_config());
    let cached = state.cached_health.read().await;

    assert!(!cached.runner_port_open);
    assert!(!cached.runner_responding);
}

#[test]
fn test_cached_port_health_clone() {
    let health = CachedPortHealth {
        runner_port_open: true,
        runner_responding: true,
        spawn_up: false,
    };

    let cloned = health.clone();
    assert!(cloned.runner_port_open);
    assert!(cloned.runner_responding);
}

#[tokio::test]
async fn test_cached_port_health_update() {
    let state = common::new_state(test_config());

    // Default is all false
    {
        let cached = state.cached_health.read().await;
        assert!(!cached.runner_responding);
    }

    // Update the cache
    {
        let mut cached = state.cached_health.write().await;
        *cached = CachedPortHealth {
            runner_port_open: true,
            runner_responding: true,
            spawn_up: false,
        };
    }

    // Read back updated values
    {
        let cached = state.cached_health.read().await;
        assert!(cached.runner_port_open);
        assert!(cached.runner_responding);
    }
}

#[tokio::test]
async fn test_health_cache_notify() {
    let state = Arc::new(common::new_state(test_config()));
    let state_clone = state.clone();

    // Spawn a task that waits for notification
    let handle = tokio::spawn(async move {
        state_clone.health_cache_notify.notified().await;
        true
    });

    // Give spawned task time to start waiting
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    // Notify should wake the task
    state.health_cache_notify.notify_one();

    // Give-up budget on "the notified task wakes and finishes", not a speed
    // assertion — the join returns the instant it does. Plan
    // `2026-09-06-supervisor-test-wall-clock-deadlines-fail-under-fleet-load`.
    let budget = qontinui_supervisor::test_clock::poll_budget(std::time::Duration::from_secs(30));
    let result = tokio::time::timeout(budget, handle).await;
    assert!(
        result.is_ok(),
        "notified task must finish within {budget:?}"
    );
    assert!(result.unwrap().unwrap());
}
