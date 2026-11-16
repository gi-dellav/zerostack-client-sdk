//! Extension points: raw command arguments, preflight control, process I/O,
//! custom stores, command helpers, and adaptive loops.

#![cfg(unix)]

mod support;

use std::ffi::OsStr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use zerostack_client_sdk::agent::{AgentCheckpoint, CheckpointStore};
use zerostack_client_sdk::binary::Capabilities;
use zerostack_client_sdk::instance::{Capture, Instance, SpawnHook, SpawnOptions, StdinMode};
use zerostack_client_sdk::r#loop::{Loop, LoopFailure, LoopOptions};
use zerostack_client_sdk::sessions::{SessionRecord, SessionSource, SessionStore};
use zerostack_client_sdk::agent::Agent;
use zerostack_client_sdk::Binary;
use zerostack_client_sdk::Command;
use zerostack_client_sdk::fleet::Fleet;
use zerostack_client_sdk::PermissionMode;
use zerostack_client_sdk::binary::Preflight;
use zerostack_client_sdk::run::Run;
use zerostack_client_sdk::run::RunOptions;

fn cmd(binary: &Binary, body: &str, dir: &std::path::Path, name: &str) -> Command {
    let _ = body;
    Command::from_binary(binary)
        .print()
        .permission(PermissionMode::ReadOnly)
        .data_dir(dir.join("data"))
        .config_dir(dir.join("config"))
        .home(dir.join("home"))
        .name(name)
}

#[test]
fn raw_arguments_custom_mode_permission_and_removal() {
    let command = Command::from_program("/usr/bin/zerostack")
        .custom_mode("acp")
        .custom_permission("--my-permission")
        .raw_flag("--new-flag")
        .raw_value("new-value", "v")
        .raw_secret_value("token", "hunter2")
        .raw_positional("-1 + 1?");

    assert_eq!(command.custom_mode_value(), Some(OsStr::new("--acp")));
    assert!(command.validate().is_ok());
    assert!(command.has_flag("--acp"));
    assert!(command.has_flag("--my-permission"));
    assert!(!command.has_flag("--read-only"));

    let argv = command.argv().unwrap();
    assert_eq!(
        argv,
        [
            OsStr::new("/usr/bin/zerostack"),
            OsStr::new("--acp"),
            OsStr::new("--my-permission"),
            OsStr::new("--new-flag"),
            OsStr::new("--new-value=v"),
            OsStr::new("--token=hunter2"),
            OsStr::new("--"),
            OsStr::new("-1 + 1?"),
        ]
    );
    let redacted = command.redacted_command_line();
    assert!(!redacted.contains("hunter2"), "{redacted}");
    assert!(redacted.contains("--token=***"), "{redacted}");

    let args: Vec<_> = command.args().collect();
    assert!(args.iter().any(|arg| arg.is_secret()));
    assert!(args.iter().any(|arg| arg.text() == OsStr::new("v")));
    assert!(
        args.iter()
            .any(|arg| arg.flag() == Some(OsStr::new("--new-value")))
    );

    let removed = command
        .remove_flag("--new-value")
        .remove_flag("--my-permission");
    assert!(!removed.has_flag("--new-value"));
    assert!(!removed.has_flag("--my-permission"));
}

#[test]
fn custom_feature_requirements_participate_in_preflight() {
    let command = Command::from_program("/usr/bin/zerostack")
        .print()
        .raw_flag("--future-flag")
        .require_feature("--future-flag", "future");
    let mut capabilities = Capabilities::default();
    capabilities.version = Some("1.8.0".into());
    let error = command.check_capabilities(&capabilities).unwrap_err();
    assert!(error.to_string().contains("future"), "{error}");

    let removed = command.remove_flag("--future-flag");
    removed.check_capabilities(&capabilities).unwrap();
}

#[test]
fn preflight_can_be_disabled_but_is_not_the_default() {
    let dir = support::temp_dir();
    let binary = support::stub(dir.path(), "no-probe", "echo ran");
    let command = Command::from_binary(&binary).print().message("go");

    let error = Instance::spawn(&command, SpawnOptions::default()).unwrap_err();
    assert!(error.to_string().contains("version"), "{error}");

    let mut instance =
        Instance::spawn(&command, SpawnOptions::default().preflight(Preflight::Off)).unwrap();
    let (status, output) = instance.wait_output(Some(Duration::from_secs(5))).unwrap();
    assert!(status.success);
    assert_eq!(output.text(), "ran");
}

