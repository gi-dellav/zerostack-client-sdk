//! Spawning, capturing, stopping and reaping real processes (stubs).

mod support;

use std::io::Write;
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

use zerostack_client_sdk::Command;
use zerostack_client_sdk::error::Error;
use zerostack_client_sdk::instance::{
    Capture, Instance, InstanceId, OutputObserver, SpawnOptions, Stream,
};
use zerostack_client_sdk::status::InstanceState;

fn cmd(dir: &std::path::Path, body: &str) -> Command {
    let binary = support::stub_with_version(dir, "zerostack", body);
    Command::from_binary(&binary).print().message("go")
}

fn alive(pid: u32) -> bool {
    // `kill(pid, 0)` succeeds while the pid exists and is not reapable.
    unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
}

#[test]
fn captures_stdout_stderr_and_exit_code() {
    let dir = support::temp_dir();
    let command = cmd(dir.path(), "sleep 0.1\necho out\necho err >&2\nexit 3");

    let mut instance = Instance::spawn(&command, SpawnOptions::default()).unwrap();
    assert_eq!(instance.state(), InstanceState::Starting);
    let (status, output) = instance.wait_output(Some(Duration::from_secs(10))).unwrap();

    assert_eq!(status.code, Some(3));
    assert!(!status.success);
    assert_eq!(output.stdout, "out\n");
    assert_eq!(output.stderr, "err\n");
    assert!(!output.truncated);
    assert_eq!(instance.state(), InstanceState::Exited);
    assert_eq!(instance.exit_status().unwrap().code, Some(3));
}

#[test]
fn output_is_capped_and_flagged() {
    let dir = support::temp_dir();
    let command = cmd(dir.path(), "printf 'abcdefghij'");
    let mut instance = Instance::spawn(
        &command,
        support::spawn_options(|opts| opts.max_output_bytes = 4),
    )
    .unwrap();
    let (_, output) = instance.wait_output(Some(Duration::from_secs(10))).unwrap();
    assert_eq!(output.stdout, "abcd");
    assert!(output.truncated);
}

#[test]
fn output_can_be_read_more_than_once() {
    let dir = support::temp_dir();
    let command = cmd(dir.path(), "echo once\necho twice >&2");
    let mut instance = Instance::spawn(&command, SpawnOptions::default()).unwrap();

    let (_, first) = instance.wait_output(Some(Duration::from_secs(10))).unwrap();
    let second = instance.output();
    assert_eq!(first, second);
    assert_eq!(second.stdout, "once\n");
    assert_eq!(second.stderr, "twice\n");
}

#[test]
fn capture_to_files_keeps_output_out_of_memory() {
    let dir = support::temp_dir();
    let logs = dir.path().join("logs");
    let command = cmd(dir.path(), "echo hello-file");

    let mut instance = Instance::spawn(&command, SpawnOptions::default().files_in(&logs)).unwrap();
    let (_, output) = instance.wait_output(Some(Duration::from_secs(10))).unwrap();
    assert_eq!(output.stdout, "hello-file\n");

    let written: Vec<_> = std::fs::read_dir(&logs)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(written.len(), 2, "stdout and stderr files: {written:?}");
    assert!(written.iter().any(|name| name.ends_with(".stdout")));
}

#[cfg(unix)]
#[test]
fn capture_files_and_new_directories_are_owner_only() {
    use std::os::unix::fs::PermissionsExt;

    let dir = support::temp_dir();
    let logs = dir.path().join("logs");
    let command = cmd(dir.path(), "echo secret");

    let mut instance = Instance::spawn(&command, SpawnOptions::default().files_in(&logs)).unwrap();
    let (_, output) = instance.wait_output(Some(Duration::from_secs(10))).unwrap();
    assert_eq!(output.stdout, "secret\n");

    let directory_mode = std::fs::metadata(&logs).unwrap().permissions().mode() & 0o777;
    assert_eq!(directory_mode & 0o077, 0, "{directory_mode:o}");
    for entry in std::fs::read_dir(&logs).unwrap().flatten() {
        let mode = entry.metadata().unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "{}", entry.path().display());
    }
}

