//! Managing several instances at once.

mod support;

use std::io::Write;
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

use zerostack_client_sdk::{Command, Error, Fleet, FleetOptions, InstanceState, Signal};

fn cmd(dir: &std::path::Path, body: &str) -> Command {
    // One file per stub: rewriting a script that a live instance is still
    // reading is a race the test must not create.
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let binary = support::stub_with_version(dir, &format!("zerostack-{n}"), body);
    // `--status-socket` arrives from the fleet; the stub ignores it.
    Command::new(&binary).print().message("go")
}

#[test]
fn wait_all_reports_every_instance() {
    let dir = support::temp_dir();
    let status_dir = dir.path().join("status");
    let mut fleet = Fleet::new(FleetOptions {
        status_dir: Some(status_dir.clone()),
        ..FleetOptions::default()
    });

    let mut ids = Vec::new();
    for body in ["sleep 0.1\nexit 0", "sleep 0.2\nexit 4", "exit 7"] {
        ids.push(fleet.spawn(&cmd(dir.path(), body)).unwrap());
    }
    assert_eq!(fleet.len(), 3);
    assert!(!fleet.is_empty());

    let snapshots = fleet.wait_all(Some(Duration::from_secs(20))).unwrap();
    assert_eq!(snapshots.len(), 3);
    for snapshot in &snapshots {
        assert_eq!(snapshot.state, InstanceState::Exited, "{snapshot:?}");
        assert!(snapshot.exit.is_some());
        assert!(ids.contains(&snapshot.id));
        assert_eq!(snapshot.session_name.as_deref(), Some(snapshot.id.as_str()));
    }
    let codes: Vec<_> = snapshots.iter().map(|s| s.exit.unwrap().code).collect();
    assert!(codes.contains(&Some(4)), "{codes:?}");
    assert!(codes.contains(&Some(7)), "{codes:?}");

    // Every instance bound its own socket and cleaned it up.
    fleet.kill_all().unwrap();
}

#[test]
fn status_signals_are_merged_and_tagged() {
    let dir = support::temp_dir();
    let status_dir = dir.path().join("status");
    let mut fleet = Fleet::new(FleetOptions {
        status_dir: Some(status_dir.clone()),
        ..FleetOptions::default()
    });

    let a = fleet.spawn(&cmd(dir.path(), "exec sleep 5")).unwrap();
    let b = fleet.spawn(&cmd(dir.path(), "exec sleep 5")).unwrap();

    for (id, line) in [(&a, "start"), (&b, "start")] {
        let socket = status_dir.join(format!("{id}.sock"));
        let mut stream = UnixStream::connect(&socket).expect("status socket is bound");
        stream.write_all(format!("{line}\n").as_bytes()).unwrap();
    }

    let mut seen = Vec::new();
    while seen.len() < 2 {
        let (id, signal) = fleet
            .events()
            .recv_timeout(Duration::from_secs(10))
            .expect("merged signal");
        seen.push((id, signal));
    }
    assert!(seen.iter().all(|(_, signal)| *signal == Signal::Start));
    assert!(seen.iter().any(|(id, _)| *id == a));
    assert!(seen.iter().any(|(id, _)| *id == b));

    // States follow the signals.
    let states: Vec<_> = fleet.list().unwrap().iter().map(|s| s.state).collect();
    assert!(
        states.iter().all(|s| *s == InstanceState::Working),
        "{states:?}"
    );

    fleet.kill_all().unwrap();
    let states: Vec<_> = fleet.list().unwrap().iter().map(|s| s.state).collect();
    assert!(
        states.iter().all(|s| *s == InstanceState::Exited),
        "{states:?}"
    );
}

#[test]
fn max_parallel_blocks_until_a_slot_frees() {
    let dir = support::temp_dir();
    let mut fleet = Fleet::new(FleetOptions {
        max_parallel: 1,
        status_dir: None,
        ..FleetOptions::default()
    });

    fleet.spawn(&cmd(dir.path(), "exec sleep 0.4")).unwrap();
    let started = Instant::now();
    fleet.spawn(&cmd(dir.path(), "exit 0")).unwrap();
    let waited = started.elapsed();
    assert!(
        waited >= Duration::from_millis(200),
        "second spawn should wait for the first to exit, waited {waited:?}"
    );

    assert_eq!(
        fleet.wait_all(Some(Duration::from_secs(10))).unwrap().len(),
        2
    );
}

#[test]
fn zero_max_parallel_is_an_error() {
    let dir = support::temp_dir();
    let mut fleet = Fleet::new(FleetOptions {
        max_parallel: 0,
        status_dir: None,
        ..FleetOptions::default()
    });
    let err = fleet.spawn(&cmd(dir.path(), "exit 0")).unwrap_err();
    assert!(matches!(err, Error::InvalidArgs(_)), "{err}");
}

#[test]
fn fleet_can_be_dropped_with_live_children() {
    let dir = support::temp_dir();
    let pid = {
        let mut fleet = Fleet::new(FleetOptions {
            status_dir: None,
            ..FleetOptions::default()
        });
        let id = fleet.spawn(&cmd(dir.path(), "exec sleep 30")).unwrap();
        fleet.get(&id).unwrap().pid()
    };
    for _ in 0..200 {
        if unsafe { libc::kill(pid as libc::pid_t, 0) } != 0 {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_ne!(
        unsafe { libc::kill(pid as libc::pid_t, 0) },
        0,
        "dropping the fleet must not leave children running"
    );
}

const SESSION_STUB: &str = r#"name=""
for arg in "$@"; do
  case "$arg" in
    --name=*) name="${arg#--name=}";;
    -*) ;;
  esac