#[test]
fn version_check_can_be_relaxed_per_binary() {
    let dir = support::temp_dir();
    let binary = support::stub(
        dir.path(),
        "unparseable-version",
        "case \"$1\" in --help) echo 'Options: --print' ;; *) echo ran ;; esac",
    );
    let binary = Binary::at(binary.path()).without_version_check();
    let command = Command::from_binary(&binary).print().message("go");
    let mut instance = Instance::spawn(&command, SpawnOptions::default()).unwrap();
    let (status, _) = instance.wait_output(Some(Duration::from_secs(5))).unwrap();
    assert!(status.success);
}

#[test]
fn capabilities_can_be_injected_without_probing() {
    let mut caps = Capabilities::default();
    caps.version = Some("1.9.0".into());
    let binary = Binary::from_capabilities("/does/not/exist", caps);
    assert_eq!(binary.version().unwrap(), "1.9.0");
    assert_eq!(
        binary.capabilities().unwrap().version.as_deref(),
        Some("1.9.0")
    );
}

#[test]
fn discover_with_uses_explicit_search_paths() {
    let dir = support::temp_dir();
    support::stub(dir.path(), "zerostack", "echo hi");
    let binary = Binary::discover_with("ZS_TEST_PATH_THAT_IS_NOT_SET", [dir.path()]).unwrap();
    assert_eq!(binary.path(), dir.path().join("zerostack"));
}

#[test]
fn spawn_options_can_pipe_stdin_and_override_env() {
    let dir = support::temp_dir();
    let binary = support::stub_with_version(
        dir.path(),
        "stdin",
        "read line; printf '%s:%s\\n' \"$FOO\" \"$line\"",
    );
    let command = cmd(&binary, "", dir.path(), "stdin");
    let mut instance = Instance::spawn(
        &command,
        SpawnOptions::default()
            .stdin(StdinMode::Piped)
            .env("FOO", "bar"),
    )
    .unwrap();
    instance.write_stdin(b"hello\n").unwrap();
    instance.close_stdin();
    let (status, output) = instance.wait_output(Some(Duration::from_secs(5))).unwrap();
    assert!(status.success);
    assert_eq!(output.text(), "bar:hello");
}

#[test]
fn tee_capture_writes_files_and_keeps_live_output() {
    let dir = support::temp_dir();
    let binary = support::stub_with_version(dir.path(), "tee", "echo out; echo err >&2");
    let command = cmd(&binary, "", dir.path(), "tee");
    let logs = dir.path().join("logs");
    let mut instance = Instance::spawn(&command, SpawnOptions::default().tee_to(&logs)).unwrap();
    let id = instance.id().to_string();
    let (status, output) = instance.wait_output(Some(Duration::from_secs(5))).unwrap();
    assert!(status.success);
    assert_eq!(output.text(), "out");
    assert_eq!(output.stderr, "err\n");
    assert_eq!(
        std::fs::read_to_string(logs.join(format!("{id}.stdout"))).unwrap(),
        "out\n"
    );
    assert_eq!(
        std::fs::read_to_string(logs.join(format!("{id}.stderr"))).unwrap(),
        "err\n"
    );
}

#[test]
fn spawn_hook_can_adjust_the_command() {
    let dir = support::temp_dir();
    let binary = support::stub_with_version(dir.path(), "hook", "echo \"$HOOKED\"");
    let command = cmd(&binary, "", dir.path(), "hook");
    let hook = SpawnHook::new(|command| {
        command.env("HOOKED", "yes");
    });
    let mut instance = Instance::spawn(&command, SpawnOptions::default().spawn_hook(hook)).unwrap();
    let (status, output) = instance.wait_output(Some(Duration::from_secs(5))).unwrap();
    assert!(status.success);
    assert_eq!(output.text(), "yes");
}

#[test]
fn run_execute_does_not_append_a_prompt() {
    let dir = support::temp_dir();
    let binary = support::stub_with_version(dir.path(), "execute", "echo \"$*\"");
    let command = cmd(&binary, "", dir.path(), "execute");
    let output = Run::execute(&command, &RunOptions::default()).unwrap();
    assert_eq!(output.text, "--print --read-only --name=execute");
}

struct MemorySessions {
    records: Vec<SessionRecord>,
}

impl std::fmt::Debug for MemorySessions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MemorySessions")
    }
}

impl SessionSource for MemorySessions {
    fn load(&self, id: &str) -> zerostack_client_sdk::error::Result<SessionRecord> {
        self.records
            .iter()
            .find(|record| record.id == id)
            .cloned()
            .ok_or_else(|| zerostack_client_sdk::error::Error::InvalidArgs(format!("no {id}")))
    }

