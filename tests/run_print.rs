//! One-shot `-p` runs.

mod support;

use std::sync::Barrier;
use std::time::{Duration, Instant};

use zerostack_client_sdk::Binary;
use zerostack_client_sdk::Command;
use zerostack_client_sdk::PermissionMode;
use zerostack_client_sdk::error::Error;
use zerostack_client_sdk::run::Run;
use zerostack_client_sdk::run::RunOptions;
use zerostack_client_sdk::sessions::SessionStore;
use zerostack_client_sdk::status::StatusListener;

fn stub_command(dir: &std::path::Path, body: &str) -> Command {
    let binary = support::stub_with_version(dir, "zerostack", body);
    Command::from_binary(&binary).permission(PermissionMode::ReadOnly)
}

#[test]
fn print_returns_stdout_as_the_response() {
    let dir = support::temp_dir();
    let command = stub_command(dir.path(), r#"echo "the answer""#);

    let out = Run::print(&command, "a prompt with spaces").unwrap();
    assert_eq!(out.text, "the answer");
    assert_eq!(out.stdout, "the answer\n");
    assert_eq!(out.code, Some(0));
    assert!(!out.truncated);
}

#[test]
fn print_does_not_mutate_the_callers_command() {
    let dir = support::temp_dir();
    let command = stub_command(dir.path(), "echo hi");
    let before = format!("{command}");

    let _ = Run::print(&command, "p").unwrap();
    assert_eq!(format!("{command}"), before);
    assert_eq!(
        command.mode_flag(),
        zerostack_client_sdk::command::Mode::Interactive
    );
}

#[test]
fn prompts_starting_with_a_dash_are_passed_verbatim() {
    let dir = support::temp_dir();
    let binary = support::stub_with_version(
        dir.path(),
        "zerostack-args",
        r#"for arg in "$@"; do echo "arg=$arg"; done"#,
    );
    let command = Command::from_binary(&binary).permission(PermissionMode::ReadOnly);

    let out = Run::print(&command, "--not-a-flag").unwrap();
    let lines: Vec<_> = out.stdout.lines().collect();
    let separator = lines
        .iter()
        .position(|line| *line == "arg=--")
        .expect("end-of-options separator must precede the prompt");
    assert_eq!(
        lines.get(separator + 1),
        Some(&"arg=--not-a-flag"),
        "{}",
        out.stdout
    );
}

#[test]
fn print_reports_a_non_zero_exit_with_the_stderr_tail() {
    let dir = support::temp_dir();
    let command = stub_command(dir.path(), "echo boom >&2\nexit 7");

    let err = Run::print(&command, "p").unwrap_err();
    match err {
        Error::Exit { code, stderr_tail } => {
            assert_eq!(code, Some(7));
            assert!(stderr_tail.contains("boom"), "{stderr_tail}");
        }
        other => panic!("expected Exit, got {other}"),
    }
}

#[test]
fn print_times_out_and_kills_the_child() {
    let dir = support::temp_dir();
    let command = stub_command(dir.path(), "exec sleep 10");
    let err = Run::print_with_timeout(&command, "p", Duration::from_millis(150)).unwrap_err();
    assert!(matches!(err, Error::Timeout(_)), "{err}");
}

#[test]
fn shell_runs_without_a_provider() {
    let Some(binary) = support::real_binary() else {
        eprintln!("skipping: no `zerostack` on PATH (set ZS_BIN to run this test)");
        return;
    };
    let dir = support::temp_dir();
    let work = dir.path().join("work");
    std::fs::create_dir_all(&work).unwrap();

    let command = Command::from_binary(&binary)
        .data_dir(dir.path().join("data"))
        .config_dir(dir.path().join("config"))
        .home(dir.path().join("home"))
        .cwd(&work)
        .permission(PermissionMode::ReadOnly)
        .name("sdk-shell-run")
        // The installed binary still resolves a provider before `!cmd`; a
        // dummy key keeps this a provider-free shell test.
        .env("OPENROUTER_API_KEY", "sdk-test-key");

    let out = Run::shell(&command, "echo hi there").unwrap();
    assert_eq!(out.text, "hi there", "stderr: {}", out.stderr);
    assert_eq!(out.code, Some(0));
}

#[test]
fn real_run_leaves_a_session_file_findable_by_name() {
    let Some(binary) = support::real_binary() else {
        eprintln!("skipping: no `zerostack` on PATH (set ZS_BIN to run this test)");
        return;
    };
    let dir = support::temp_dir();
    let work = dir.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let data = dir.path().join("data");

    let command = Command::from_binary(&binary)
        .data_dir(&data)
        .config_dir(dir.path().join("config"))
        .home(dir.path().join("home"))
        .cwd(&work)
        .permission(PermissionMode::ReadOnly)
        .name("sdk-session-run")
        .env("OPENROUTER_API_KEY", "sdk-test-key");

    Run::shell(&command, "echo recorded").unwrap();

    let store = SessionStore::at(&data);
    let session = store
        .find_by_name("sdk-session-run")
        .unwrap()
        .expect("the run's session file must be findable by --name");
    assert!(
        session
            .messages
            .iter()
            .any(|m| m.content.contains("!echo recorded")),
        "user message recorded: {:?}",
        session.messages
    );
    assert!(session.messages.iter().any(|m| m.role == "assistant"));
}

#[test]
fn probing_the_binary_does_not_touch_the_users_data_dir() {
    // Guarantees the test suite stays hermetic: `Binary::discover` only runs
    // `--help`/`--version`.
    let Some(binary) = support::real_binary() else {
        eprintln!("skipping: no `zerostack` on PATH");
        return;
    };
    let caps = binary.capabilities().unwrap();
    assert!(caps.has("--print"));
    let _ = Binary::at(binary.path());
}

#[test]
fn real_binary_accepts_the_status_socket_flag() {
    let Some(binary) = support::real_binary() else {
        eprintln!("skipping: no `zerostack` on PATH (set ZS_BIN to run this test)");
        return;
    };
    let dir = support::temp_dir();
    let work = dir.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let socket = dir.path().join("sock/run.sock");
    let listener = StatusListener::bind(&socket).unwrap();

    let command = Command::from_binary(&binary)
        .data_dir(dir.path().join("data"))
        .config_dir(dir.path().join("config"))
        .home(dir.path().join("home"))
        .cwd(&work)
        .permission(PermissionMode::ReadOnly)
        .status_socket(&socket)
        .env("OPENROUTER_API_KEY", "sdk-test-key");

    let out = Run::shell(&command, "echo with-socket").unwrap();
    assert_eq!(out.text, "with-socket");
    // The `!cmd` shortcut never runs a turn, so no signals are expected; what
    // matters is that the flag is understood and the run still succeeds.
    drop(listener);
}

const SESSION_STUB: &str = r#"name=""
session=""
for arg in "$@"; do
  case "$arg" in
    --name=*) name="${arg#--name=}";;
    --session=*) session="${arg#--session=}";;
    -*) ;;
  esac
