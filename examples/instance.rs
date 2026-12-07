//! Instance: stream a running job and enforce a run budget.
//!
//! Run with:
//!
//! ```sh
//! cargo run --example instance
//! ```
//!
//! This is the supervision layer behind a long-running release job: live
//! output, a wall-clock budget, a documented shutdown path, and final process
//! accounting. The budget is deliberately generous; lower it when experimenting
//! with cancellation.

mod common;

use std::sync::mpsc::RecvTimeoutError;
use std::time::{Duration, Instant};

use zerostack_client_sdk::PermissionMode;
use zerostack_client_sdk::error::Result;
use zerostack_client_sdk::instance::{Instance, SpawnOptions, Stream};
use zerostack_client_sdk::status::InstanceState;

const RELEASE_DOC: &str = r#"# Release 2.4.0

Changes:
- Checkout API adds an export endpoint.
- Billing proration is now rounded to the nearest cent.
- The CLI gained `--export-format`.

Constraints:
- No more than 30 seconds of elevated error rate during rollout.
- Roll back if the checkout error rate exceeds 1% for two consecutive minutes.
"#;

fn main() -> Result<()> {
    let workspace = common::workspace("instance");
    common::banner(
        "instance",
        "A release planner streams progress and is stopped if it exceeds its budget.",
    );
    common::write_file(&workspace, "RELEASE.md", RELEASE_DOC);

    let command = common::command(&workspace, PermissionMode::ReadOnly)?
        .print()
        .message(
            "Read RELEASE.md. Produce a numbered rollout plan with a verification command \
             and one rollback checkpoint. Print only the plan.",
        );

    let mut instance = Instance::spawn(
        &command,
        SpawnOptions::new().termination_grace(Duration::from_secs(2)),
    )?;

    common::section("process");
    common::fact("id", instance.id().as_str());
    common::fact("pid", instance.pid());
    common::fact("state", instance.state());

    let events = instance.subscribe_output();
    let started = Instant::now();
    let budget = Duration::from_secs(120);
    let mut budget_exceeded = false;

    loop {
        if !budget_exceeded && started.elapsed() >= budget {
            println!("\nrun budget exceeded: stopping the job");
            instance.terminate()?;
            budget_exceeded = true;
        }

        match events.recv_timeout(Duration::from_millis(100)) {
            Ok(event) => match event.stream {
                Stream::Stdout => print!("{}", event.text),
                Stream::Stderr => eprint!("{}", event.text),
                _ => {}
            },
            Err(RecvTimeoutError::Timeout) => {
                if instance.poll()? == InstanceState::Exited {
                    break;
                }
            }
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }

    let (status, output) = instance.wait_output(Some(Duration::from_secs(10)))?;

    common::section("result");
    common::fact("exit code", format!("{:?}", status.code));
    common::fact("signal", format!("{:?}", status.signal));
    common::fact("budget exceeded", budget_exceeded);
    common::fact("stdout bytes", output.stdout.len());
    common::fact("stderr bytes", output.stderr.len());
    common::fact(
        "duration",
        format!("{:?}", instance.duration().unwrap_or_default()),
    );
    common::fact("final state", instance.state());
    if !status.success {
        common::section("stderr");
        eprintln!("{}", common::preview(&output.stderr, 600));
    }

    println!(
        "\nDropping a still-running `Instance` also terminates it; `terminate` makes the \
         shutdown and grace period explicit."
    );
    Ok(())
}
