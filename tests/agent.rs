//! Configured agents, checkpointed retries, and session continuation.

mod support;

use std::path::Path;

use zerostack_client_sdk::agent::AgentCheckpointStatus;
use zerostack_client_sdk::r#loop::{Loop, LoopFailure, LoopOptions};
use zerostack_client_sdk::sessions::SessionStore;
use zerostack_client_sdk::agent::Agent;
use zerostack_client_sdk::Command;
use zerostack_client_sdk::conversation::Conversation;
use zerostack_client_sdk::error::Error;
use zerostack_client_sdk::fleet::Fleet;
use zerostack_client_sdk::PermissionMode;
use zerostack_client_sdk::run::Run;

/// Writes one session per attempt, records a global attempt counter in the
/// data dir, and exits non-zero while the counter is below `STUB_FAIL_UNTIL`.
const AGENT_STUB: &str = r#"count=0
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
    let binary = support::stub_with_version(dir, name, AGENT_STUB);
    let command = Command::from_binary(&binary)
        .permission(PermissionMode::ReadOnly)
        .data_dir(dir.join("data"));
    match fail_until {
        Some(count) => command.env("STUB_FAIL_UNTIL", count.to_string()),
        None => command,
    }
}

fn agent(command: &Command, dir: &Path) -> Agent {
    Agent::new(command)
        .with_name("reviewer")
        .with_checkpoints(dir.join("checkpoints"))
}

#[test]
fn run_records_checkpoints_and_turn_usage() {
    let dir = support::temp_dir();
    let command = command(dir.path(), "zerostack-agent-run", None);
    let agent = agent(&command, dir.path());

    let out = agent.run("hello").unwrap();
    assert_eq!(out.code, Some(0));
    assert!(out.text.contains("attempt:1"), "{}", out.text);
    assert_eq!(out.session_id(), Some("sess-1"));
    assert_eq!(out.usage.input_tokens, 10);
    assert_eq!(out.usage.output_tokens, 5);

    let history = agent.history().unwrap();
    assert_eq!(history.len(), 2, "{history:#?}");
    assert_eq!(history[0].status, AgentCheckpointStatus::Succeeded);
    assert_eq!(history[0].session_id(), Some("sess-1"));
    assert_eq!(history[0].prompt.as_deref(), Some("hello"));
    assert_eq!(history[0].checked, None);
    assert_eq!(history[1].status, AgentCheckpointStatus::Running);
    assert_eq!(
        history[0].parent_id.as_deref(),
        Some(history[1].id.as_str())
    );
}

#[test]
fn a_non_zero_exit_is_an_error_but_is_still_checkpointed() {
    let dir = support::temp_dir();
    let command = command(dir.path(), "zerostack-agent-fail", Some(2));
    let agent = agent(&command, dir.path());

    let err = agent.run("do it").unwrap_err();
    match err {
        Error::Exit { code, stderr_tail } => {
            assert_eq!(code, Some(7));
            assert!(stderr_tail.contains("failed attempt 1"), "{stderr_tail}");
        }
        other => panic!("expected Exit, got {other}"),
    }

    let history = agent.history().unwrap();
    assert_eq!(history.len(), 2);
    assert_eq!(history[0].status, AgentCheckpointStatus::Error);
    assert_eq!(history[0].exit_code, Some(7));
    assert!(history[0].text.as_deref().unwrap().contains("attempt:1"));
}

#[test]
fn continuing_a_loaded_session_reuses_its_id_and_reports_delta_usage() {
    let dir = support::temp_dir();
    let command = command(dir.path(), "zerostack-agent-continue", None);
    let agent = agent(&command, dir.path());

    let first = agent.run("one").unwrap();
    assert_eq!(first.usage.input_tokens, 10);

    let loaded = agent.load_session("sess-1").unwrap().unwrap();
    let second = agent.run_continuing(&loaded, "two").unwrap();
    assert_eq!(second.session_id(), Some("sess-1"));
    assert!(second.text.contains("attempt:2"), "{}", second.text);
    assert!(second.text.contains("session=sess-1"), "{}", second.text);
    assert_eq!(second.usage.input_tokens, 10);
    assert_eq!(second.usage.output_tokens, 5);

    let latest = agent.latest_checkpoint().unwrap().unwrap();
    assert_eq!(latest.status, AgentCheckpointStatus::Succeeded);
    assert_eq!(latest.attempt, 2);
    assert_eq!(latest.session_id(), Some("sess-1"));
}

