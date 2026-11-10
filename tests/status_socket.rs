//! The `--status-socket` protocol: parsing, state machine, listener behaviour.

use std::io::Write;
use std::os::unix::net::{UnixListener, UnixStream};
use std::time::Duration;

use zerostack_client_sdk::{InstanceState, Signal, StatusListener};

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
        matches!(err, zerostack_client_sdk::Error::Timeout(_)),
        "{err}"
    );
}