    fn list(&self) -> zerostack_client_sdk::error::Result<Vec<SessionRecord>> {
        Ok(self.records.clone())
    }
}

#[test]
fn custom_session_source_backs_the_store() {
    let mut one = SessionRecord::default();
    one.id = "one".into();
    one.name = "alpha".into();
    one.updated_at = "2024-01-01".into();
    let mut two = SessionRecord::default();
    two.id = "two".into();
    two.name = "beta".into();
    two.updated_at = "2024-02-01".into();
    let records = vec![one, two];
    let store = SessionStore::with_source(
        "/unused/data",
        Arc::new(MemorySessions {
            records: records.clone(),
        }),
    );
    assert_eq!(store.load("two").unwrap().name, "beta");
    assert_eq!(store.latest().unwrap().unwrap().id, "two");
    assert_eq!(store.find_by_name("alpha").unwrap().unwrap().id, "one");
    assert_eq!(
        store.resolve("be").unwrap().unwrap().id,
        "two",
        "names are substring-matched"
    );
    assert_eq!(store.list_recent(1).unwrap().len(), 1);
}

#[derive(Debug, Default)]
struct MemoryCheckpoints {
    checkpoints: Mutex<Vec<AgentCheckpoint>>,
}

impl CheckpointStore for MemoryCheckpoints {
    fn save(&self, checkpoint: &AgentCheckpoint) -> zerostack_client_sdk::error::Result<()> {
        self.checkpoints.lock().unwrap().push(checkpoint.clone());
        Ok(())
    }

    fn load(&self, id: &str) -> zerostack_client_sdk::error::Result<AgentCheckpoint> {
        self.checkpoints
            .lock()
            .unwrap()
            .iter()
            .find(|checkpoint| checkpoint.id == id)
            .cloned()
            .ok_or_else(|| zerostack_client_sdk::error::Error::InvalidArgs(format!("no {id}")))
    }

    fn history(&self) -> zerostack_client_sdk::error::Result<Vec<AgentCheckpoint>> {
        Ok(self.checkpoints.lock().unwrap().clone())
    }

    fn delete(&self, id: &str) -> zerostack_client_sdk::error::Result<()> {
        self.checkpoints
            .lock()
            .unwrap()
            .retain(|checkpoint| checkpoint.id != id);
        Ok(())
    }

    fn clear(&self) -> zerostack_client_sdk::error::Result<()> {
        self.checkpoints.lock().unwrap().clear();
        Ok(())
    }
}

#[test]
fn agent_can_write_checkpoints_to_a_custom_store() {
    let dir = support::temp_dir();
    let binary = support::stub_with_version(dir.path(), "agent-store", "echo ok");
    let command = cmd(&binary, "", dir.path(), "agent-store");
    let store = Arc::new(MemoryCheckpoints::default());
    let agent = Agent::new(&command)
        .with_name("memory-agent")
        .with_checkpoint_store(store.clone())
        .with_options(RunOptions::default().session_timeout(Duration::from_millis(50)));
    let output = agent.run("go").unwrap();
    assert!(output.success());
    let history = store.history().unwrap();
    assert!(
        history.len() >= 2,
        "running and final checkpoints are stored"
    );
    assert!(
        history
            .iter()
            .all(|checkpoint| checkpoint.agent == "memory-agent")
    );
    assert_eq!(agent.history().unwrap().len(), history.len());
}

#[test]
fn agent_run_in_fleet_uses_the_agents_custom_session_store() {
    let dir = support::temp_dir();
    let binary = support::stub_with_version(dir.path(), "fleet-agent-store", "echo ok");
    let mut record = SessionRecord::default();
    record.id = "sess-1".into();
    record.name = "kept".into();
    record.updated_at = "2024-01-01T00:00:00+00:00".into();
    let store = SessionStore::with_source(
        dir.path().join("unused"),
        Arc::new(MemorySessions {
            records: vec![record],
        }),
    );
    let command = Command::from_binary(&binary)
        .print()
        .permission(PermissionMode::ReadOnly)
        .data_dir(dir.path().join("data"))
        .session("sess-1");
    let agent = Agent::new(&command)
        .with_name("fleet-agent-store")
        .with_session_store(store)
        .without_checkpoints()
        .with_options(RunOptions::default().session_timeout(Duration::from_millis(100)));
    let mut fleet = Fleet::new(support::fleet_options(|opts| opts.status_dir = None));

    let output = agent.run_in_fleet(&mut fleet, "continue").unwrap();
    assert!(output.success());
    assert_eq!(output.session_id(), Some("sess-1"));
}

