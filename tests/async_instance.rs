#![cfg(feature = "async")]

//! Async spawning, capture, stopping, and status signals.

mod support;

use std::time::{Duration, Instant};

use tokio::io::AsyncWriteExt;
use zerostack_client_sdk::{AsyncInstance, Command, Error, InstanceState, Signal, SpawnOptions};

fn cmd(dir: &std::path::Path, body: &str) -> Command {
    let binary = support::stub_with_version(dir, "zerostack", body);
    Command::new(&binary).print().message("go")
}

fn alive(pid: u32) -> bool {
    unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn captures_stdout_stderr_and_exit_code() {
    let dir = support::temp_dir();
    let command = cmd(dir.path(), "sleep 0.1\necho out\necho err >&2\nexit 3");

    let mut instance = AsyncInstance::spawn(&command, SpawnOptions::default())
        .await
        .unwrap();
    assert_eq!(instance.state(), InstanceState::Starting);
    let (status, output) = instance
        .wait_output(Some(Duration::from_secs(10)))
        .await
        .unwrap();

    assert_eq!(status.code, Some(3));
    assert!(!status.success);
    assert_eq!(output.stdout, "out\n");
    assert_eq!(output.stderr, "err\n");
    assert!(!output.truncated);
    assert_eq!(instance.state(), InstanceState::Exited);
    assert_eq!(instance.exit_status().unwrap().code, Some(3));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn output_is_capped_and_flagged() {
    let dir = support::temp_dir();
    let command = cmd(dir.path(), "printf 'abcdefghij'");
    let mut instance = AsyncInstance::spawn(
        &command,
        SpawnOptions {
            max_output_bytes: 4,
            ..SpawnOptions::default()
        },
    )
    .await
    .unwrap();
    let (_, output) = instance
        .wait_output(Some(Duration::from_secs(10)))
        .await
        .unwrap();
    assert_eq!(output.stdout, "abcd");
    assert!(output.truncated);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn output_can_be_read_more_than_once() {
    let dir = support::temp_dir();
    let command = cmd(dir.path(), "echo once\necho twice >&2");
    let mut instance = AsyncInstance::spawn(&command, SpawnOptions::default())
        .await
        .unwrap();

    let (_, first) = instance
        .wait_output(Some(Duration::from_secs(10)))
        .await
        .unwrap();
    let second = instance.output().await;
    assert_eq!(first, second);
    assert_eq!(second.stdout, "once\n");
    assert_eq!(second.stderr, "twice\n");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn capture_to_files_keeps_output_out_of_memory() {
    let dir = support::temp_dir();
    let logs = dir.path().join("logs");
    let command = cmd(dir.path(), "echo hello-file");

    let mut instance = AsyncInstance::spawn(&command, SpawnOptions::default().files_in(&logs))
        .await
        .unwrap();
    let (_, output) = instance
        .wait_output(Some(Duration::from_secs(10)))
        .await
        .unwrap();
    assert_eq!(output.stdout, "hello-file\n");

    let written: Vec<_> = std::fs::read_dir(&logs)
        .unwrap()
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(written.len(), 2, "stdout and stderr files: {written:?}");
    assert!(written.iter().any(|name| name.ends_with(".stdout")));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn terminate_returns_within_the_grace_period() {
    let dir = support::temp_dir();
    let command = cmd(dir.path(), "exec sleep 30");
    let mut instance = AsyncInstance::spawn(
        &command,
        SpawnOptions {
            termination_grace: Duration::from_secs(2),
            ..SpawnOptions::default()
        },
    )
    .await
    .unwrap();
    let pid = instance.pid();

    let started = Instant::now();
    instance.terminate().await.unwrap();
    let elapsed = started.elapsed();

    assert!(
        elapsed < Duration::from_secs(5),
        "terminate took {elapsed:?}"
    );
    assert_eq!(instance.state(), InstanceState::Exited);
    assert!(!alive(pid), "child must be reaped");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wait_times_out_and_kills_the_child() {
    let dir = support::temp_dir();
    let command = cmd(dir.path(), "exec sleep 30");
    let mut instance = AsyncInstance::spawn(&command, SpawnOptions::default())
        .await
        .unwrap();
    let pid = instance.pid();

    let err = instance
        .wait(Some(Duration::from_millis(150)))
        .await
        .unwrap_err();
    assert!(matches!(err, Error::Timeout(_)), "{err}");
    assert_eq!(instance.state(), InstanceState::Exited);
    assert!(!alive(pid));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dropping_an_instance_kills_and_reaps_it() {
    let dir = support::temp_dir();
    let command = cmd(dir.path(), "exec sleep 30");
    let pid = {
        let instance = AsyncInstance::spawn(&command, SpawnOptions::default())
            .await
            .unwrap();
        instance.pid()
    };
    for _ in 0..200 {
        if !alive(pid) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(!alive(pid), "dropping an instance must not leave a child");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn output_subscribers_receive_live_chunks() {
    let dir = support::temp_dir();
    let command = cmd(dir.path(), "sleep 0.1\nprintf hello");
    let mut instance = AsyncInstance::spawn(&command, SpawnOptions::default())
        .await
        .unwrap();
    let mut output = instance.subscribe_output();

    let mut seen = String::new();
    while !seen.contains("hello") {
        let event = tokio::time::timeout(Duration::from_secs(5), output.recv())
            .await
            .expect("live output event")
            .expect("output stream open");
        seen.push_str(&event.text);
    }
    instance
        .wait_output(Some(Duration::from_secs(10)))
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn status_socket_reports_run_state_asynchronously() {
    let dir = support::temp_dir();
    let socket = dir.path().join("sock/run.sock");
    let command = cmd(dir.path(), "exec sleep 5");

    let mut instance =
        AsyncInstance::spawn(&command, SpawnOptions::default().status_socket(&socket))
            .await
            .unwrap();
    let mut signals = instance.subscribe_status().expect("status subscription");

    let mut stream = tokio::net::UnixStream::connect(&socket)
        .await
        .expect("status socket is bound");
    stream.write_all(b"start\n").await.unwrap();

    let state = instance
        .status_listener()
        .unwrap()
        .wait_for_state(InstanceState::Working, Some(Duration::from_secs(5)))
        .await
        .unwrap();
    assert_eq!(state, InstanceState::Working);

    let signal = tokio::time::timeout(Duration::from_secs(5), signals.recv())
        .await
        .expect("status signal")
        .expect("status stream open");
    assert_eq!(signal, Signal::Start);

    instance.terminate().await.unwrap();
    assert_eq!(instance.state(), InstanceState::Exited);
}
