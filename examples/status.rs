//! Status: render run-state transitions for a live job.
//!
//! Run with:
//!
//! ```sh
//! cargo run --example status
//! ```
//!
//! A real dashboard must not block the child's status sender and must keep
//! showing the last known state when an event is lost. This example subscribes
//! to the instance's socket, prints every signal, and polls the process so the
//! final `Exited` state is never missed. Status sockets require Unix; other
//! targets return `Error::Unsupported`.

mod common;

use std::sync::mpsc::RecvTimeoutError;
use std::time::Duration;

use zerostack_client_sdk::PermissionMode;
use zerostack_client_sdk::error::Result;
use zerostack_client_sdk::instance::{Instance, SpawnOptions};
use zerostack_client_sdk::status::{self, InstanceState, Signal};

const RELEASE_DOC: &str = r#"# Release 2.4.0

- Checkout API: new export endpoint.
- Billing: proration rounds to the nearest cent.
- CLI: new `--export-format` flag.

The review must call out breaking changes, rollout order, and a rollback trigger.
"#;

fn main() -> Result<()> {
    let workspace = common::workspace("status");
    common::banner(
        "status",
        "A release review reports start/stop state; the dashboard also shows the full protocol.",
    );
    common::write_file(&workspace, "RELEASE.md", RELEASE_DOC);

    let socket = common::socket_path("status");
    let command = common::command(&workspace, PermissionMode::ReadOnly)?
        .print()
        .message("Read RELEASE.md and review the release. Keep the response under 120 words.");

    let mut instance = Instance::spawn(&command, SpawnOptions::new().status_socket(&socket))?;
    let signals = instance
        .subscribe_status()
        .expect("a status socket was requested");

    common::section("live state");
    let mut last = instance.state();
    common::fact("initial", last);

    loop {
        match signals.recv_timeout(Duration::from_millis(200)) {
            Ok(signal) => {
                instance.poll()?;
                last = instance.state();
                println!("{signal:<18} -> {last}");
                if last == InstanceState::Exited {
                    break;
                }
            }
            Err(RecvTimeoutError::Timeout) => {
                let state = instance.poll()?;
                if state != last {
                    last = state;
                    println!("{:<18} -> {last}", "(process)");
                }
                if state == InstanceState::Exited {
                    break;
                }
            }
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }

    let (status, output) = instance.wait_output(Some(Duration::from_secs(10)))?;
    common::section("final state");
    common::fact("state", instance.state());
    common::fact("exit code", format!("{:?}", status.code));
    common::fact("unknown signals", instance.unknown_signal_count());
    println!("{}", common::preview(&output.stdout, 300));
    if !status.success {
        eprintln!("{}", common::preview(&output.stderr, 300));
    }

    common::section("protocol replay");
    let mut state = InstanceState::Starting;
    for signal in [
        Signal::Start,
        Signal::BlockedPermission,
        Signal::StateWorking,
        Signal::Stop,
    ] {
        state = status::apply(state, &signal);
        println!("{signal:<18} -> {state}");
    }

    println!(
        "\nThe replay shows the states a dashboard must handle even when a provider run is \
         denied a permission prompt in headless mode."
    );
    Ok(())
}
