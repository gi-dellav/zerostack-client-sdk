//! Retry-loop edge cases: resume, budgets, checkpoints, and run errors.

mod support;

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use zerostack_client_sdk::Command;
use zerostack_client_sdk::PermissionMode;
use zerostack_client_sdk::agent::Agent;
use zerostack_client_sdk::agent::AgentCheckpointStatus;
use zerostack_client_sdk::error::Error;
use zerostack_client_sdk::fleet::Fleet;
use zerostack_client_sdk::r#loop::{Loop, LoopAttempt, LoopFailure, LoopOptions};

/// Writes one session per attempt and exits non-zero while the attempt counter
/// is below `STUB_FAIL_UNTIL`.
const LOOP_STUB: &str = r#"count=0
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
printf '{"id":"%s","name":"%s","messages":[{"role":"assistant","content":"%s"}]}' \
  "$id" "$name" "$prompt" > "$ZS_DATA_DIR/sessions/$id.json"
echo "attempt:$count session=${session:-none} prompt=$prompt"
if [ "$count" -lt "${STUB_FAIL_UNTIL:-0}" ]; then
  echo "failed attempt $count" >&2
  exit 7
fi"#;

fn command(dir: &Path, name: &str, fail_until: u32) -> Command {
    let binary = support::stub_with_version(dir, name, LOOP_STUB);
    Command::from_binary(&binary)
        .permission(PermissionMode::ReadOnly)
        .data_dir(dir.join("data"))
        .env("STUB_FAIL_UNTIL", fail_until.to_string())
}

fn agent(command: &Command, dir: &Path, name: &str) -> Agent {
    Agent::new(command)
        .with_name(name)
        .with_checkpoints(dir.join("checkpoints"))
}

fn exit_ok(attempt: &LoopAttempt) -> bool {
    attempt.output().is_some_and(|output| output.success())
}

#[test]
fn resuming_a_passed_loop_returns_the_checkpoint_without_running() {
    let dir = support::temp_dir();
    let command = command(dir.path(), "zerostack-loop-resume-pass", 0);
    let agent = agent(&command, dir.path(), "resume-pass");

    let first = Loop::new(agent.clone(), |_| true)
        .with_options(LoopOptions::default().max_attempts(1))
        .run("go")
        .unwrap();
    assert!(first.passed());
    let checkpoint_id = first.checkpoint().unwrap().id.clone();

    let calls = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&calls);
    let second = Loop::new(agent, move |_| {
        seen.fetch_add(1, Ordering::SeqCst);
        false
    })
    .with_options(LoopOptions::default().max_attempts(3))
    .resume_latest()
    .unwrap();

    assert!(second.passed());
    assert!(second.attempts().is_empty());
    assert_eq!(calls.load(Ordering::SeqCst), 0, "the check must not run");
    assert_eq!(second.checkpoint().unwrap().id, checkpoint_id);
}

#[test]
fn resume_from_one_checkpoint_continues_its_attempt_and_session() {
    let dir = support::temp_dir();
    let failing = command(dir.path(), "zerostack-loop-resume-from-a", 99);
    let first = Loop::with_command(&failing, |_| false)
        .with_name("resume-from")
        .with_checkpoints(dir.path().join("checkpoints"))
        .with_options(LoopOptions::default().max_attempts(1))
        .run("keep going")
        .unwrap();
    assert!(!first.passed());
    let checkpoint_id = first.checkpoint().unwrap().id.clone();

    let passing = command(dir.path(), "zerostack-loop-resume-from-b", 0);
    let second = Loop::with_command(&passing, exit_ok)
        .with_name("resume-from")
        .with_checkpoints(dir.path().join("checkpoints"))
        .with_options(LoopOptions::default().max_attempts(1))
        .resume_from("keep going", &checkpoint_id)
        .unwrap();

    assert!(second.passed());
    let attempt = &second.attempts()[0];
    assert_eq!(attempt.attempt, 2);
    assert_eq!(attempt.output().unwrap().session_id(), Some("sess-1"));
    assert!(
        attempt.output().unwrap().text.contains("prompt=keep going"),
        "{}",
        attempt.output().unwrap().text
    );
}

