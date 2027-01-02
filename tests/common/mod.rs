//! What the integration tests build a supervisor from without naming the live
//! runner's port.
//!
//! A file under `tests/` links the library compiled WITHOUT `cfg(test)`. So
//! `RunnerConfig::test_primary` and `test_ports` do not exist here, and
//! `SupervisorState::new` starts `runner_api_port` on the real 9876, where a live
//! runner may be hosting other people's sessions on the box the suite runs on.
//! Take the primary and the state from here instead. The guard
//! `test_ports::tests::nothing_names_the_live_runner_port_without_a_reason`
//! fails an integration test that does not.
#![allow(dead_code)] // each test crate uses its own subset

use qontinui_supervisor::config::{RunnerConfig, SupervisorConfig};
use qontinui_supervisor::state::SupervisorState;
use std::sync::OnceLock;

/// A loopback port nothing answers, the same one for the whole test process.
///
/// Bound, never listened on, and kept, so a connect is refused and nothing else
/// can listen there. It reads HELD to a bind probe, so it is not for a test that
/// stops a runner or asks whether its port is free. (The supervisor the SIGTERM
/// test boots does probe it; it logs a runner that does not respond, no more.)
pub fn refused_port() -> u16 {
    static PORT: OnceLock<u16> = OnceLock::new();
    *PORT.get_or_init(|| {
        let sock = socket2::Socket::new(
            socket2::Domain::IPV4,
            socket2::Type::STREAM,
            Some(socket2::Protocol::TCP),
        )
        .expect("create socket");
        sock.bind(&std::net::SocketAddr::from(([127, 0, 0, 1], 0)).into())
            .expect("bind an ephemeral loopback port");
        let port = sock
            .local_addr()
            .expect("local addr")
            .as_socket()
            .expect("an IPv4 bind yields an IP socket address")
            .port();
        std::mem::forget(sock);
        port
    })
}

/// The default primary on [`refused_port`].
pub fn test_primary() -> RunnerConfig {
    RunnerConfig {
        port: refused_port(),
        ..RunnerConfig::default_primary()
    }
}

/// A state whose own calls to the primary's API go to [`refused_port`].
pub fn new_state(config: SupervisorConfig) -> SupervisorState {
    let mut state = SupervisorState::new(config);
    state.runner_api_port = refused_port();
    state
}