#[cfg(unix)]
#[test]
fn capture_files_do_not_clobber_existing_paths() {
    let dir = support::temp_dir();
    let logs = dir.path().join("logs");
    std::fs::create_dir_all(&logs).unwrap();
    let id = InstanceId::new();
    let existing = logs.join(format!("{id}.stdout"));
    support::write(&existing, "keep me");
    let command = cmd(dir.path(), "echo replaced");

    let err =
        Instance::spawn(&command, SpawnOptions::default().id(id).files_in(&logs)).unwrap_err();
    assert!(matches!(err, Error::Io(_)), "{err}");
    assert_eq!(std::fs::read_to_string(&existing).unwrap(), "keep me");
}

#[test]
fn terminate_returns_within_the_grace_period() {
    let dir = support::temp_dir();
    let command = cmd(dir.path(), "exec sleep 30");
    let mut instance = Instance::spawn(
        &command,
        support::spawn_options(|opts| opts.termination_grace = Duration::from_secs(2)),
    )
    .unwrap();
    let pid = instance.pid();

    let started = Instant::now();
    instance.terminate().unwrap();
    let elapsed = started.elapsed();

    assert!(
        elapsed < Duration::from_secs(5),
        "terminate took {elapsed:?}"
    );
    assert_eq!(instance.state(), InstanceState::Exited);
    assert!(!alive(pid), "child must be reaped");
}

