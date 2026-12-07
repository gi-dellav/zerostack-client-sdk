//! Agent: a named reviewer with durable checkpoints.
//!
//! Run with:
//!
//! ```sh
//! cargo run --example agent
//! ```
//!
//! The agent reviews a tiny sandbox project, then continues the same session
//! for a follow-up. Every attempt is checkpointed under the sandbox, so a
//! later process can inspect the history or resume the work.

mod common;

use zerostack_client_sdk::PermissionMode;
use zerostack_client_sdk::agent::{Agent, AgentCheckpointStatus};
use zerostack_client_sdk::error::Result;

const REVIEW_POLICY: &str = r#"# Review policy

- Report findings as `file:line`, severity, and a concrete fix.
- Check boundary conditions, unchecked arithmetic, and missing validation.
- Mention missing tests for each confirmed defect.
- Do not edit files; this review is read-only.
"#;

const INVOICE_SOURCE: &str = r#"pub struct LineItem {
    pub description: String,
    pub amount_cents: u64,
    pub quantity: u64,
}

pub fn invoice_total(lines: &[LineItem]) -> u64 {
    lines.iter().map(|line| line.amount_cents).sum()
}

pub fn late_fee(total_cents: u64, days_late: u64) -> u64 {
    if days_late > 30 {
        total_cents / 10
    } else {
        0
    }
}

pub fn parse_amount(raw: &str) -> u64 {
    raw.parse().unwrap()
}
"#;

fn main() -> Result<()> {
    let workspace = common::workspace("agent");
    common::banner(
        "agent",
        "A checkpointed code reviewer: first pass, follow-up, then history.",
    );
    common::write_file(&workspace, "REVIEW.md", REVIEW_POLICY);
    common::write_file(&workspace, "src/invoice.rs", INVOICE_SOURCE);

    let command = common::command(&workspace, PermissionMode::ReadOnly)?;
    let agent = Agent::new(&command)
        .with_name("shipshape-reviewer")
        .with_checkpoints(workspace.join("checkpoints"));

    let review = agent.run(
        "Review src/invoice.rs against REVIEW.md. Order findings by severity, include a \
         test recommendation for each one, and keep the response under 250 words.",
    )?;

    common::section("review");
    println!("{}", review.text);
    common::section("first turn");
    common::fact("session", review.session_id().unwrap_or("<none>"));
    common::fact("exit code", review.code.unwrap_or(-1));
    common::fact("tokens", review.usage.total_tokens());
    common::fact("cost", format!("${:.4}", review.usage.cost_usd));

    let follow_up = agent.continue_latest(
        "Turn the highest-severity finding into a minimal patch and name the test that would \
         catch it. Answer in under 200 words.",
    )?;

    common::section("follow-up in the same session");
    println!("{}", follow_up.text);
    common::fact("session", follow_up.session_id().unwrap_or("<none>"));
    common::fact("tokens", follow_up.usage.total_tokens());

    common::section("durable checkpoints");
    let history = agent.history()?;
    common::fact("checkpoints", history.len());
    for checkpoint in history.iter().take(4) {
        let status = match checkpoint.status {
            AgentCheckpointStatus::Running => "running",
            AgentCheckpointStatus::Succeeded => "succeeded",
            AgentCheckpointStatus::Failed => "failed",
            AgentCheckpointStatus::Error => "error",
            AgentCheckpointStatus::Exhausted => "exhausted",
            _ => "unknown",
        };
        common::fact(
            &format!("attempt {}", checkpoint.attempt),
            format!(
                "{status} session={}",
                checkpoint.session_id().unwrap_or("<none>")
            ),
        );
    }

    println!(
        "\nA later process can call `agent.resume_latest(..)` or read `agent.history()` \
         to continue from this checkpoint."
    );
    Ok(())
}
