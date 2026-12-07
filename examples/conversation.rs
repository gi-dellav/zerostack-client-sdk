//! Conversation: multi-turn support work across separate processes.
//!
//! Run with:
//!
//! ```sh
//! cargo run --example conversation
//! ```
//!
//! Each turn is still one headless `-p` process. The conversation keeps the
//! session id between turns, then resumes the same session from a fresh
//! `Conversation` to show how a web handler or CLI command can pick it up
//! later.

mod common;

use zerostack_client_sdk::PermissionMode;
use zerostack_client_sdk::conversation::Conversation;
use zerostack_client_sdk::error::Result;

const TICKET: &str = r#"# Ticket 1042

Service: checkout-api
Environment: staging

The first deploy after credential rotation failed. The container logs end at:

    Error: listen EADDRINUSE: address already in use :::3000

Rollback is available. The customer-facing checkout flow is currently healthy.
"#;

fn main() -> Result<()> {
    let workspace = common::workspace("conversation");
    common::banner(
        "conversation",
        "A support agent asks questions, proposes a fix, and resumes the ticket later.",
    );
    common::write_file(&workspace, "ticket.md", TICKET);

    let command = common::command(&workspace, PermissionMode::ReadOnly)?;

    {
        let mut conversation = Conversation::with_name(&command, "support-ticket-1042")?;
        let turns = [
            "Read ticket.md. Ask the two questions you need to diagnose the failed deploy.",
            "The previous container was still shutting down when the new one started. \
             What should we change so this cannot happen again?",
            "Give the on-call a three-step checklist and one rollback criterion. Be concise.",
        ];

        for (index, prompt) in turns.iter().enumerate() {
            let turn = conversation.send(prompt)?;
            common::section(&format!("turn {}", index + 1));
            println!("{}", turn.output.text);
            if let Some(session) = &turn.session {
                common::fact("session", &session.id);
                common::fact("messages", session.messages.len());
                common::fact(
                    "total tokens",
                    session.total_input_tokens + session.total_output_tokens,
                );
                common::fact("total cost", format!("${:.4}", session.total_cost));
            }
        }
    }

    common::section("resumed in a fresh conversation");
    let mut resumed = Conversation::resume(&command, "support-ticket-1042")?;
    common::fact("session", resumed.session_id().unwrap_or("<none>"));
    let turn = resumed.send("Summarise the resolution in one sentence for the ticket log.")?;
    println!("{}", turn.output.text);

    println!(
        "\nThe session file is the hand-off point: a later process only needs the ticket \
         name, not the earlier Conversation value."
    );
    Ok(())
}