#[test]
fn loop_can_drive_a_raw_command_without_an_agent() {
    let dir = support::temp_dir();
    let command = command(dir.path(), "zerostack-loop-command", Some(2));

    let outcome = Loop::with_command(&command, |attempt| {
        attempt
            .output
            .as_ref()
            .is_some_and(|output| output.success() && output.text.contains("attempt:2"))
    })
    .with_name("raw-loop")
    .with_checkpoints(dir.path().join("checkpoints"))
    .with_options(LoopOptions::default().max_attempts(3))
    .run("fix it")
    .unwrap();

    assert!(outcome.passed());
    assert_eq!(outcome.attempts().len(), 2);
    assert_eq!(outcome.checkpoint().unwrap().agent, "raw-loop");
}

#[test]
fn loop_absorbs_a_non_zero_attempt_and_stops_when_the_rust_check_passes() {
    let dir = support::temp_dir();
    let command = command(dir.path(), "zerostack-agent-loop", Some(2));
    let agent = agent(&command, dir.path());

    let outcome = Loop::new(agent.clone(), |attempt| {
        attempt
            .output
            .as_ref()
            .is_some_and(|output| output.success() && output.text.contains("attempt:2"))
    })
    .with_options(LoopOptions::default().max_attempts(3))
    .run("fix it")
    .unwrap();

    assert!(outcome.passed());
    assert_eq!(outcome.exit_code(), 0);
    assert_eq!(outcome.attempts().len(), 2);

    let first = &outcome.attempts()[0];
    assert_eq!(first.exit_code(), Some(7));
    assert_eq!(first.check_passed, Some(false));
    assert_eq!(first.output.as_ref().unwrap().session_id(), Some("sess-1"));

    let second = &outcome.attempts()[1];
    assert_eq!(second.exit_code(), Some(0));
    assert_eq!(second.check_passed, Some(true));
    assert_eq!(second.output.as_ref().unwrap().session_id(), Some("sess-1"));

    let checkpoint = outcome.checkpoint().unwrap();
    assert_eq!(checkpoint.status, AgentCheckpointStatus::Succeeded);
    assert_eq!(checkpoint.checked, Some(true));
}

#[test]
fn a_loop_that_never_passes_returns_a_failure_code_instead_of_an_error() {
    let dir = support::temp_dir();
    let command = command(dir.path(), "zerostack-agent-loop-fail", Some(99));
    let agent = agent(&command, dir.path());

    let outcome = Loop::new(agent.clone(), |_| false)
        .with_options(LoopOptions::default().max_attempts(2))
        .run("never")
        .unwrap();

    assert!(!outcome.passed());
    assert_eq!(outcome.exit_code(), 1);
    assert!(matches!(
        outcome.failure(),
        Some(LoopFailure::AttemptsExhausted)
    ));
    assert_eq!(outcome.attempts().len(), 2);
    assert_eq!(
        outcome.checkpoint().unwrap().status,
        AgentCheckpointStatus::Exhausted
    );
    assert_eq!(agent.history().unwrap().len(), 5);
}

#[test]
fn resuming_a_loop_continues_the_checkpointed_session_and_prompt() {
    let dir = support::temp_dir();
    let failing = command(dir.path(), "zerostack-agent-resume-a", Some(99));
    let first = Loop::new(agent(&failing, dir.path()), |_| false)
        .with_options(LoopOptions::default().max_attempts(1))
        .run("keep going")
        .unwrap();
    assert!(!first.passed());
    assert_eq!(first.checkpoint().unwrap().session_id(), Some("sess-1"));

    let passing = command(dir.path(), "zerostack-agent-resume-b", None);
    let second = Loop::new(agent(&passing, dir.path()), |attempt| {
        attempt
            .output
            .as_ref()
            .is_some_and(|output| output.success())
    })
    .with_options(LoopOptions::default().max_attempts(2))
    .resume_latest()
    .unwrap();

    assert!(second.passed());
    assert_eq!(second.attempts().len(), 1);
    let attempt = &second.attempts()[0];
    assert_eq!(attempt.attempt, 2);
    assert_eq!(
        attempt.output.as_ref().unwrap().session_id(),
        Some("sess-1")
    );
    assert!(attempt.output.as_ref().unwrap().text.contains("attempt:2"));
}