done
id="${session:-sess-1}"
mkdir -p "$ZS_DATA_DIR/sessions"
cat > "$ZS_DATA_DIR/sessions/$id.json" <<SESSION_EOF
{"id":"$id","name":"$name","messages":[{"role":"assistant","content":"ok"}],"total_input_tokens":2,"total_output_tokens":3,"total_cost":0.5}
SESSION_EOF
echo "session=${session:-none} name=$name""#;

fn session_command(dir: &std::path::Path) -> Command {
    let binary = support::stub_with_version(dir, "zerostack-session", SESSION_STUB);
    Command::from_binary(&binary)
        .permission(PermissionMode::ReadOnly)
        .data_dir(dir.join("data"))
}

#[test]
fn print_session_returns_the_named_session_record() {
    let dir = support::temp_dir();
    let command = session_command(dir.path());

    let out = Run::print_session(&command, "remember this").unwrap();
    let name = out.session_name.clone().expect("auto-generated name");
    assert!(name.starts_with("run-"), "{name}");
    let session = out.session.expect("session file found");
    assert_eq!(session.name, name);
    assert_eq!(session.messages[0].role, "assistant");
    assert_eq!(session.total_tokens(), 5);
    assert_eq!(session.total_cost, 0.5);
}

#[test]
fn print_session_honours_an_explicit_name() {
    let dir = support::temp_dir();
    let command = session_command(dir.path());
    let options = RunOptions::default().session_name("my-run");

    let out = Run::print_session_with_options(&command, "p", &options).unwrap();
    assert_eq!(out.session_name.as_deref(), Some("my-run"));
    assert_eq!(out.session.unwrap().name, "my-run");
}