#[test]
fn loop_checkpoints_chain_each_attempt_to_the_previous_final() {
    let dir = support::temp_dir();
    let command = command(dir.path(), "zerostack-loop-chain", 2);
    let agent = agent(&command, dir.path(), "chain");
    let outcome = Loop::new(agent.clone(), |attempt| {
        attempt.output().is_some_and(|output| output.success())
    })
    .with_options(LoopOptions::default().max_attempts(2))
    .run("go")
    .unwrap();
    assert!(outcome.passed());

    let history = agent.history().unwrap();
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
    let succeeded2 = history
        .iter()
        .find(|checkpoint| {
            checkpoint.attempt == 2 && checkpoint.status == AgentCheckpointStatus::Succeeded
        })
        .expect("attempt 2 final checkpoint");

    assert_eq!(failed1.parent_id.as_deref(), Some(running1.id.as_str()));
    assert_eq!(succeeded2.parent_id.as_deref(), Some(running2.id.as_str()));
    assert_eq!(
        running2.parent_id.as_deref(),
        Some(failed1.id.as_str()),
        "a new attempt must follow the previous attempt's final checkpoint"
    );
}

#[test]
fn resume_without_checkpoints_is_an_invalid_arguments_error() {
    let dir = support::temp_dir();
    let command = command(dir.path(), "zerostack-loop-no-history", 0);
    let agent = agent(&command, dir.path(), "no-history");

    let error = Loop::new(agent, exit_ok).resume_latest().unwrap_err();
    assert!(matches!(error, Error::InvalidArgs(_)), "{error}");
    assert!(error.to_string().contains("no checkpoints"), "{error}");
}

#[test]
fn resume_rejects_a_checkpoint_from_another_agent() {
    let dir = support::temp_dir();
    let failing = command(dir.path(), "zerostack-loop-owner", 99);
    let owned = Loop::new(agent(&failing, dir.path(), "owner"), |_| false)
        .with_options(LoopOptions::default().max_attempts(1))
        .run("go")
        .unwrap();
    let checkpoint_id = owned.checkpoint().unwrap().id.clone();

    let passing = command(dir.path(), "zerostack-loop-intruder", 0);
    let error = Loop::new(agent(&passing, dir.path(), "intruder"), exit_ok)
        .resume_from("go", &checkpoint_id)
        .unwrap_err();
    assert!(matches!(error, Error::InvalidArgs(_)), "{error}");
    assert!(error.to_string().contains("belongs to agent"), "{error}");
}

#[test]
fn a_zero_budget_times_out_before_the_first_attempt() {
    let dir = support::temp_dir();
    let command = command(dir.path(), "zerostack-loop-timeout", 0);
    let agent = agent(&command, dir.path(), "timeout");

    let outcome = Loop::new(agent, |_| true)
        .with_options(
            LoopOptions::default()
                .max_attempts(5)
                .max_duration(Duration::ZERO),
        )
        .run("go")
        .unwrap();

    assert!(!outcome.passed());
    assert!(outcome.attempts().is_empty());
    assert!(matches!(outcome.failure(), Some(LoopFailure::TimedOut)));
    let checkpoint = outcome.checkpoint().unwrap();
    assert_eq!(checkpoint.status, AgentCheckpointStatus::Exhausted);
    assert_eq!(checkpoint.error.as_deref(), Some("loop timed out"));
}

