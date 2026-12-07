//! Loop: retry until a Rust check passes.
//!
//! Run with:
//!
//! ```sh
//! cargo run --example loop
//! ```
//!
//! A failed attempt is data, not an exception. The loop continues the same
//! session, feeds the previous answer into the next prompt, and records every
//! attempt as a checkpoint. The check itself is ordinary Rust, which is how a
//! real workflow would run tests, lint a file, or call an HTTP health check.

mod common;

use std::time::Duration;

use zerostack_client_sdk::PermissionMode;
use zerostack_client_sdk::agent::Agent;
use zerostack_client_sdk::error::Result;
use zerostack_client_sdk::r#loop::{Loop, LoopOptions};

const CHECK_DOC: &str = r#"# Release health check

The check passes only when `service/health.txt` is exactly:

    status=healthy

The current file is intentionally broken so the loop has work to do.
"#;

fn main() -> Result<()> {
    let workspace = common::workspace("loop");
    common::banner(
        "loop",
        "An agent fixes a failing health check, with checkpointed retries and backoff.",
    );
    common::write_file(&workspace, "CHECK.md", CHECK_DOC);
    common::write_file(&workspace, "service/health.txt", "status=broken\n");

    let command = common::command(&workspace, PermissionMode::AcceptAll)?;
    let agent = Agent::new(&command)
        .with_name("shipshape-fixer")
        .with_checkpoints(workspace.join("checkpoints"));

    let health_file = workspace.join("service/health.txt");
    let check_path = health_file.clone();

    let outcome = Loop::new(agent.clone(), move |attempt| {
        if let Some(output) = attempt.output()
            && !output.success()
        {
            eprintln!("attempt {} exited with {:?}", attempt.attempt, output.code);
        }
        std::fs::read_to_string(&check_path).is_ok_and(|text| text.trim() == "status=healthy")
    })
    .with_options(LoopOptions::default().max_attempts(4))
    .with_prompt_fn(|attempt| {
        attempt.output().map(|output| {
            format!(
                "The release check still fails. The previous answer was:\n\n{}\n\n\
                 Replace the entire contents of service/health.txt with exactly \
                 `status=healthy`. Use your file tools; do not add notes or explanations.",
                common::preview(&output.text, 800)
            )
        })
    })
    .on_attempt_start(|attempt| println!("starting attempt {attempt}"))
    .on_attempt_end(|attempt| {
        println!(
            "attempt {} finished: exit={:?} check={:?}",
            attempt.attempt,
            attempt.exit_code(),
            attempt.check_passed
        );
    })
    .with_backoff(|attempt| Duration::from_millis(150 * u64::from(attempt)))
    .run(
        "Read CHECK.md and service/health.txt. The release check wants the whole file to be \
         exactly `status=healthy`. Replace service/health.txt with that content. Do not change \
         any other file.",
    )?;

    common::section("attempts");
    for attempt in outcome.attempts() {
        common::fact(
            &format!("attempt {}", attempt.attempt),
            format!(
                "exit={:?} check={:?} session={}",
                attempt.exit_code(),
                attempt.check_passed,
                attempt
                    .output()
                    .and_then(|output| output.session_id())
                    .unwrap_or("<none>")
            ),
        );
    }

    common::section("outcome");
    common::fact("passed", outcome.passed());
    common::fact("process exit", outcome.exit_code());
    common::fact("reason", format!("{:?}", outcome.failure()));
    if let Some(checkpoint) = outcome.checkpoint() {
        common::fact(
            "checkpoint",
            format!("{:?} attempt={}", checkpoint.status, checkpoint.attempt),
        );
    }
    common::fact("history", agent.history()?.len());

    println!(
        "\nOn failure the same loop can be resumed later; a succeeded checkpoint returns \
         `Passed` without starting another process."
    );
    Ok(())
}