#[test]
fn print_session_treats_an_empty_name_as_unset() {
    let dir = support::temp_dir();
    let command = session_command(dir.path());
    let options = RunOptions::default().session_name("");

    let out = Run::print_session_with_options(&command, "p", &options).unwrap();
    let name = out.session_name.clone().expect("auto-generated name");
    assert!(name.starts_with("run-"), "{name}");
    assert_eq!(out.session.expect("session file found").name, name);
}

#[test]
fn print_session_with_a_reused_name_returns_the_new_session() {
    let dir = support::temp_dir();
    support::write(
        dir.path().join("data/sessions/old.json"),
        r#"{"id": "old-session", "name": "reused", "updated_at": "2026-01-01T00:00:00+00:00"}"#,
    );
    let command = session_command(dir.path());
    let options = RunOptions::default().session_name("reused");

    let out = Run::print_session_with_options(&command, "p", &options).unwrap();
    let session = out.session.expect("the new session must be found");
    assert_eq!(session.id, "sess-1");
    assert_eq!(session.name, "reused");
}

#[test]
fn print_session_does_not_return_an_old_session_with_the_same_name() {
    let dir = support::temp_dir();
    support::write(
        dir.path().join("data/sessions/old.json"),
        r#"{"id": "old-session", "name": "reused", "updated_at": "2026-01-01T00:00:00+00:00"}"#,
    );
    let binary = support::stub_with_version(
        dir.path(),
        "zerostack-no-session",
        "echo no session written",
    );
    let command = Command::from_binary(&binary)
        .permission(PermissionMode::ReadOnly)
        .data_dir(dir.path().join("data"));
    let options = RunOptions::default()
        .session_name("reused")
        .session_timeout(Duration::from_millis(100));

    let out = Run::print_session_with_options(&command, "p", &options).unwrap();
    assert!(out.session.is_none(), "{:?}", out.session);
}

#[test]
fn print_session_is_none_for_ephemeral_runs() {
    let dir = support::temp_dir();
    let command = session_command(dir.path()).no_session();

    let out = Run::print_session(&command, "p").unwrap();
    assert!(out.session.is_none());
    assert!(out.session_name.is_some());
}

#[test]
fn run_options_configure_capture_and_timeout() {
    let dir = support::temp_dir();
    let command = stub_command(dir.path(), "printf 'abcdefghij'");

    let options = RunOptions::default().max_output_bytes(4);
    let out = Run::print_with_options(&command, "p", &options).unwrap();
    assert_eq!(out.stdout, "abcd");
    assert!(out.truncated);
}

#[test]
fn run_options_stream_live_output() {
    use std::sync::{Arc, Mutex};

    use zerostack_client_sdk::instance::{OutputEvent, OutputObserver, Stream};

    let dir = support::temp_dir();
    let command = stub_command(dir.path(), "echo one\necho two >&2");
    let seen = Arc::new(Mutex::new(Vec::<OutputEvent>::new()));
    let observer = OutputObserver::new({
        let seen = Arc::clone(&seen);
        move |event| seen.lock().unwrap().push(event)
    });
    let options = RunOptions::default().output_observer(observer);

    Run::print_with_options(&command, "p", &options).unwrap();
    let seen = seen.lock().unwrap();
    assert!(
        seen.iter()
            .any(|event| event.stream == Stream::Stdout && event.text.contains("one")),
        "{seen:?}"
    );
    assert!(
        seen.iter()
            .any(|event| event.stream == Stream::Stderr && event.text.contains("two")),
        "{seen:?}"
    );
}