#[test]
fn stop_on_run_error_reports_the_failure_without_retrying() {
    let dir = support::temp_dir();
    let missing = support::unused_path(dir.path(), "missing-zerostack");
    let command = Command::from_program(missing).print();
    let agent = Agent::new(&command)
        .with_name("run-error")
        .with_checkpoints(dir.path().join("checkpoints"));

    let outcome = Loop::new(agent, |_| false)
        .with_options(
            LoopOptions::default()
                .max_attempts(3)
                .stop_on_run_error(true),
        )
        .run("go")
        .unwrap();

    assert!(!outcome.passed());
    assert_eq!(outcome.attempts().len(), 1);
    assert!(matches!(outcome.failure(), Some(LoopFailure::RunError(_))));
    let attempt = &outcome.attempts()[0];
    assert!(attempt.output().is_none());
    assert!(attempt.error.is_some(), "{attempt:#?}");
    assert_eq!(
        outcome.checkpoint().unwrap().status,
        AgentCheckpointStatus::Error
    );
}

#[test]
fn run_errors_are_retried_when_stop_on_run_error_is_off() {
    let dir = support::temp_dir();
    let missing = support::unused_path(dir.path(), "missing-zerostack");
    let command = Command::from_program(missing).print();
    let agent = Agent::new(&command)
        .with_name("run-error-retry")
        .with_checkpoints(dir.path().join("checkpoints"));

    let outcome = Loop::new(agent, |_| false)
        .with_options(LoopOptions::default().max_attempts(2))
        .run("go")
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

#[test]
fn disabling_checkpoints_writes_no_checkpoint_files() {
    let dir = support::temp_dir();
    let command = command(dir.path(), "zerostack-loop-no-checkpoint", 99);
    let agent = agent(&command, dir.path(), "no-checkpoint");

    let outcome = Loop::new(agent.clone(), |_| false)
        .with_options(LoopOptions::default().max_attempts(2).checkpoint(false))
        .run("go")
        .unwrap();

    assert!(!outcome.passed());
    assert!(outcome.checkpoint().is_none());
    assert!(agent.history().unwrap().is_empty());
}

#[test]
fn a_loop_without_checkpoints_skips_the_store_entirely() {
    let dir = support::temp_dir();
    let command = command(dir.path(), "zerostack-loop-agent-opt-out", 0);
    let agent = Agent::new(&command)
        .with_name("agent-opt-out")
        .with_checkpoints(dir.path().join("checkpoints"))
        .without_checkpoints();

    let outcome = Loop::new(agent.clone(), exit_ok).run("go").unwrap();

    assert!(outcome.passed());
    assert!(outcome.checkpoint().is_none());
    assert!(agent.history().unwrap().is_empty());
}

#[test]
fn a_named_session_is_used_for_the_first_attempt() {
    let dir = support::temp_dir();
    let command = command(dir.path(), "zerostack-loop-session-name", 0);
    let agent = agent(&command, dir.path(), "session-name");

    let outcome = Loop::new(agent, exit_ok)
        .with_options(LoopOptions::default().session_name("named-run"))
        .run("go")
        .unwrap();

    let output = outcome.attempts()[0].output().unwrap();
    assert_eq!(output.session.as_ref().unwrap().name, "named-run");
}

#[test]
fn continue_session_off_starts_a_new_session_per_attempt() {
    let dir = support::temp_dir();
    let command = command(dir.path(), "zerostack-loop-new-session", 99);
    let agent = agent(&command, dir.path(), "new-session");

    let outcome = Loop::new(agent, |_| false)
        .with_options(
            LoopOptions::default()
                .max_attempts(2)
                .continue_session(false),
        )
        .run("go")
        .unwrap();

    let first = outcome.attempts()[0].output().unwrap();
    let second = outcome.attempts()[1].output().unwrap();
    assert_eq!(first.session_id(), Some("sess-1"));
    assert_eq!(second.session_id(), Some("sess-2"));
}

#[test]
fn loop_options_builders_set_every_field() {
    let options = LoopOptions::new()
        .max_attempts(5)
        .max_duration(Duration::from_secs(3))
        .retry_delay(Duration::from_millis(4))
        .checkpoint(false)
        .continue_session(false)
        .stop_on_run_error(true)
        .session_name("job");

    assert_eq!(options.max_attempts, 5);
    assert_eq!(options.max_duration, Some(Duration::from_secs(3)));
    assert_eq!(options.retry_delay, Duration::from_millis(4));
    assert!(!options.checkpoint);
    assert!(!options.continue_session);
    assert!(options.stop_on_run_error);
    assert_eq!(options.session_name.as_deref(), Some("job"));

    let defaults = LoopOptions::new();
    assert_eq!(defaults.max_attempts, 3);
    assert!(defaults.max_duration.is_none());
    assert!(defaults.checkpoint);
    assert!(defaults.continue_session);
    assert!(!defaults.stop_on_run_error);
    assert!(defaults.session_name.is_none());
}

#[test]
fn command_loop_constructors_expose_the_agent_and_debug_shape() {
    let dir = support::temp_dir();
    let command = command(dir.path(), "zerostack-loop-constructors", 0);

    let named = Loop::with_command_named(&command, "named-loop", exit_ok)
        .with_checkpoints(dir.path().join("checkpoints-named"));
    assert_eq!(named.agent().name(), "named-loop");
    assert_eq!(named.command().program(), command.program());
    assert!(format!("{named:?}").contains("Loop"));

    let outcome = named.run("go").unwrap();
    assert_eq!(outcome.checkpoint().unwrap().agent, "named-loop");

    let without_check = Loop::with_command_without_check(&command)
        .with_name("without-check")
        .with_checkpoints(dir.path().join("checkpoints-without-check"));
    assert_eq!(without_check.options(), &LoopOptions::default());
    assert!(without_check.run("go").unwrap().passed());
}

#[test]
fn resume_in_fleet_continues_the_checkpointed_session() {
    let dir = support::temp_dir();
    let failing = command(dir.path(), "zerostack-loop-fleet-resume-a", 99);
    let first = Loop::with_command(&failing, |_| false)
        .with_name("fleet-resume")
        .with_checkpoints(dir.path().join("checkpoints"))
        .with_options(LoopOptions::default().max_attempts(1))
        .run("keep going")
        .unwrap();
    assert!(!first.passed());

    let passing = command(dir.path(), "zerostack-loop-fleet-resume-b", 0);
    let mut fleet = Fleet::new(support::fleet_options(|opts| {
        opts.status_dir = Some(dir.path().join("status"));
    }));
    let second = Loop::with_command(&passing, exit_ok)
        .with_name("fleet-resume")
        .with_checkpoints(dir.path().join("checkpoints"))
        .with_options(LoopOptions::default().max_attempts(1))
        .resume_in_fleet(&mut fleet, "keep going")
        .unwrap();

    assert!(second.passed());
    let attempt = &second.attempts()[0];
    assert_eq!(attempt.attempt, 2);
    assert_eq!(attempt.output().unwrap().session_id(), Some("sess-1"));
    assert!(fleet.is_empty());
}

#[test]
fn resume_latest_in_fleet_uses_the_stored_prompt() {
    let dir = support::temp_dir();
    let failing = command(dir.path(), "zerostack-loop-fleet-latest-a", 99);
    Loop::with_command(&failing, |_| false)
        .with_name("fleet-latest")
        .with_checkpoints(dir.path().join("checkpoints"))
        .with_options(LoopOptions::default().max_attempts(1))
        .run("stored prompt")
        .unwrap();

    let passing = command(dir.path(), "zerostack-loop-fleet-latest-b", 0);
    let mut fleet = Fleet::new(support::fleet_options(|opts| {
        opts.status_dir = Some(dir.path().join("status"));
    }));
    let outcome = Loop::with_command(&passing, exit_ok)
        .with_name("fleet-latest")
        .with_checkpoints(dir.path().join("checkpoints"))
        .with_options(LoopOptions::default().max_attempts(1))
        .resume_latest_in_fleet(&mut fleet)
        .unwrap();

    assert!(outcome.passed());
    let text = &outcome.attempts()[0].output().unwrap().text;
    assert!(text.contains("prompt=stored prompt"), "{text}");
}
