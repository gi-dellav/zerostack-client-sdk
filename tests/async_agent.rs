#![cfg(feature = "async")]

//! Async agents, checkpoints, and loops.

mod support;

use std::path::Path;

use zerostack_client_sdk::agent::AgentCheckpointStatus;
use zerostack_client_sdk::r#loop::LoopOptions;
use zerostack_client_sdk::{AsyncAgent, AsyncFleet, AsyncLoop, Command, PermissionMode};

const ASYNC_AGENT_STUB: &str = r#"count=0
if [ -f "$ZS_DATA_DIR/attempts" ]; then count=$(cat "$ZS_DATA_DIR/attempts"); fi
count=$((count + 1))
mkdir -p "$ZS_DATA_DIR/sessions"
printf '%s' "$count" > "$ZS_DATA_DIR/attempts"
name=""
session=""
prompt=""
for arg in "$@"; do
  case "$arg" in
    --name=*) name="${arg#--name=}";;
    --session=*) session="${arg#--session=}";;
    --print|--read-only|--no-color) ;;
    -*) ;;
    *) prompt="$arg";;
  esac
done
id="${session:-sess-$count}"
printf '{"id":"%s","name":"%s","messages":[{"role":"assistant","content":"%s"}],"total_input_tokens":%d,"total_output_tokens":%d,"total_cost":0}' \
  "$id" "$name" "$prompt" "$((count * 10))" "$((count * 5))" > "$ZS_DATA_DIR/sessions/$id.json"
echo "attempt:$count session=${session:-none} prompt=$prompt"
if [ "$count" -lt "${STUB_FAIL_UNTIL:-0}" ]; then
  echo "failed attempt $count" >&2
  exit 7
fi"#;

fn command(dir: &Path, name: &str, fail_until: Option<u32>) -> Command {
    let binary = support::stub_with_version(dir, name, ASYNC_AGENT_STUB);
    let command = Command::new(&binary)
        .permission(PermissionMode::ReadOnly)
        .data_dir(dir.join("data"));
    match fail_until {
        Some(count) => command.env("STUB_FAIL_UNTIL", count.to_string()),
        None => command,
    }
}

fn agent(command: &Command, dir: &Path) -> AsyncAgent {
    AsyncAgent::new(command)
        .with_name("async-reviewer")
        .with_checkpoints(dir.join("checkpoints"))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn async_agent_runs_continues_and_reports_history() {
    let dir = support::temp_dir();
    let command = command(dir.path(), "zerostack-async-agent", None);
    let agent = agent(&command, dir.path());

    let first = agent.run("one").await.unwrap();
    assert_eq!(first.session_id(), Some("sess-1"));
    assert_eq!(first.usage.input_tokens, 10);
    assert_eq!(agent.history().await.unwrap().len(), 2);

    let session = agent.latest_session().await.unwrap().unwrap();
    let second = agent.run_continuing(&session, "two").await.unwrap();
    assert_eq!(second.session_id(), Some("sess-1"));
    assert_eq!(second.usage.input_tokens, 10);
    assert!(second.text.contains("attempt:2"), "{}", second.text);

    let latest = agent.latest_checkpoint().await.unwrap().unwrap();
    assert_eq!(latest.status, AgentCheckpointStatus::Succeeded);
    assert_eq!(latest.attempt, 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn async_loop_absorbs_failed_attempts_and_checks_output() {
    let dir = support::temp_dir();
    let command = command(dir.path(), "zerostack-async-loop", Some(2));

    let outcome = AsyncLoop::with_command(&command, |attempt| {
        attempt
            .output
            .as_ref()
            .is_some_and(|output| output.success() && output.text.contains("attempt:2"))
    })
    .with_name("async-raw-loop")
    .with_checkpoints(dir.path().join("checkpoints"))
    .with_options(LoopOptions::default().max_attempts(3))
    .run("fix it")
    .await
    .unwrap();

    assert!(outcome.passed());
    assert_eq!(outcome.exit_code(), 0);
    assert_eq!(outcome.attempts().len(), 2);
    assert_eq!(outcome.attempts()[0].exit_code(), Some(7));
    assert_eq!(
        outcome.checkpoint().unwrap().status,
        AgentCheckpointStatus::Succeeded
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn async_loop_resume_continues_the_checkpointed_session() {
    let dir = support::temp_dir();
    let failing = command(dir.path(), "zerostack-async-resume-a", Some(99));
    let first = AsyncLoop::with_command(&failing, |_| false)
        .with_name("async-resume")
        .with_checkpoints(dir.path().join("checkpoints"))
        .with_options(LoopOptions::default().max_attempts(1))
        .run("keep going")
        .await
        .unwrap();
    assert!(!first.passed());

    let passing = command(dir.path(), "zerostack-async-resume-b", None);
    let second = AsyncLoop::with_command(&passing, |attempt| {
        attempt
            .output
            .as_ref()
            .is_some_and(|output| output.success())
    })
    .with_name("async-resume")
    .with_checkpoints(dir.path().join("checkpoints"))
    .with_options(LoopOptions::default().max_attempts(2))
    .resume_latest()
    .await
    .unwrap();

    assert!(second.passed());
    assert_eq!(second.attempts().len(), 1);
    assert_eq!(
        second.attempts()[0].output.as_ref().unwrap().session_id(),
        Some("sess-1")
    );
    assert_eq!(second.attempts()[0].attempt, 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn async_loop_without_check_uses_exit_status() {
    let dir = support::temp_dir();
    let passing = command(dir.path(), "zerostack-async-no-check-pass", None);
    let outcome = agent(&passing, dir.path())
        .run_loop_without_check("ok")
        .await
        .unwrap();
    assert!(outcome.passed());
    assert_eq!(outcome.attempts().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn async_agent_and_loop_can_run_through_a_fleet() {
    let dir = support::temp_dir();
    let cmd = command(dir.path(), "zerostack-async-fleet", None);
    let agent = agent(&cmd, dir.path());
    let mut fleet = AsyncFleet::new(support::fleet_options(|opts| {
        opts.status_dir = Some(dir.path().join("status"))
    }));

    let out = agent.run_in_fleet(&mut fleet, "hello").await.unwrap();
    assert_eq!(out.code, Some(0));
    assert_eq!(agent.history().await.unwrap().len(), 2);
    assert!(fleet.is_empty());

    let failing = command(dir.path(), "zerostack-async-fleet-loop", Some(3));
    let looped = AsyncLoop::with_command(&failing, |attempt| {
        attempt
            .output
            .as_ref()
            .is_some_and(|output| output.success())
    })
    .with_name("async-fleet-loop")
    .with_checkpoints(dir.path().join("checkpoints-loop"))
    .with_options(LoopOptions::default().max_attempts(3));
    let outcome = looped.run_in_fleet(&mut fleet, "fix").await.unwrap();
    assert!(outcome.passed());
    assert_eq!(outcome.attempts().len(), 2);
    assert!(fleet.is_empty());
}
