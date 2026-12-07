//! Async: run release gates concurrently, then compose the notes.
//!
//! Run with:
//!
//! ```sh
//! cargo run --features async --example async_workflow
//! ```
//!
//! `AsyncAgent` futures run on the Tokio runtime, so the three specialist
//! reviews overlap instead of waiting for each other. Their summaries feed an
//! `AsyncConversation` that keeps a second session for the release notes.

mod common;

use zerostack_client_sdk::PermissionMode;
use zerostack_client_sdk::asynchronous::{AsyncAgent, AsyncConversation};
use zerostack_client_sdk::error::Result;

const RELEASE_DIFF: &str = r#"diff --git a/src/api.rs b/src/api.rs
@@ -42,9 +42,11 @@ pub async fn export_report(id: &str) -> Result<Report> {
-    require_scope(&user, "reports:read")?;
     let report = store.load(id).await?;
+    for row in &report.rows {
+        let owner = store.load_owner(row.owner_id).await?;
+        audit_log.write(row.id, owner.email).await?;
+    }
     Ok(report)
 }
diff --git a/docs/cli.md b/docs/cli.md
@@ -8,6 +8,8 @@
+--export-format <json|csv>
+
 Run `zerostack --help` for every flag.
"#;

#[tokio::main]
async fn main() -> Result<()> {
    let workspace = common::workspace("async_workflow");
    common::banner(
        "async_workflow",
        "Three release gates run concurrently, then a conversation drafts the notes.",
    );
    common::write_file(&workspace, "release.diff", RELEASE_DIFF);

    let command = common::command(&workspace, PermissionMode::ReadOnly)?;
    let agent = |name: &str| {
        AsyncAgent::new(&command)
            .with_name(format!("shipshape-{name}"))
            .with_checkpoints(workspace.join("checkpoints").join(name))
    };

    let security_agent = agent("security");
    let performance_agent = agent("performance");
    let docs_agent = agent("docs");

    common::section("release gates");
    let (security, performance, docs) = tokio::join!(
        security_agent.run(
            "Review release.diff for security regressions. Report only high-signal findings \
             with a concrete fix. Keep it under 120 words."
        ),
        performance_agent.run(
            "Review release.diff for performance regressions. Focus on queries, allocations, \
             and hot paths. Keep it under 120 words."
        ),
        docs_agent.run(
            "Review release.diff for user-facing documentation gaps. Name the missing docs \
             and where they belong. Keep it under 120 words."
        ),
    );

    let mut summaries = Vec::new();
    for (label, result) in [
        ("security", security),
        ("performance", performance),
        ("docs", docs),
    ] {
        match result {
            Ok(output) => {
                common::fact(
                    label,
                    format!(
                        "tokens={} session={}",
                        output.usage.total_tokens(),
                        output.session_id().unwrap_or("<none>")
                    ),
                );
                println!("{}", common::preview(&output.text, 450));
                summaries.push(format!("{label}: {}", common::preview(&output.text, 500)));
            }
            Err(error) => common::fact(label, format!("failed: {error}")),
        }
    }

    common::section("release notes");
    let mut notes = AsyncConversation::with_name(&command, "release-notes-2-4-0")?;
    let prompt = format!(
        "Here are the release gate summaries:\n\n{}\n\nDraft release notes for 2.4.0 with \
         one short section per gate. Do not invent fixes that are not in the summaries.",
        summaries.join("\n\n")
    );
    let draft = notes.send(&prompt).await?;
    println!("{}", draft.output.text);

    let edit = notes
        .send("Condense that to three bullets and add a one-line rollback note.")
        .await?;
    println!("\n{}", edit.output.text);

    common::section("session totals");
    if let Some(session) = edit.session.as_ref() {
        common::fact("session", &session.id);
        common::fact(
            "tokens",
            session.total_input_tokens + session.total_output_tokens,
        );
        common::fact("cost", format!("${:.4}", session.total_cost));
    }
    common::fact(
        "security checkpoints",
        security_agent.history().await?.len(),
    );

    println!(
        "\nThe agents use the same checkpoint format as the sync API; only their I/O and \
         waiting are asynchronous."
    );
    Ok(())
}
