//! Fleet: fan out a review across several services.
//!
//! Run with:
//!
//! ```sh
//! cargo run --example fleet
//! ```
//!
//! The fleet bounds concurrency, gives every instance its own status socket
//! and session name, and keeps output available after the processes exit.
//! This is the usual shape of a "review every changed service" job.

mod common;

use std::time::Duration;

use zerostack_client_sdk::PermissionMode;
use zerostack_client_sdk::error::Result;
use zerostack_client_sdk::fleet::{Fleet, FleetOptions};

const SERVICES: &[(&str, &str)] = &[
    (
        "billing",
        r#"pub fn prorate(cents: u64, days_used: u64, days_in_month: u64) -> u64 {
    cents * days_used / days_in_month
}
"#,
    ),
    (
        "auth",
        r#"pub fn is_admin(role: &str) -> bool {
    role == "admin" || role == "root"
}
"#,
    ),
    (
        "notifications",
        r#"pub fn retry_delay(attempt: u32) -> u64 {
    100 * (attempt as u64)
}
"#,
    ),
];

fn main() -> Result<()> {
    let workspace = common::workspace("fleet");
    common::banner(
        "fleet",
        "Three service audits run two at a time, with merged status events and per-run output.",
    );

    for (service, source) in SERVICES {
        common::write_file(&workspace.join(service), "src/lib.rs", source);
    }

    let base = common::command(&workspace, PermissionMode::ReadOnly)?;
    let mut fleet = Fleet::new(FleetOptions::new().max_parallel(2));
    let mut jobs = Vec::new();

    for (service, _) in SERVICES {
        let command = base
            .clone()
            .cwd(workspace.join(service))
            .print()
            .message(format!(
                "Review src/lib.rs in the {service} service. Report the highest-risk defect \
                 first, then one test that would catch it. Be concise."
            ));
        let id = fleet.spawn(&command)?;
        jobs.push((*service, id));
    }

    let snapshots = fleet.wait_all(Some(Duration::from_secs(300)))?;

    common::section("audit results");
    for (service, id) in &jobs {
        let snapshot = snapshots
            .iter()
            .find(|snapshot| snapshot.id == *id)
            .expect("waited instance has a snapshot");
        let exit = snapshot.exit.as_ref().and_then(|status| status.code);
        common::fact(service, format!("state={} exit={exit:?}", snapshot.state));
        if let Some(output) = fleet.output(id) {
            println!("{}", common::preview(&output.stdout, 600));
        }
    }

    common::section("merged lifecycle events");
    let mut events = 0;
    while let Ok((id, signal)) = fleet.events().try_recv() {
        if events < 6 {
            common::fact("event", format!("{id} {signal}"));
        }
        events += 1;
    }
    common::fact("events seen", events);

    let evicted = fleet.remove_finished()?;
    common::fact("evicted", evicted.len());
    println!(
        "\n`remove_finished` releases captured buffers; a long-lived fleet should call it \
         after draining each batch."
    );
    Ok(())
}
