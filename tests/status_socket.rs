//! The `--status-socket` protocol: parsing, state machine, listener behaviour.

use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::time::{Duration, Instant};

use zerostack_client_sdk::error::Error;
use zerostack_client_sdk::status::{InstanceState, Signal, StatusListener};

mod support;

fn send(path: &std::path::Path, line: &str) {
    let mut stream = UnixStream::connect(path).expect("connect to status socket");
    stream
        .write_all(format!("{line}\n").as_bytes())
        .expect("write");
}

fn recv(rx: &std::sync::mpsc::Receiver<Signal>) -> Signal {
    rx.recv_timeout(Duration::from_secs(5))
        .expect("signal arrives")
}

#[test]
fn documented_sequence_moves_the_state_machine() {
    let dir = support::temp_dir();
    let path = dir.path().join("run.sock");
    let listener = StatusListener::bind(&path).unwrap();
    assert_eq!(listener.state(), InstanceState::Starting);

    let events = listener.subscribe();

    // Receiving the signal also proves the state update happened: `dispatch`
    // updates state before it forwards.
    send(&path, "start");
    assert_eq!(recv(&events), Signal::Start);
    assert_eq!(listener.state(), InstanceState::Working);

    send(&path, "blocked:permission");
    assert_eq!(recv(&events), Signal::BlockedPermission);
    assert_eq!(listener.state(), InstanceState::WaitingPermission);

    send(&path, "state:working");
    assert_eq!(recv(&events), Signal::StateWorking);
    assert_eq!(listener.state(), InstanceState::Working);

    send(&path, "stop");
    assert_eq!(recv(&events), Signal::Stop);
    assert_eq!(listener.state(), InstanceState::Idle);
}

#[test]
fn unknown_lines_are_counted_and_ignored() {
    let dir = support::temp_dir();
    let path = dir.path().join("unknown.sock");
    let listener = StatusListener::bind(&path).unwrap();
    let events = listener.subscribe();

    send(&path, "start");
    send(&path, "something-new");
    send(&path, "blocked:chain");

    assert_eq!(
        events.recv_timeout(Duration::from_secs(5)).unwrap(),
        Signal::Start
    );
    assert_eq!(
        events.recv_timeout(Duration::from_secs(5)).unwrap(),
        Signal::Unknown("something-new".into())
    );
    assert_eq!(
        events.recv_timeout(Duration::from_secs(5)).unwrap(),
        Signal::Blocked("chain".into())
    );
    assert_eq!(listener.unknown_count(), 1);
    // A future `blocked:` reason is a permission-style wait.
    assert_eq!(listener.state(), InstanceState::WaitingPermission);
}

#[test]
fn overlong_socket_paths_are_rejected_with_a_hint() {
    let dir = support::temp_dir();
    let path = dir.path().join("x".repeat(300));
    let err = StatusListener::bind(&path).unwrap_err();
    let message = err.to_string();
    assert!(matches!(&err, Error::InvalidArgs(_)), "{err}");
    assert!(message.contains("at most"), "{message}");
    assert!(message.contains("shorter"), "{message}");
    assert!(!path.exists(), "the overlong path must not be created");
}

#[test]
fn a_stale_socket_file_does_not_block_binding() {
    let dir = support::temp_dir();
    let path = dir.path().join("stale.sock");

    // Simulate a crashed listener: the inode stays, nobody accepts.
    let orphan = UnixListener::bind(&path).unwrap();
    drop(orphan);
    assert!(path.exists(), "the stale socket file must still be there");

    let listener = StatusListener::bind(&path).expect("bind over a stale socket");
    let events = listener.subscribe();
    send(&path, "start");
    assert_eq!(recv(&events), Signal::Start);
    assert_eq!(listener.state(), InstanceState::Working);
}

#[test]
fn binding_refuses_a_regular_file() {
    let dir = support::temp_dir();
    let path = dir.path().join("not-a-socket");
    std::fs::write(&path, "keep me").unwrap();

    let err = StatusListener::bind(&path).unwrap_err();
    assert!(
        matches!(err, zerostack_client_sdk::error::Error::InvalidArgs(_)),
        "{err}"
    );
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "keep me");
}

#[test]
fn binding_refuses_a_live_socket() {
    let dir = support::temp_dir();
    let path = dir.path().join("live.sock");
    let listener = StatusListener::bind(&path).unwrap();

    let err = StatusListener::bind(&path).unwrap_err();
    assert!(
        matches!(err, zerostack_client_sdk::error::Error::InvalidArgs(_)),
        "{err}"
    );

    // The original listener was not unlinked and still works.
    let events = listener.subscribe();
    send(&path, "start");
    assert_eq!(recv(&events), Signal::Start);
}