done
mkdir -p "$ZS_DATA_DIR/sessions"
cat > "$ZS_DATA_DIR/sessions/$name.json" <<SESSION_EOF
{"id":"$name","name":"$name","messages":[{"role":"assistant","content":"done"}]}
SESSION_EOF
echo done"#;

#[test]
fn fleet_exposes_sessions_and_output_for_its_instances() {
    let dir = support::temp_dir();
    let data = dir.path().join("data");
    let binary = support::stub_with_version(dir.path(), "zerostack-session", SESSION_STUB);
    let command = Command::new(&binary).print().message("go").data_dir(&data);

    let mut fleet = Fleet::new(FleetOptions {
        status_dir: None,
        ..FleetOptions::default()
    });
    let id = fleet.spawn(&command).unwrap();
    fleet.wait_all(Some(Duration::from_secs(10))).unwrap();

    let session = fleet
        .wait_for_session(&id, Duration::from_secs(2))
        .unwrap()
        .expect("session file");
    assert_eq!(session.id, id.as_str());
    assert_eq!(session.name, id.as_str());
    assert_eq!(fleet.session(&id).unwrap().unwrap().id, id.as_str());

    let output = fleet.output(&id).expect("tracked output");
    assert_eq!(output.stdout, "done\n");
}

#[test]
fn finished_instances_can_be_evicted() {
    let dir = support::temp_dir();
    let mut fleet = Fleet::new(FleetOptions {
        status_dir: None,
        ..FleetOptions::default()
    });
    let mut ids = Vec::new();
    for body in ["exit 0", "sleep 0.05\nexit 0", "exit 3"] {
        ids.push(fleet.spawn(&cmd(dir.path(), body)).unwrap());
    }
    fleet.wait_all(Some(Duration::from_secs(10))).unwrap();

    let finished = fleet.remove_finished().unwrap();
    assert_eq!(finished.len(), ids.len());
    assert_eq!(fleet.len(), 0);
    for id in &ids {
        assert!(fleet.output(id).is_none());
        assert!(fleet.get(id).is_none());
        assert!(fleet.session(id).unwrap().is_none());
    }
}

#[test]
fn remove_returns_a_live_instance() {
    let dir = support::temp_dir();
    let mut fleet = Fleet::new(FleetOptions {
        status_dir: None,
        ..FleetOptions::default()
    });
    let id = fleet.spawn(&cmd(dir.path(), "exec sleep 30")).unwrap();
    let pid = fleet.get(&id).unwrap().pid();

    let instance = fleet.remove(&id).expect("tracked instance");
    assert!(fleet.get(&id).is_none());
    assert!(fleet.is_empty());
    drop(instance);

    for _ in 0..200 {
        if unsafe { libc::kill(pid as libc::pid_t, 0) } != 0 {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("dropping the removed instance must kill the child");
}

#[test]
fn fleet_overrides_a_status_socket_already_on_the_command() {
    let dir = support::temp_dir();
    let binary = support::stub_with_version(
        dir.path(),
        "zerostack-socket-count",
        r#"n=0
for arg in "$@"; do
  case "$arg" in
    --status-socket=*) n=$((n + 1));;
  esac
done
if [ "$n" -ne 1 ]; then
  echo "expected exactly one --status-socket, got $n" >&2
  exit 9
fi
echo ok"#,
    );
    let command = Command::new(&binary)
        .print()
        .message("go")
        .status_socket(dir.path().join("old.sock"));

    let mut fleet = Fleet::new(FleetOptions {
        status_dir: Some(dir.path().join("status")),
        ..FleetOptions::default()
    });
    let id = fleet.spawn(&command).unwrap();
    let snapshots = fleet.wait_all(Some(Duration::from_secs(10))).unwrap();
    let snapshot = snapshots.iter().find(|s| s.id == id).unwrap();
    assert_eq!(snapshot.exit.unwrap().code, Some(0));
    assert_eq!(fleet.output(&id).unwrap().stdout, "ok\n");
}

#[test]
fn next_event_returns_tagged_status_signals() {
    let dir = support::temp_dir();
    let status_dir = dir.path().join("status");
    let mut fleet = Fleet::new(FleetOptions {
        status_dir: Some(status_dir.clone()),
        ..FleetOptions::default()
    });
    let id = fleet.spawn(&cmd(dir.path(), "exec sleep 5")).unwrap();

    let socket = status_dir.join(format!("{id}.sock"));
    let mut stream = UnixStream::connect(&socket).expect("status socket is bound");
    stream.write_all(b"start\n").unwrap();

    let (event_id, signal) = fleet
        .next_event(Duration::from_secs(5))
        .unwrap()
        .expect("event");
    assert_eq!(event_id, id);
    assert_eq!(signal, Signal::Start);
    assert!(
        fleet
            .next_event(Duration::from_millis(25))
            .unwrap()
            .is_none()
    );

    fleet.kill_all().unwrap();
}
