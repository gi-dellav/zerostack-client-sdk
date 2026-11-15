//! Async coverage for the extension points added alongside the sync API.

#![cfg(all(unix, feature = "async"))]

mod support;

use std::sync::Arc;
use std::time::Duration;

use zerostack_client_sdk::asynchronous::{AsyncInstance, AsyncSessionStore};
use zerostack_client_sdk::instance::{SpawnOptions, StdinMode};
use zerostack_client_sdk::sessions::{SessionRecord, SessionSource, SessionStore};
use zerostack_client_sdk::{AsyncLoop, Client, Command, PermissionMode, RunOptions};

fn cmd(binary: &zerostack_client_sdk::Binary, dir: &std::path::Path, name: &str) -> Command {
    Command::new(binary)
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
    fn load(&self, id: &str) -> zerostack_client_sdk::Result<SessionRecord> {
        self.0
            .iter()
            .find(|record| record.id == id)
            .cloned()
            .ok_or_else(|| zerostack_client_sdk::Error::InvalidArgs(format!("no {id}")))
    }

    fn list(&self) -> zerostack_client_sdk::Result<Vec<SessionRecord>> {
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
    let agent = zerostack_client_sdk::AsyncAgent::new(&command)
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
async fn client_exposes_async_workflows() {
    let dir = support::temp_dir();
    let binary = support::stub_with_version(dir.path(), "async-client", "echo client");
    let client = Client::new(binary)
        .with_data_dir(dir.path().join("data"))
        .with_command(|command| command.permission(PermissionMode::ReadOnly));
    let output = client.run_async("go").await.unwrap();
    assert_eq!(output.text, "client");
}