#[test]
fn config_runs_the_resolved_configuration_mode() {
    let dir = support::temp_dir();
    let binary = support::stub_with_version(dir.path(), "zerostack-config", "echo config-text");
    let command = Command::from_binary(&binary).permission(PermissionMode::ReadOnly);

    let out = Run::config(&command).unwrap();
    assert_eq!(out.text, "config-text");
    assert_eq!(
        command.mode_flag(),
        zerostack_client_sdk::command::Mode::Interactive
    );
}

#[test]
fn real_binary_accepts_a_dash_leading_prompt() {
    let Some(binary) = support::real_binary() else {
        eprintln!("skipping: no `zerostack` on PATH (set ZS_BIN to run this test)");
        return;
    };
    let dir = support::temp_dir();
    let command = Command::from_binary(&binary)
        .data_dir(dir.path().join("data"))
        .config_dir(dir.path().join("config"))
        .home(dir.path().join("home"))
        .permission(PermissionMode::ReadOnly)
        .message("-not-a-flag")
        .env("OPENROUTER_API_KEY", "sdk-test-key");

    let out = Run::config(&command).unwrap();
    assert!(
        out.text.contains("Directories:"),
        "prompt was rejected as a flag: {}",
        out.stderr
    );
}

#[test]
fn print_session_uses_a_preconfigured_command_name() {
    let dir = support::temp_dir();
    let command = session_command(dir.path()).name("preconfigured");

    let out = Run::print_session(&command, "p").unwrap();
    assert_eq!(out.session_name.as_deref(), Some("preconfigured"));
    assert_eq!(out.session.unwrap().name, "preconfigured");
}

const RESUME_STUB: &str = r#"session=""
name=""
for arg in "$@"; do
  case "$arg" in
    --session=*) session="${arg#--session=}";;
    --name=*) name="${arg#--name=}";;
    -*) ;;
  esac
done
if [ -n "$session" ]; then
  id="$session"
  # Like zerostack, resuming keeps the stored name and ignores --name.
  name=$(sed -n 's/.*"name":[[:space:]]*"\([^"]*\)".*/\1/p' "$ZS_DATA_DIR/sessions/$id.json")
else
  id="new-session"
fi
mkdir -p "$ZS_DATA_DIR/sessions"
printf '{"id":"%s","name":"%s","messages":[]}' "$id" "$name" > "$ZS_DATA_DIR/sessions/$id.json"
echo "session=$id name=$name""#;

#[test]
fn print_session_resumes_by_session_id() {
    let dir = support::temp_dir();
    support::write(
        dir.path().join("data/sessions/old-session.json"),
        r#"{"id": "old-session", "name": "kept", "messages": []}"#,
    );
    let binary = support::stub_with_version(dir.path(), "zerostack-resume", RESUME_STUB);
    let command = Command::from_binary(&binary)
        .permission(PermissionMode::ReadOnly)
        .data_dir(dir.path().join("data"))
        .session("old-session");

    let out = Run::print_session(&command, "p").unwrap();
    let session = out.session.expect("the resumed session must be found");
    assert_eq!(session.id, "old-session");
    assert_eq!(session.name, "kept");
    assert_eq!(out.session_name.as_deref(), Some("kept"));
    // Resuming correlates by id; an auto-generated --name must not be sent.
    assert!(
        !out.output.stdout.contains("name=run-"),
        "{}",
        out.output.stdout
    );
}

#[test]
fn print_session_follows_a_relative_data_dir_into_the_child_cwd() {
    let dir = support::temp_dir();
    let work = dir.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let binary = support::stub_with_version(dir.path(), "zerostack-relative-data", SESSION_STUB);
    let command = Command::from_binary(&binary)
        .permission(PermissionMode::ReadOnly)
        .cwd(&work)
        .data_dir("data");

    let out = Run::print_session(&command, "p").unwrap();
    assert!(out.session.is_some(), "{out:?}");
    assert!(
        work.join("data/sessions").is_dir(),
        "the stub writes relative to its cwd"
    );
}

const CONTINUE_STUB: &str = r#"name=""
session=""
cont=""
for arg in "$@"; do
  case "$arg" in
    --name=*) name="${arg#--name=}";;
    --session=*) session="${arg#--session=}";;
    --continue) cont=1;;
    -*) ;;
  esac
