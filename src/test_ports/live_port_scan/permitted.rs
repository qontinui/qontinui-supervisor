#![cfg(test)]
//! Every item that may name the live runner's port, and why. A row that matches
//! nothing fails the guard, so drop it with the code it was for.

/// Why an item may name the port.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Why {
    /// It defines the port, reports it, refuses it, or replaces it for a test.
    /// Where it is what a production run uses, the reason says what keeps a test
    /// off it.
    Defines,
    /// The number is compared, printed or parsed. No socket is involved.
    Data,
    /// It reaches the live port, and its name has to say `live`. Nothing does
    /// today.
    #[allow(dead_code)]
    Live,
}

/// The items of one file that may name the port, for one reason.
pub(crate) struct Permitted {
    pub(crate) file: &'static str,
    /// Each item and how many mentions it holds. Empty means the whole file, with
    /// no count: only for a file with no network code.
    pub(crate) items: &'static [(&'static str, usize)],
    pub(crate) why: Why,
    pub(crate) reason: &'static str,
}

const fn row(
    file: &'static str,
    why: Why,
    reason: &'static str,
    items: &'static [(&'static str, usize)],
) -> Permitted {
    Permitted {
        file,
        items,
        why,
        reason,
    }
}

use Why::{Data, Defines};

pub(crate) const PERMITTED: &[Permitted] = &[
    row(
        "src/config.rs",
        Defines,
        "the constants, and the production primary with its two test stand-ins; a unit test's \
         from_args seeds test_primary, and this scan fails a test that takes default_primary",
        &[
            ("DEFAULT_RUNNER_API_PORT", 2),
            ("RUNNER_API_PORT", 2),
            ("default_primary", 2),
            ("seeded_primary", 1),
            ("test_primary", 1),
        ],
    ),
    row(
        "src/main.rs",
        Defines,
        "the binary's entry point adds the default primary when saved settings hold runners but no \
         primary; the one test that boots the binary asserts that it did not",
        &[("main", 1)],
    ),
    row(
        "src/state.rs",
        Defines,
        "the port a state starts with; its cfg(test) twin is a refused port",
        &[("default_runner_api_port", 1)],
    ),
    row(
        "src/fleet.rs",
        Defines,
        "the device-credential mint base, built under AmbientCoord::Read only, which \
         config.rs's ambient guards keep out of every test config; the symbol watcher's \
         HttpTransport::new names Read itself, and its tests use with_sources",
        &[("ambient", 1)],
    ),
    row(
        "src/process/env_forwarders.rs",
        Defines,
        "warns when an extra_env entry names the primary's port; it compares and prints it",
        &[("instance_dir_override_warning", 2)],
    ),
    row(
        "src/process/manager.rs",
        Defines,
        "refuses the primary's port to a runner that is not the primary",
        &[("apply_non_primary_instance_env_with", 2)],
    ),
    row(
        "src/routes/runners.rs",
        Defines,
        "refuses the primary's port to a runner that is not the primary",
        &[("refuse_reserved_non_primary_port", 2)],
    ),
    row(
        "src/routes/health.rs",
        Defines,
        "the port `GET /health` reports for the primary; the response body dials nothing",
        &[
            ("use", 1),
            ("build_health_response", 1),
            ("try_build_sse_health", 1),
        ],
    ),
    row(
        "src/config.rs",
        Data,
        "asserts the constant's value",
        &[("test_runner_api_port", 2)],
    ),
    row(
        "src/dev_action/attribution.rs",
        Data,
        "log lines, a refusal's text and a cached snapshot the classifier reads",
        &[
            ("cached_health", 1),
            ("clean_log_yields_confirmed", 1),
            ("port_bind_failure_yields_failure", 1),
            (
                "refused_restart_outcome_is_not_confirmed_and_names_the_refusal",
                1,
            ),
            ("two_spawns_one_white_screens", 1),
        ],
    ),
    row(
        "src/dev_action/run_result.rs",
        Data,
        "a refusal's text",
        &[("run_result_for_maps_the_readiness_refusal_to_refused", 1)],
    ),
    row(
        "src/diagnostics.rs",
        Data,
        "an event's serialized fields",
        &[
            ("serving_watchdog_has_its_own_filter_category", 1),
            (
                "serving_watchdog_serializes_with_the_envelope_and_a_stable_event_token",
                2,
            ),
        ],
    ),
    row(
        "src/error.rs",
        Data,
        "an error's rendered body",
        &[(
            "port_held_by_live_runner_maps_to_conflict_with_a_typed_body",
            3,
        )],
    ),
    row(
        "src/evaluation/db.rs",
        Data,
        "the text of a prompt an evaluation sends to a model",
        &[("REWORDED_DEFAULT_PROMPTS", 1), ("default_test_prompts", 1)],
    ),
    row(
        "src/fleet.rs",
        Data,
        "a notice's rendered body, and the mint base compared as a string",
        &[
            ("device_sources_follow_the_ambient_coord", 1),
            (
                "notification_body_carries_exactly_the_keys_coord_accepts",
                5,
            ),
            ("sample_notice", 1),
        ],
    ),
    row(
        "src/loopback.rs",
        Data,
        "a URL compared as a string",
        &[("every_url_names_the_ipv4_loopback", 2)],
    ),
    row(
        "src/origin_guard.rs",
        Data,
        "Origin and Host header values the guard judges",
        &[
            ("classifies_origins", 1),
            ("host_gate", 1),
            ("loopback_host_on_the_wrong_port_is_refused", 1),
        ],
    ),
    row(
        "src/process/env_forwarders.rs",
        Data,
        "an environment value the warning judges",
        &[("override_warning_flags_a_refused_port_under_a_root", 1)],
    ),
    row(
        "src/process/instance_root.rs",
        Data,
        "a file name",
        &[(
            "provision_copies_only_the_listed_files_and_never_overwrites",
            2,
        )],
    ),
    row(
        "src/process/manager/tests.rs",
        Data,
        "the primary's port as a value the env block writes or refuses on a command that is \
         never spawned, and a refusal's text",
        &[
            ("a_marked_precondition_refusal_is_errored_not_refused", 1),
            ("fresh_device_identity_reaches_the_non_primary_env_block", 1),
            (
                "non_primary_env_block_carries_the_root_and_provisions_the_home",
                1,
            ),
            (
                "non_primary_env_block_keys_instance_name_per_spawn_not_per_port",
                1,
            ),
            ("non_primary_env_block_refuses_the_primary_port", 4),
        ],
    ),
    row(
        "src/process/manager/tests.rs",
        Data,
        "asserts that the fixture's primary is not on the live port",
        &[(
            "a_temp_start_writes_and_asks_nothing_outside_its_tempdir",
            1,
        )],
    ),
    row(
        "src/process/netstat_parse.rs",
        Data,
        "captured netstat output and the port looked up in it",
        &[],
    ),
    row(
        "src/process/shutdown_sweep.rs",
        Data,
        "registry rows a pure selection reads",
        &[
            ("sweep_never_selects_a_user_owned_runner", 1),
            ("sweep_selects_temp_runners_with_a_pid_only", 1),
        ],
    ),
    row(
        "src/process/stop_ledger.rs",
        Data,
        "a ledger's rendered messages",
        &[
            ("executed_kills_message_reports_refusals", 2),
            ("graceful_close_alone_is_not_a_kill", 1),
            ("no_target_message_names_the_supervisor_not_the_process", 1),
        ],
    ),
    row(
        "src/process/stopped_cache.rs",
        Data,
        "a cached snapshot's field",
        &[("fixture_snapshot", 1)],
    ),
    row(
        "src/restart_readiness.rs",
        Data,
        "the port the pure `decide` prints in a refusal, and canned readiness bodies; the \
         probe in these tests goes to a mock's own port",
        &[
            ("UNSAFE_AI_ONLY", 1),
            ("UNSAFE_TERMINAL", 1),
            ("a_busy_census_refuses_with_the_pids_it_counted", 1),
            ("an_idle_census_allows_and_names_its_source", 1),
            (
                "an_unreadable_census_refuses_and_carries_the_census_error_code",
                1,
            ),
            ("decide_handoff", 1),
            ("decide_restart_kill", 1),
            ("decide_stop", 1),
            ("restart_and_stop_messages_name_their_own_action", 2),
        ],
    ),
    row(
        "src/routes/health.rs",
        Data,
        "the serialized fields of a health body and of a cached snapshot",
        &[
            ("build_minimal_health_response", 1),
            ("cached_primary_snapshot", 1),
            (
                "health_response_carries_the_liveness_verdict_on_the_primary_and_every_runner",
                1,
            ),
            (
                "health_serializes_primary_build_profile_and_a_null_runner_build_profile",
                1,
            ),
            ("test_health_response_serializes_to_json", 1),
            ("test_port_status_values", 2),
        ],
    ),
    row(
        "src/routes/runners/tests.rs",
        Data,
        "the primary's port as a value the env block writes on a command that is never spawned",
        &[(
            "paired_state_writer_targets_the_childs_secure_storage_dir",
            1,
        )],
    ),
    row(
        "src/server.rs",
        Data,
        "the endpoint summaries the supervisor serves",
        &[("ENDPOINT_MANIFEST", 4)],
    ),
    row(
        "src/settings.rs",
        Data,
        "the JSON of a saved settings file, migrated or loaded, never registered",
        &[
            (
                "load_settings_after_migration_round_trips_to_runner_kind",
                1,
            ),
            ("migrate_settings_handles_primary_entry", 1),
            ("migrate_settings_idempotent", 1),
            ("migrate_settings_no_op_when_already_migrated", 1),
        ],
    ),
    row(
        "src/test_ports/bind_scan/tests.rs",
        Data,
        "source text the port-0 scan reads",
        &[("a_bind_that_is_not_to_port_0_is_not_flagged", 1)],
    ),
    row(
        "src/test_ports.rs",
        Data,
        "asserts that what a unit test starts with is not on the live port",
        &[(
            "a_fresh_unit_test_config_and_state_are_off_the_live_port",
            1,
        )],
    ),
    row(
        "src/test_ports/live_port_scan.rs",
        Data,
        "what this scan looks for",
        &[],
    ),
    row(
        "src/test_ports/live_port_scan/tests.rs",
        Data,
        "source text this scan reads",
        &[],
    ),
    row(
        "tests/common/mod.rs",
        Defines,
        "the integration tests' stand-ins: both replace the live port with a refused one",
        &[("new_state", 2), ("test_primary", 1), ("use", 1)],
    ),
    row(
        "tests/config_test.rs",
        Data,
        "asserts the constant's value",
        &[("test_default_ports", 2)],
    ),
    row(
        "tests/state_test.rs",
        Data,
        "asserts that what a test there starts with is not on it",
        &[("a_fresh_integration_test_state_is_off_the_live_port", 1)],
    ),
    row(
        "tests/settings_test.rs",
        Data,
        "a saved settings file as older supervisors wrote it; loaded, never registered",
        &[("LEGACY_REGISTRY_JSON", 1)],
    ),
    row(
        "tests/sigterm_graceful_unix.rs",
        Defines,
        "boots the real supervisor binary, on settings the test wrote with a primary on a port \
         nothing answers; it asserts that the binary loaded them",
        &[("sigterm_is_a_graceful_shutdown_and_names_its_signal", 2)],
    ),
    row(
        "tests/supervisor_urls_use_ipv4_loopback.rs",
        Data,
        "source text another guard reads",
        &[],
    ),
];