#[test]
fn session_helpers_load_continue_and_latest() {
    let dir = support::temp_dir();
    let command = command(dir.path(), "zerostack-agent-helpers", None);
    let first = Run::print_session(&command, "first").unwrap();
    let session = first.session.unwrap();
    assert_eq!(session.id, "sess-1");

    let store = SessionStore::for_command(&command);
    assert_eq!(store.latest().unwrap().unwrap().id, "sess-1");
    assert_eq!(store.load_matching("sess-1").unwrap().unwrap().id, "sess-1");

    let continued = Run::print_session_continuing(&command, &session, "second").unwrap();
    assert_eq!(continued.session.unwrap().id, "sess-1");
    assert!(continued.output.text.contains("attempt:2"));

    let mut conversation = Conversation::from_session(&command, session).unwrap();
    assert_eq!(conversation.session_id(), Some("sess-1"));
    let turn = conversation.send("third").unwrap();
    assert!(turn.output.text.contains("session=sess-1"));
}

#[test]
fn checkpoints_are_opt_out_and_no_session_commands_are_rejected() {
    let dir = support::temp_dir();
    let ephemeral = command(dir.path(), "zerostack-agent-ephemeral", None).no_session();

    let err = Agent::new(&ephemeral)
        .with_checkpoints(dir.path().join("checkpoints"))
        .run("x")
        .unwrap_err();
    assert!(matches!(err, Error::InvalidArgs(_)), "{err}");

    let agent = Agent::new(&ephemeral)
        .with_checkpoints(dir.path().join("checkpoints"))
        .without_checkpoints();
    let out = agent.run("x").unwrap();
    assert!(out.session.is_none());
    assert!(agent.history().unwrap().is_empty());
}

#[test]
fn loop_without_check_uses_exit_status() {
    let dir = support::temp_dir();
    let passing = command(dir.path(), "zerostack-no-check-pass", None);
    let agent = agent(&passing, dir.path());
    let outcome = agent.run_loop_without_check("ok").unwrap();
    assert!(outcome.passed());
    assert_eq!(outcome.attempts().len(), 1);

    let failing = command(dir.path(), "zerostack-no-check-fail", Some(99));
    let agent = Agent::new(&failing)
        .with_name("no-check-fail")
        .with_checkpoints(dir.path().join("checkpoints-fail"));
    let outcome = Loop::without_check(agent)
        .with_options(LoopOptions::default().max_attempts(2))
        .run("fail")
        .unwrap();
    assert!(!outcome.passed());
    assert_eq!(outcome.attempts().len(), 2);
    assert!(outcome.attempts().iter().all(|attempt| !attempt.passed()));
}

#[test]
fn resume_latest_ignores_other_agents_in_a_shared_checkpoint_dir() {
    let dir = support::temp_dir();
    let command = command(dir.path(), "zerostack-agent-shared", None);
    let checkpoints = dir.path().join("shared-checkpoints");
    let first = Agent::new(&command)
        .with_name("first-agent")
        .with_checkpoints(&checkpoints);
    let second = Agent::new(&command)
        .with_name("second-agent")
        .with_checkpoints(&checkpoints);

    first.run("one").unwrap();
    std::thread::sleep(std::time::Duration::from_millis(5));
    second.run("two").unwrap();

    let resumed = first.resume_latest("three").unwrap();
    assert_eq!(resumed.session_id(), Some("sess-1"));
    assert!(resumed.text.contains("attempt:3"), "{}", resumed.text);
    assert_eq!(
        first.latest_checkpoint().unwrap().unwrap().agent,
        "first-agent"
    );
}

#[test]
fn agent_and_loop_can_run_through_a_fleet() {
    let dir = support::temp_dir();
    let cmd = command(dir.path(), "zerostack-fleet-agent", None);
    let agent = agent(&cmd, dir.path());
    let mut fleet = Fleet::new(support::fleet_options(|opts| {
        opts.status_dir = Some(dir.path().join("status"))
    }));

    let out = agent.run_in_fleet(&mut fleet, "hello").unwrap();
    assert_eq!(out.code, Some(0));
    assert_eq!(out.session_id(), Some("sess-1"));
    assert_eq!(agent.history().unwrap().len(), 2);
    assert_eq!(
        agent.latest_checkpoint().unwrap().unwrap().status,
        AgentCheckpointStatus::Succeeded
    );

    let failing = command(dir.path(), "zerostack-fleet-loop", Some(3));
    let looped = Loop::with_command(&failing, |attempt| {
        attempt
            .output
            .as_ref()
            .is_some_and(|output| output.success())
    })
    .with_name("fleet-loop")
    .with_checkpoints(dir.path().join("checkpoints-loop"))
    .with_options(LoopOptions::default().max_attempts(3));
    let outcome = looped.run_in_fleet(&mut fleet, "fix").unwrap();
    assert!(outcome.passed());
    assert_eq!(outcome.attempts().len(), 2);
    assert!(
        fleet.is_empty(),
        "loop attempts should be removed from the fleet"
    );
}