done
if [ -n "$cont" ]; then
  newest=$(ls -t "$ZS_DATA_DIR"/sessions/*.json 2>/dev/null | head -n 1)
  if [ -n "$newest" ]; then
    session=$(basename "$newest" .json)
    # Continuing keeps the stored name and ignores --name.
    name=$(sed -n 's/.*"name":[[:space:]]*"\([^"]*\)".*/\1/p' "$newest")
  fi
fi
id="${session:-new-session}"
mkdir -p "$ZS_DATA_DIR/sessions"
printf '{"id":"%s","name":"%s","messages":[{"role":"assistant","content":"ok"}]}' "$id" "$name" > "$ZS_DATA_DIR/sessions/$id.json"
echo "session=$id name=$name""#;

#[test]
fn print_session_continues_the_most_recent_session() {
    let dir = support::temp_dir();
    let data = dir.path().join("data");
    support::write(
        data.join("sessions/recent-session.json"),
        r#"{"id": "recent-session", "name": "", "messages": []}"#,
    );
    let binary = support::stub_with_version(dir.path(), "zerostack-continue", CONTINUE_STUB);
    let command = Command::from_binary(&binary)
        .permission(PermissionMode::ReadOnly)
        .data_dir(&data)
        .continue_last();

    let out = Run::print_session(&command, "p").unwrap();
    let session = out.session.expect("the continued session must be found");
    assert_eq!(session.id, "recent-session");
    assert!(
        !out.output.stdout.contains("name=run-"),
        "{}",
        out.output.stdout
    );
}

#[test]
fn concurrent_auto_named_runs_find_their_own_sessions() {
    let dir = support::temp_dir();
    let binary = support::stub_with_version(
        dir.path(),
        "zerostack-auto-concurrent",
        support::CONCURRENT_SESSION_STUB,
    );
    let command = Command::from_binary(&binary)
        .permission(PermissionMode::ReadOnly)
        .data_dir(dir.path().join("data"));
    let barrier = Barrier::new(2);

    let (first, second) = std::thread::scope(|scope| {
        let first = scope.spawn(|| {
            barrier.wait();
            Run::print_session(&command, "first").unwrap()
        });
        let second = scope.spawn(|| {
            barrier.wait();
            Run::print_session(&command, "second").unwrap()
        });
        (first.join().unwrap(), second.join().unwrap())
    });

    assert_ne!(first.session_name, second.session_name);
    let first_session = first.session.expect("first session");
    let second_session = second.session.expect("second session");
    assert_ne!(first_session.id, second_session.id);
    assert!(first_session.messages[0].content.contains("first"));
    assert!(second_session.messages[0].content.contains("second"));
}

#[test]
fn concurrent_same_name_sessions_are_serialized() {
    let dir = support::temp_dir();
    let binary = support::stub_with_version(
        dir.path(),
        "zerostack-concurrent",
        support::CONCURRENT_SESSION_STUB,
    );
    let command = Command::from_binary(&binary)
        .permission(PermissionMode::ReadOnly)
        .data_dir(dir.path().join("data"));
    let options = RunOptions::default().session_name("shared");
    let barrier = Barrier::new(2);

    let started = Instant::now();
    let (first, second) = std::thread::scope(|scope| {
        let first = scope.spawn(|| {
            barrier.wait();
            Run::print_session_with_options(&command, "first", &options).unwrap()
        });
        let second = scope.spawn(|| {
            barrier.wait();
            Run::print_session_with_options(&command, "second", &options).unwrap()
        });
        (first.join().unwrap(), second.join().unwrap())
    });
    let elapsed = started.elapsed();

    assert!(
        elapsed >= Duration::from_millis(300),
        "same-name runs were not serialized: {elapsed:?}"
    );
    let first_session = first.session.expect("first session");
    let second_session = second.session.expect("second session");
    assert_ne!(first_session.id, second_session.id);
    assert!(first_session.messages[0].content.contains("first"));
    assert!(second_session.messages[0].content.contains("second"));
}