#[test]
fn dropping_an_instance_kills_and_reaps_it() {
    let dir = support::temp_dir();
    let command = cmd(dir.path(), "exec sleep 30");
    let pid = {
        let instance = Instance::spawn(&command, SpawnOptions::default()).unwrap();
        instance.pid()
    };
    // Give the kernel a moment to finish the reap.
    for _ in 0..100 {
        if !alive(pid) {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(!alive(pid), "dropping an instance must not leave a child");
}

#[test]
fn wait_times_out_and_kills_the_child() {
    let dir = support::temp_dir();
    let command = cmd(dir.path(), "exec sleep 30");
    let mut instance = Instance::spawn(&command, SpawnOptions::default()).unwrap();
    let pid = instance.pid();

    let err = instance.wait(Some(Duration::from_millis(150))).unwrap_err();
    assert!(matches!(err, Error::Timeout(_)), "{err}");
    assert_eq!(instance.state(), InstanceState::Exited);
    assert!(!alive(pid));
}

#[test]
fn status_socket_reports_run_state_for_a_spawned_instance() {
    let dir = support::temp_dir();
    let socket = dir.path().join("sock/run.sock");
    let command = cmd(dir.path(), "sleep 1");

    let mut instance =
        Instance::spawn(&command, SpawnOptions::default().status_socket(&socket)).unwrap();
    assert_eq!(instance.state(), InstanceState::Starting);

    let mut stream = UnixStream::connect(&socket).expect("status socket is bound");
    stream.write_all(b"start\n").unwrap();

    let mut observed = InstanceState::Starting;
    for _ in 0..200 {
        observed = instance.poll().unwrap();
        if observed == InstanceState::Working {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(observed, InstanceState::Working);

    instance.terminate().unwrap();
    assert_eq!(instance.state(), InstanceState::Exited);
}

#[test]
fn session_name_is_forwarded_as_the_name_flag() {
    let dir = support::temp_dir();
    let command = cmd(dir.path(), r#"for arg in "$@"; do echo "arg=$arg"; done"#);
    let mut instance = Instance::spawn(
        &command,
        support::spawn_options(|opts| {
            opts.capture = Capture::Piped;
            opts.session_name = Some("sdk-name".into());
        }),
    )
    .unwrap();
    assert_eq!(instance.session_name(), Some("sdk-name"));
    let (_, output) = instance.wait_output(Some(Duration::from_secs(10))).unwrap();
    assert!(
        output.stdout.contains("arg=--name=sdk-name"),
        "{}",
        output.stdout
    );
}

#[test]
fn session_name_reports_a_name_configured_on_the_command() {
    let dir = support::temp_dir();
    let command = cmd(dir.path(), "exec sleep 5").name("from-command");
    let instance = Instance::spawn(&command, SpawnOptions::default()).unwrap();
    assert_eq!(instance.session_name(), Some("from-command"));

    let binary = support::stub_with_version(dir.path(), "zerostack-second", "exec sleep 5");
    let command = Command::from_binary(&binary)
        .print()
        .message("go")
        .name("from-command");
    let instance = Instance::spawn(
        &command,
        SpawnOptions::default().session_name("from-options"),
    )
    .unwrap();
    assert_eq!(instance.session_name(), Some("from-options"));
}

#[test]
fn relative_status_socket_paths_are_passed_absolutely() {
    let cwd = std::env::current_dir().unwrap();
    let dir = tempfile::Builder::new()
        .prefix("zs-")
        .tempdir_in(&cwd)
        .unwrap();
    let work = dir.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let relative = dir.path().strip_prefix(&cwd).unwrap().join("run.sock");
    let absolute = dir.path().join("run.sock");
    let binary = support::stub_with_version(
        dir.path(),
        "zerostack-relative-socket",
        r#"for arg in "$@"; do echo "arg=$arg"; done"#,
    );

    // The path comes from SpawnOptions.
    let command = Command::from_binary(&binary)
        .print()
        .message("go")
        .cwd(&work);
    let mut instance =
        Instance::spawn(&command, SpawnOptions::default().status_socket(&relative)).unwrap();
    let (_, output) = instance.wait_output(Some(Duration::from_secs(10))).unwrap();
    assert!(
        output
            .stdout
            .contains(&format!("arg=--status-socket={}", absolute.display())),
        "{}",
        output.stdout
    );

    // ... or was already configured on the command.
    let command = Command::from_binary(&binary)
        .print()
        .message("go")
        .cwd(&work)
        .status_socket(&relative);
    let mut instance = Instance::spawn(&command, SpawnOptions::default()).unwrap();
    let (_, output) = instance.wait_output(Some(Duration::from_secs(10))).unwrap();
    assert!(
        output
            .stdout
            .contains(&format!("arg=--status-socket={}", absolute.display())),
        "{}",
        output.stdout
    );
}

#[test]
fn output_observer_sees_both_streams_from_the_first_byte() {
    use std::sync::{Arc, Mutex};

    let dir = support::temp_dir();
    let command = cmd(dir.path(), "echo out\necho err >&2");
    let seen = Arc::new(Mutex::new(Vec::new()));
    let observer = OutputObserver::new({
        let seen = Arc::clone(&seen);
        move |event| seen.lock().unwrap().push(event)
    });

    let mut instance =
        Instance::spawn(&command, SpawnOptions::default().output_observer(observer)).unwrap();
    let (_, output) = instance.wait_output(Some(Duration::from_secs(10))).unwrap();
    assert_eq!(output.stdout, "out\n");
    assert_eq!(output.stderr, "err\n");

    let seen = seen.lock().unwrap();
    assert!(
        seen.iter()
            .any(|event| event.stream == Stream::Stdout && event.text.contains("out")),
        "{seen:?}"
    );
    assert!(
        seen.iter()
            .any(|event| event.stream == Stream::Stderr && event.text.contains("err")),
        "{seen:?}"
    );
}

#[test]
fn subscribe_output_receives_chunks_produced_after_the_subscription() {
    let dir = support::temp_dir();
    let command = cmd(dir.path(), "sleep 0.2\necho late");
    let mut instance = Instance::spawn(&command, SpawnOptions::default()).unwrap();
    let events = instance.subscribe_output();

    let (_, output) = instance.wait_output(Some(Duration::from_secs(10))).unwrap();
    assert_eq!(output.stdout, "late\n");

    let mut chunks = Vec::new();
    while let Ok(event) = events.try_recv() {
        chunks.push((event.stream, event.text));
    }
    assert!(
        chunks
            .iter()
            .any(|(stream, text)| *stream == Stream::Stdout && text.contains("late")),
        "{chunks:?}"
    );
}

#[test]
fn live_output_does_not_corrupt_utf8_split_across_reads() {
    use std::sync::{Arc, Mutex};

    let dir = support::temp_dir();
    let command = cmd(dir.path(), "printf '\\303'; sleep 0.2; printf '\\251\\n'");
    let seen = Arc::new(Mutex::new(Vec::new()));
    let observer = OutputObserver::new({
        let seen = Arc::clone(&seen);
        move |event| seen.lock().unwrap().push(event)
    });

    let mut instance =
        Instance::spawn(&command, SpawnOptions::default().output_observer(observer)).unwrap();
    let (_, output) = instance.wait_output(Some(Duration::from_secs(10))).unwrap();
    assert_eq!(output.stdout, "é\n");

    let seen = seen.lock().unwrap();
    let live: String = seen
        .iter()
        .filter(|event| event.stream == Stream::Stdout)
        .map(|event| event.text.as_str())
        .collect();
    assert!(
        live.contains('é') && !live.contains('\u{FFFD}'),
        "split UTF-8 must survive live decoding: {live:?}"
    );
}

#[test]
fn wait_for_state_follows_status_signals() {
    let dir = support::temp_dir();
    let socket = dir.path().join("sock/state.sock");
    let command = cmd(dir.path(), "exec sleep 5");
    let mut instance =
        Instance::spawn(&command, SpawnOptions::default().status_socket(&socket)).unwrap();

    let mut stream = UnixStream::connect(&socket).expect("status socket is bound");
    stream.write_all(b"start\n").unwrap();

    let state = instance
        .wait_for_state(InstanceState::Working, Some(Duration::from_secs(5)))
        .unwrap();
    assert_eq!(state, InstanceState::Working);

    instance.terminate().unwrap();
}

#[test]
fn process_group_kills_background_descendants() {
    let dir = support::temp_dir();
    let pidfile = dir.path().join("background.pid");
    let body = format!("sleep 30 &\necho $! > '{}'\necho done", pidfile.display());
    let command = cmd(dir.path(), &body);

    let mut instance = Instance::spawn(
        &command,
        support::spawn_options(|opts| {
            opts.output_drain_timeout = Duration::from_millis(500);
        }),
    )
    .unwrap();
    let (status, output) = instance.wait_output(Some(Duration::from_secs(10))).unwrap();
    assert!(status.success, "{output:?}");
    assert!(output.stdout.contains("done"), "{output:?}");

    let background: u32 = std::fs::read_to_string(&pidfile)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    for _ in 0..200 {
        if !alive(background) {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        !alive(background),
        "the child's process group must be killed when it exits"
    );
}

#[test]
fn old_zerostack_is_rejected_before_spawning() {
    let dir = support::temp_dir();
    let marker = dir.path().join("ran");
    let body = format!("echo ran > '{}'", marker.display());
    let help = support::help_text(&["--print"]);
    let binary =
        support::stub_with_help_version(dir.path(), "zerostack-old", &help, &body, "1.7.9");
    let command = Command::from_binary(&binary).print().message("go");

    let err = Instance::spawn(&command, SpawnOptions::default()).unwrap_err();
    assert!(matches!(err, Error::Unsupported { .. }), "{err}");
    assert!(err.to_string().contains("1.8.0"), "{err}");
    assert!(
        !marker.exists(),
        "no process may start after preflight fails"
    );
}

#[test]
fn status_socket_feature_is_preflighted() {
    let dir = support::temp_dir();
    let help = support::help_text(&["--print"]);
    let binary = support::stub_with_help_version(
        dir.path(),
        "zerostack-no-status",
        &help,
        "exit 0",
        support::STUB_VERSION,
    );
    let command = Command::from_binary(&binary).print().message("go");
    let socket = dir.path().join("status.sock");

    let err =
        Instance::spawn(&command, SpawnOptions::default().status_socket(&socket)).unwrap_err();
    assert!(matches!(err, Error::Unsupported { .. }), "{err}");
    assert!(!socket.exists(), "the bound socket must be cleaned up");
}

#[test]
fn exit_status_reports_the_terminating_signal_and_duration() {
    let dir = support::temp_dir();
    let command = cmd(dir.path(), "exec sleep 30");
    let mut instance = Instance::spawn(&command, SpawnOptions::default()).unwrap();

    instance.kill().unwrap();
    let status = instance.exit_status().unwrap();
    assert_eq!(status.signal, Some(libc::SIGKILL));
    assert!(status.code.is_none());
    assert!(instance.duration().is_some());
}