#[test]
fn binding_refuses_a_symlink() {
    let dir = support::temp_dir();
    let target = dir.path().join("target");
    std::fs::write(&target, "keep me").unwrap();
    let path = dir.path().join("link.sock");
    std::os::unix::fs::symlink(&target, &path).unwrap();

    let err = StatusListener::bind(&path).unwrap_err();
    assert!(
        matches!(err, zerostack_client_sdk::error::Error::InvalidArgs(_)),
        "{err}"
    );
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "keep me");
    assert!(
        std::fs::symlink_metadata(&path)
            .unwrap()
            .file_type()
            .is_symlink()
    );
}

#[test]
fn dropping_the_listener_unlinks_the_socket() {
    let dir = support::temp_dir();
    let path = dir.path().join("drop.sock");
    {
        let listener = StatusListener::bind(&path).unwrap();
        send(&path, "start");
        drop(listener);
    }
    assert!(!path.exists(), "socket must be unlinked on drop");
    // ... and the path is reusable immediately.
    let listener = StatusListener::bind(&path).unwrap();
    assert_eq!(listener.state(), InstanceState::Starting);
}

#[test]
fn dropping_an_old_listener_does_not_unlink_a_replacement() {
    let dir = support::temp_dir();
    let path = dir.path().join("reused.sock");
    let old = StatusListener::bind(&path).unwrap();
    std::fs::remove_file(&path).unwrap();
    let replacement = StatusListener::bind(&path).unwrap();

    drop(old);

    let events = replacement.subscribe();
    send(&path, "start");
    assert_eq!(recv(&events), Signal::Start);
}

#[test]
fn dropping_the_listener_after_the_socket_vanishes_does_not_hang() {
    let dir = support::temp_dir();
    let path = dir.path().join("unlinked.sock");
    let listener = StatusListener::bind(&path).unwrap();
    std::fs::remove_file(&path).unwrap();

    let started = Instant::now();
    drop(listener);
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "drop took {:?}",
        started.elapsed()
    );
}

#[test]
fn several_subscribers_each_get_every_signal() {
    let dir = support::temp_dir();
    let path = dir.path().join("multi.sock");
    let listener = StatusListener::bind(&path).unwrap();
    let a = listener.subscribe();
    let b = listener.subscribe();

    send(&path, "start");
    assert_eq!(
        a.recv_timeout(Duration::from_secs(5)).unwrap(),
        Signal::Start
    );
    assert_eq!(
        b.recv_timeout(Duration::from_secs(5)).unwrap(),
        Signal::Start
    );
}

#[test]
fn wait_for_state_wakes_when_the_signal_arrives() {
    let dir = support::temp_dir();
    let path = dir.path().join("wait.sock");
    let listener = StatusListener::bind(&path).unwrap();
    let sender_path = path.clone();
    let sender = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(75));
        send(&sender_path, "start");
    });

    let state = listener
        .wait_for_state(InstanceState::Working, Some(Duration::from_secs(5)))
        .expect("state arrives");
    sender.join().unwrap();
    assert_eq!(state, InstanceState::Working);
    assert_eq!(listener.state(), InstanceState::Working);

    let err = listener
        .wait_for_state(InstanceState::Idle, Some(Duration::from_millis(25)))
        .unwrap_err();
    assert!(
        matches!(err, zerostack_client_sdk::error::Error::Timeout(_)),
        "{err}"
    );
}

#[test]
fn binding_creates_a_private_parent_and_socket() {
    let dir = support::temp_dir();
    let path = dir.path().join("nested/private/run.sock");
    let _listener = StatusListener::bind(&path).unwrap();

    let parent_mode = std::fs::metadata(path.parent().unwrap())
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(
        parent_mode & 0o077,
        0,
        "parent must not be group/world accessible"
    );
    let socket_mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(socket_mode, 0o600);
}

#[test]
fn binding_does_not_change_an_existing_parent_directory() {
    let dir = support::temp_dir();
    let parent = dir.path().join("shared");
    std::fs::create_dir(&parent).unwrap();
    std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o755)).unwrap();

    let path = parent.join("run.sock");
    let _listener = StatusListener::bind(&path).unwrap();

    let parent_mode = std::fs::metadata(&parent).unwrap().permissions().mode() & 0o777;
    assert_eq!(
        parent_mode, 0o755,
        "an existing parent (e.g. /tmp) must not be chmodded"
    );
}

#[test]
fn dropping_the_listener_is_not_blocked_by_a_silent_client() {
    let dir = support::temp_dir();
    let path = dir.path().join("silent.sock");
    let listener = StatusListener::bind(&path).unwrap();
    let silent = UnixStream::connect(&path).expect("connect");
    // Let the accept loop pick the connection up and block in read.
    std::thread::sleep(Duration::from_millis(100));

    let started = Instant::now();
    drop(listener);
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(5),
        "dropping a listener behind a silent client took {elapsed:?}"
    );
    drop(silent);
}
