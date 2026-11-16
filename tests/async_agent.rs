#![cfg(feature = "async")]

//! Async agents, checkpoints, and loops.

mod support;

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use zerostack_client_sdk::Command;
use zerostack_client_sdk::PermissionMode;
use zerostack_client_sdk::agent::AgentCheckpointStatus;
use zerostack_client_sdk::asynchronous::AsyncAgent;
use zerostack_client_sdk::asynchronous::AsyncFleet;
use zerostack_client_sdk::asynchronous::AsyncLoop;
use zerostack_client_sdk::r#loop::{LoopAttempt, LoopFailure, LoopOptions};
use zerostack_client_sdk::run::RunOptions;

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

fn command(dir: &Path, name: &str, fail_until: impl Into<Option<u32>>) -> Command {
    let binary = support::stub_with_version(dir, name, ASYNC_AGENT_STUB);
    let command = Command::from_binary(&binary)
        .permission(PermissionMode::ReadOnly)
        .data_dir(dir.join("data"));
    match fail_until.into() {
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

fn exit_ok(attempt: &LoopAttempt) -> bool {
    attempt.output().is_some_and(|output| output.success())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn async_resume_latest_ignores_other_agents_in_a_shared_checkpoint_dir() {
    let dir = support::temp_dir();
    let command = command(dir.path(), "zerostack-async-shared", None);
    let checkpoints = dir.path().join("shared-checkpoints");
    let first = AsyncAgent::new(&command)
        .with_name("first-agent")
        .with_checkpoints(&checkpoints);
    let second = AsyncAgent::new(&command)
        .with_name("second-agent")
        .with_checkpoints(&checkpoints);

    first.run("one").await.unwrap();
    tokio::time::sleep(Duration::from_millis(5)).await;
    second.run("two").await.unwrap();

    let resumed = first.resume_latest("three").await.unwrap();
    assert_eq!(resumed.session_id(), Some("sess-1"));
    assert!(resumed.text.contains("attempt:3"), "{}", resumed.text);
    assert_eq!(
        first.latest_checkpoint().await.unwrap().unwrap().agent,
        "first-agent"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn async_loop_checkpoints_chain_each_attempt_to_the_previous_final() {
    let dir = support::temp_dir();
    let command = command(dir.path(), "zerostack-async-chain", 2);
    let agent = AsyncAgent::new(&command)
        .with_name("async-chain")
        .with_checkpoints(dir.path().join("checkpoints"));
    let outcome = AsyncLoop::new(agent.clone(), |attempt| {
        attempt.output().is_some_and(|output| output.success())
    })
    .with_options(LoopOptions::default().max_attempts(2))
    .run("go")
    .await
    .unwrap();
    assert!(outcome.passed());

    let history = agent.history().await.unwrap();
    let running1 = history
        .iter()
        .find(|checkpoint| {
            checkpoint.attempt == 1 && checkpoint.status == AgentCheckpointStatus::Running
        })
        .expect("attempt 1 running checkpoint");
    let failed1 = history
        .iter()
        .find(|checkpoint| {
            checkpoint.attempt == 1 && checkpoint.status == AgentCheckpointStatus::Failed
        })
        .expect("attempt 1 final checkpoint");
    let running2 = history
        .iter()
        .find(|checkpoint| {
            checkpoint.attempt == 2 && checkpoint.status == AgentCheckpointStatus::Running
        })
        .expect("attempt 2 running checkpoint");
    assert_eq!(failed1.parent_id.as_deref(), Some(running1.id.as_str()));
    assert_eq!(
        running2.parent_id.as_deref(),
        Some(failed1.id.as_str()),
        "a new attempt must follow the previous attempt's final checkpoint"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn async_agent_constructors_and_accessors_are_available() {
    let dir = support::temp_dir();
    let command = command(dir.path(), "zerostack-async-accessors", 0);
    let agent = AsyncAgent::new(&command)
        .with_options(RunOptions::default().timeout(Duration::from_secs(30)))
        .with_name("async-accessors")
        .with_checkpoints(dir.path().join("checkpoints"))
        .without_checkpoints();

    assert_eq!(agent.name(), "async-accessors");
    assert!(!agent.checkpoints_enabled());
    assert_eq!(agent.options().timeout, Duration::from_secs(30));
    assert_eq!(agent.command().program(), command.program());
    assert_eq!(agent.checkpoints().dir(), dir.path().join("checkpoints"));
    let _ = agent.sessions();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn async_agent_helpers_continue_and_resume() {
    let dir = support::temp_dir();
    let command = command(dir.path(), "zerostack-async-helpers", 0);
    let agent = agent(&command, dir.path());

    let first = agent.run("one").await.unwrap();
    assert_eq!(first.session_id(), Some("sess-1"));

    let session = agent.load_session("sess-1").await.unwrap().unwrap();
    let second = agent.run_continuing(&session, "two").await.unwrap();
    assert_eq!(second.session_id(), Some("sess-1"));
    assert_eq!(second.usage.input_tokens, 10);
    assert!(second.text.contains("attempt:2"), "{}", second.text);

    let third = agent.continue_session("sess-1", "three").await.unwrap();
    assert!(third.text.contains("attempt:3"), "{}", third.text);
    let fourth = agent.continue_latest("four").await.unwrap();
    assert!(fourth.text.contains("attempt:4"), "{}", fourth.text);

    let latest = agent.latest_checkpoint().await.unwrap().unwrap();
    let resumed = agent.resume(&latest, "five").await.unwrap();
    assert!(resumed.text.contains("attempt:5"), "{}", resumed.text);
    let resumed_from = agent.resume_from(&latest.id, "six").await.unwrap();
    assert!(
        resumed_from.text.contains("attempt:6"),
        "{}",
        resumed_from.text
    );
    let resumed_latest = agent.resume_latest("seven").await.unwrap();
    assert!(
        resumed_latest.text.contains("attempt:7"),
        "{}",
        resumed_latest.text
    );

    agent.save_checkpoint(&latest).await.unwrap();
    assert!(!agent.history().await.unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn async_loop_resume_short_circuits_after_success() {
    let dir = support::temp_dir();
    let command = command(dir.path(), "zerostack-async-resume-pass", 0);
    let agent = agent(&command, dir.path());

    let first = AsyncLoop::new(agent.clone(), |_| true)
        .with_options(LoopOptions::default().max_attempts(1))
        .run("go")
        .await
        .unwrap();
    assert!(first.passed());
    let checkpoint_id = first.checkpoint().unwrap().id.clone();

    let calls = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&calls);
    let second = AsyncLoop::new(agent, move |_| {
        seen.fetch_add(1, Ordering::SeqCst);
        false
    })
    .with_options(LoopOptions::default().max_attempts(3))
    .resume_latest()
    .await
    .unwrap();

    assert!(second.passed());
    assert!(second.attempts().is_empty());
    assert_eq!(calls.load(Ordering::SeqCst), 0, "the check must not run");
    assert_eq!(second.checkpoint().unwrap().id, checkpoint_id);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn async_loop_resume_from_one_checkpoint_continues_the_attempt() {
    let dir = support::temp_dir();
    let failing = command(dir.path(), "zerostack-async-resume-from-a", 99);
    let first = AsyncLoop::with_command(&failing, |_| false)
        .with_name("async-resume-from")
        .with_checkpoints(dir.path().join("checkpoints"))
        .with_options(LoopOptions::default().max_attempts(1))
        .run("keep going")
        .await
        .unwrap();
    assert!(!first.passed());
    let checkpoint_id = first.checkpoint().unwrap().id.clone();

    let passing = command(dir.path(), "zerostack-async-resume-from-b", 0);
    let second = AsyncLoop::with_command(&passing, exit_ok)
        .with_name("async-resume-from")
        .with_checkpoints(dir.path().join("checkpoints"))
        .with_options(LoopOptions::default().max_attempts(1))
        .resume_from("keep going", &checkpoint_id)
        .await
        .unwrap();

    assert!(second.passed());
    let attempt = &second.attempts()[0];
    assert_eq!(attempt.attempt, 2);
    assert_eq!(attempt.output().unwrap().session_id(), Some("sess-1"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn async_loop_zero_budget_times_out_before_the_first_attempt() {
    let dir = support::temp_dir();
    let command = command(dir.path(), "zerostack-async-timeout", 0);
    let agent = agent(&command, dir.path());

    let outcome = AsyncLoop::new(agent, |_| true)
        .with_options(
            LoopOptions::default()
                .max_attempts(5)
                .max_duration(Duration::ZERO),
        )
        .run("go")
        .await
        .unwrap();

    assert!(!outcome.passed());
    assert!(outcome.attempts().is_empty());
    assert!(matches!(outcome.failure(), Some(LoopFailure::TimedOut)));
    assert_eq!(
        outcome.checkpoint().unwrap().status,
        AgentCheckpointStatus::Exhausted
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn async_loop_stop_on_run_error_reports_without_retrying() {
    let dir = support::temp_dir();
    let missing = support::unused_path(dir.path(), "missing-zerostack");
    let command = Command::from_program(missing).print();
    let agent = AsyncAgent::new(&command)
        .with_name("async-run-error")
        .with_checkpoints(dir.path().join("checkpoints"));

    let outcome = AsyncLoop::new(agent, |_| false)
        .with_options(
            LoopOptions::default()
                .max_attempts(3)
                .stop_on_run_error(true),
        )
        .run("go")
        .await
        .unwrap();

    assert!(!outcome.passed());
    assert_eq!(outcome.attempts().len(), 1);
    assert!(matches!(outcome.failure(), Some(LoopFailure::RunError(_))));
    assert!(outcome.attempts()[0].error.is_some());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn async_loop_retries_run_errors_when_stop_on_run_error_is_off() {
    let dir = support::temp_dir();
    let missing = support::unused_path(dir.path(), "missing-zerostack");
    let command = Command::from_program(missing).print();
    let agent = AsyncAgent::new(&command)
        .with_name("async-run-error-retry")
        .with_checkpoints(dir.path().join("checkpoints"));

    let outcome = AsyncLoop::new(agent, |_| false)
        .with_options(LoopOptions::default().max_attempts(2))
        .run("go")
        .await
        .unwrap();

    assert!(!outcome.passed());
    assert!(matches!(
        outcome.failure(),
        Some(LoopFailure::AttemptsExhausted)
    ));
    assert_eq!(outcome.attempts().len(), 2);
    assert!(
        outcome
            .attempts()
            .iter()
            .all(|attempt| attempt.output().is_none() && attempt.error.is_some())
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn async_loop_without_checkpoints_writes_nothing() {
    let dir = support::temp_dir();
    let command = command(dir.path(), "zerostack-async-no-checkpoint", 99);
    let agent = agent(&command, dir.path());

    let outcome = AsyncLoop::new(agent.clone(), |_| false)
        .with_options(LoopOptions::default().max_attempts(2).checkpoint(false))
        .run("go")
        .await
        .unwrap();

    assert!(!outcome.passed());
    assert!(outcome.checkpoint().is_none());
    assert!(agent.history().await.unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn async_loop_command_constructors_expose_the_agent_and_debug_shape() {
    let dir = support::temp_dir();
    let command = command(dir.path(), "zerostack-async-constructors", 0);

    let named = AsyncLoop::with_command_named(&command, "async-named", exit_ok)
        .with_checkpoints(dir.path().join("checkpoints-named"));
    assert_eq!(named.agent().name(), "async-named");
    assert_eq!(named.command().program(), command.program());
    assert!(format!("{named:?}").contains("AsyncLoop"));
    assert_eq!(named.options(), &LoopOptions::default());

    let outcome = named.run("go").await.unwrap();
    assert_eq!(outcome.checkpoint().unwrap().agent, "async-named");

    let without_check = AsyncLoop::with_command_without_check(&command)
        .with_name("async-without-check")
        .with_checkpoints(dir.path().join("checkpoints-without-check"));
    assert!(without_check.run("go").await.unwrap().passed());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn async_loop_resume_in_fleet_and_latest_in_fleet() {
    let dir = support::temp_dir();
    let failing = command(dir.path(), "zerostack-async-fleet-resume-a", 99);
    AsyncLoop::with_command(&failing, |_| false)
        .with_name("async-fleet-resume")
        .with_checkpoints(dir.path().join("checkpoints"))
        .with_options(LoopOptions::default().max_attempts(1))
        .run("keep going")
        .await
        .unwrap();

    let passing = command(dir.path(), "zerostack-async-fleet-resume-b", 0);
    let mut fleet = AsyncFleet::new(support::fleet_options(|opts| {
        opts.status_dir = Some(dir.path().join("status"));
    }));
    let outcome = AsyncLoop::with_command(&passing, exit_ok)
        .with_name("async-fleet-resume")
        .with_checkpoints(dir.path().join("checkpoints"))
        .with_options(LoopOptions::default().max_attempts(1))
        .resume_in_fleet(&mut fleet, "keep going")
        .await
        .unwrap();
    assert!(outcome.passed());
    assert_eq!(outcome.attempts()[0].attempt, 2);
    assert_eq!(
        outcome.attempts()[0].output().unwrap().session_id(),
        Some("sess-1")
    );
    assert!(fleet.is_empty());

    let mut latest_fleet = AsyncFleet::new(support::fleet_options(|opts| {
        opts.status_dir = Some(dir.path().join("status-latest"));
    }));

    let failing_latest = command(dir.path(), "zerostack-async-fleet-latest-a", 99);
    AsyncLoop::with_command(&failing_latest, |_| false)
        .with_name("async-fleet-latest")
        .with_checkpoints(dir.path().join("checkpoints-latest-run"))
        .with_options(LoopOptions::default().max_attempts(1))
        .run("stored prompt")
        .await
        .unwrap();
    let passing_latest = command(dir.path(), "zerostack-async-fleet-latest-b", 0);
    let resumed = AsyncLoop::with_command(&passing_latest, exit_ok)
        .with_name("async-fleet-latest")
        .with_checkpoints(dir.path().join("checkpoints-latest-run"))
        .with_options(LoopOptions::default().max_attempts(1))
        .resume_latest_in_fleet(&mut latest_fleet)
        .await
        .unwrap();
    assert!(resumed.passed());
    let text = &resumed.attempts()[0].output().unwrap().text;
    assert!(text.contains("prompt=stored prompt"), "{text}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn async_loop_resume_from_in_fleet_continues_the_checkpoint() {
    let dir = support::temp_dir();
    let failing = command(dir.path(), "zerostack-async-fleet-from-a", 99);
    let first = AsyncLoop::with_command(&failing, |_| false)
        .with_name("async-fleet-from")
        .with_checkpoints(dir.path().join("checkpoints"))
        .with_options(LoopOptions::default().max_attempts(1))
        .run("keep going")
        .await
        .unwrap();
    let checkpoint_id = first.checkpoint().unwrap().id.clone();

    let passing = command(dir.path(), "zerostack-async-fleet-from-b", 0);
    let mut fleet = AsyncFleet::new(support::fleet_options(|opts| {
        opts.status_dir = Some(dir.path().join("status"));
    }));
    let outcome = AsyncLoop::with_command(&passing, exit_ok)
        .with_name("async-fleet-from")
        .with_checkpoints(dir.path().join("checkpoints"))
        .with_options(LoopOptions::default().max_attempts(1))
        .resume_from_in_fleet(&mut fleet, "keep going", &checkpoint_id)
        .await
        .unwrap();

    assert!(outcome.passed());
    assert_eq!(outcome.attempts()[0].attempt, 2);
    assert!(fleet.is_empty());
}
