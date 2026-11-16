//! Async coverage for the extension points added alongside the sync API.

#![cfg(all(unix, feature = "async"))]

mod support;

use std::sync::Arc;
use std::time::Duration;

use zerostack_client_sdk::Command;
use zerostack_client_sdk::PermissionMode;
use zerostack_client_sdk::asynchronous::AsyncAgent;
use zerostack_client_sdk::asynchronous::AsyncFleet;
use zerostack_client_sdk::asynchronous::AsyncLoop;
use zerostack_client_sdk::asynchronous::{AsyncInstance, AsyncSessionStore};
use zerostack_client_sdk::instance::{SpawnOptions, StdinMode};
use zerostack_client_sdk::run::RunOptions;
use zerostack_client_sdk::sessions::{SessionRecord, SessionSource, SessionStore};

fn cmd(binary: &zerostack_client_sdk::Binary, dir: &std::path::Path, name: &str) -> Command {
    Command::from_binary(binary)
        .print()
        .permission(PermissionMode::ReadOnly)
        .data_dir(dir.join("data"))
        .config_dir(dir.join("config"))
        .home(dir.join("home"))
        .name(name)
}

#[tokio::test]
async fn async_instance_pipes_stdin_and_tees_output() {
    let dir = support::temp_dir();
    let binary = support::stub_with_version(
        dir.path(),
        "async-stdin",
        "read line; echo \"out:$line\"; echo \"err:$line\" >&2",
    );
    let command = cmd(&binary, dir.path(), "async-stdin");
    let logs = dir.path().join("logs");
    let mut instance = AsyncInstance::spawn(
        &command,
        SpawnOptions::default()
            .stdin(StdinMode::Piped)
            .tee_to(&logs),
    )
    .await
    .unwrap();
    let id = instance.id().to_string();
    instance.write_stdin(b"hello\n").await.unwrap();
    instance.close_stdin();
    let (status, output) = instance
        .wait_output(Some(Duration::from_secs(5)))
        .await
        .unwrap();
    assert!(status.success);
    assert_eq!(output.text(), "out:hello");
    assert_eq!(output.stderr, "err:hello\n");
    assert_eq!(
        std::fs::read_to_string(logs.join(format!("{id}.stdout"))).unwrap(),
        "out:hello\n"
    );
}

#[derive(Debug)]
struct MemorySessions(Vec<SessionRecord>);

impl SessionSource for MemorySessions {
    fn load(&self, id: &str) -> zerostack_client_sdk::error::Result<SessionRecord> {
        self.0
            .iter()
            .find(|record| record.id == id)
            .cloned()
            .ok_or_else(|| zerostack_client_sdk::error::Error::InvalidArgs(format!("no {id}")))
    }

    fn list(&self) -> zerostack_client_sdk::error::Result<Vec<SessionRecord>> {
        Ok(self.0.clone())
    }
}

#[tokio::test]
async fn async_session_store_delegates_to_a_custom_source() {
    let mut record = SessionRecord::default();
    record.id = "abc".into();
    record.name = "named".into();
    let store = SessionStore::with_source("/unused", Arc::new(MemorySessions(vec![record])));
    let async_store = AsyncSessionStore::from_store(store);
    assert_eq!(async_store.load("abc").await.unwrap().name, "named");
    assert_eq!(
        async_store.find_by_name("named").await.unwrap().unwrap().id,
        "abc"
    );
    assert_eq!(async_store.list().await.unwrap().len(), 1);
}

#[tokio::test]
async fn async_loop_accepts_an_async_check() {
    let dir = support::temp_dir();
    let binary = support::stub_with_version(dir.path(), "async-check", "echo ok");
    let command = cmd(&binary, dir.path(), "async-check");
    let agent = zerostack_client_sdk::asynchronous::AsyncAgent::new(&command)
        .with_name("async-check")
        .with_options(RunOptions::default().session_timeout(Duration::from_millis(50)));
    let outcome = AsyncLoop::new_async(agent, |attempt| async move {
        Ok(attempt
            .output
            .as_ref()
            .is_some_and(|output| output.text.contains("ok")))
    })
    .with_options(
        zerostack_client_sdk::r#loop::LoopOptions::default()
            .checkpoint(false)
            .session_name("async-check"),
    )
    .run("go")
    .await
    .unwrap();
    assert!(outcome.passed());
}

#[tokio::test]
async fn async_agent_uses_its_custom_session_store_for_correlation() {
    let dir = support::temp_dir();
    let binary = support::stub_with_version(dir.path(), "async-agent-store", "echo ok");
    let mut record = SessionRecord::default();
    record.id = "sess-1".into();
    record.name = "kept".into();
    record.updated_at = "2024-01-01T00:00:00+00:00".into();
    let store = SessionStore::with_source(
        dir.path().join("data"),
        Arc::new(MemorySessions(vec![record])),
    );
    let command = Command::from_binary(&binary)
        .print()
        .permission(PermissionMode::ReadOnly)
        .data_dir(dir.path().join("data"))
        .session("sess-1");
    let agent = zerostack_client_sdk::asynchronous::AsyncAgent::new(&command)
        .with_name("async-store")
        .with_session_store(store)
        .without_checkpoints()
        .with_options(RunOptions::default().session_timeout(Duration::from_millis(100)));

    let output = agent.run("continue").await.unwrap();
    assert!(output.success());
    assert_eq!(output.session_id(), Some("sess-1"));
}

#[tokio::test]
async fn async_agent_run_in_fleet_uses_the_agents_custom_session_store() {
    let dir = support::temp_dir();
    let binary = support::stub_with_version(dir.path(), "async-fleet-agent-store", "echo ok");
    let mut record = SessionRecord::default();
    record.id = "sess-1".into();
    record.name = "kept".into();
    record.updated_at = "2024-01-01T00:00:00+00:00".into();
    let store = SessionStore::with_source(
        dir.path().join("unused"),
        Arc::new(MemorySessions(vec![record])),
    );
    let command = Command::from_binary(&binary)
        .print()
        .permission(PermissionMode::ReadOnly)
        .data_dir(dir.path().join("data"))
        .session("sess-1");
    let agent = AsyncAgent::new(&command)
        .with_name("async-fleet-agent-store")
        .with_session_store(store)
        .without_checkpoints()
        .with_options(RunOptions::default().session_timeout(Duration::from_millis(100)));
    let mut fleet = AsyncFleet::new(support::fleet_options(|opts| opts.status_dir = None));

    let output = agent.run_in_fleet(&mut fleet, "continue").await.unwrap();
    assert!(output.success());
    assert_eq!(output.session_id(), Some("sess-1"));
}

#[tokio::test]
async fn command_helpers_expose_async_workflows() {
    let dir = support::temp_dir();
    let binary = support::stub_with_version(dir.path(), "async-client", "echo client");
    let command = Command::from_binary(&binary)
        .permission(PermissionMode::ReadOnly)
        .data_dir(dir.path().join("data"));
    assert_eq!(command.async_agent("reviewer").name(), "reviewer");
    let output = command.run_async("go").await.unwrap();
    assert_eq!(output.text, "client");
}