#[test]
fn command_helpers_share_options_and_a_custom_store() {
    let dir = support::temp_dir();
    let binary = support::stub_with_version(dir.path(), "client", "echo client");
    let store = SessionStore::with_source(
        "/unused/data",
        Arc::new(MemorySessions {
            records: Vec::new(),
        }),
    );
    let command = Command::from_binary(&binary)
        .permission(PermissionMode::ReadOnly)
        .data_dir(dir.path().join("data"));
    let options = RunOptions::default()
        .preflight(Preflight::Full)
        .session_store(store.clone());

    assert_eq!(command.session_store(), SessionStore::for_command(&command));
    assert_eq!(
        command
            .agent("reviewer")
            .with_options(options.clone())
            .sessions(),
        store
    );
    assert_eq!(options.spawn.preflight, Preflight::Full);

    let output = command.run_with_options("go", &options).unwrap();
    assert_eq!(output.text, "client");
}

#[test]
fn fallible_loop_checks_report_errors_as_outcomes() {
    let dir = support::temp_dir();
    let binary = support::stub_with_version(dir.path(), "fallible", "echo ok");
    let command = cmd(&binary, "", dir.path(), "fallible");
    let agent = Agent::new(&command)
        .with_name("fallible")
        .with_options(RunOptions::default().session_timeout(Duration::from_millis(50)));
    let outcome = Loop::try_new(agent, |_| {
        Err(zerostack_client_sdk::error::Error::InvalidArgs(
            "check broke".into(),
        ))
    })
    .with_options(
        LoopOptions::default()
            .max_attempts(3)
            .checkpoint(false)
            .session_name("fallible"),
    )
    .run("go")
    .unwrap();
    assert!(!outcome.passed());
    assert_eq!(
        outcome.failure(),
        Some(&LoopFailure::CheckError(
            "invalid arguments: check broke".into()
        ))
    );
    assert_eq!(outcome.attempts().len(), 1);
}

#[test]
fn loop_prompt_strategy_and_hooks_can_adapt_between_attempts() {
    let dir = support::temp_dir();
    let binary = support::stub_with_version(dir.path(), "adaptive", "echo \"$*\"");
    let command = cmd(&binary, "", dir.path(), "adaptive");
    let starts = Arc::new(Mutex::new(Vec::new()));
    let ends = Arc::new(Mutex::new(Vec::new()));
    let start_hook = Arc::clone(&starts);
    let end_hook = Arc::clone(&ends);

    let agent = Agent::new(&command)
        .with_name("adaptive")
        .with_options(RunOptions::default().session_timeout(Duration::from_millis(50)));
    let outcome = Loop::new(agent, |attempt| {
        attempt
            .output
            .as_ref()
            .is_some_and(|output| output.text.contains("second"))
    })
    .with_options(
        LoopOptions::default()
            .max_attempts(2)
            .checkpoint(false)
            .session_name("adaptive"),
    )
    .with_prompt_fn(|_| Some("second".into()))
    .on_attempt_start(move |attempt| start_hook.lock().unwrap().push(attempt))
    .on_attempt_end(move |attempt| end_hook.lock().unwrap().push(attempt.attempt))
    .with_backoff(|_| Duration::from_millis(1))
    .run("first")
    .unwrap();

    assert!(outcome.passed());
    assert_eq!(outcome.attempts().len(), 2);
    assert_eq!(*starts.lock().unwrap(), [1, 2]);
    assert_eq!(*ends.lock().unwrap(), [1, 2]);
    assert!(
        outcome.attempts()[1]
            .output
            .as_ref()
            .unwrap()
            .text
            .contains("second")
    );
}

#[test]
fn tee_capture_files_are_private_and_new() {
    let dir = support::temp_dir();
    let binary = support::stub_with_version(dir.path(), "tee-private", "echo hi");
    let command = cmd(&binary, "", dir.path(), "tee-private");
    let logs = dir.path().join("public-logs");
    std::fs::create_dir_all(&logs).unwrap();
    let mut instance = Instance::spawn(
        &command,
        SpawnOptions::default().capture(Capture::Tee { dir: logs.clone() }),
    )
    .unwrap();
    let _ = instance.wait_output(Some(Duration::from_secs(5))).unwrap();
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(logs.join(format!("{}.stdout", instance.id())))
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600);
}
