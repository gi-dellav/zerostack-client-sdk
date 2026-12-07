#![cfg(feature = "async")]

//! Async fleet management.

mod support;

use std::time::{Duration, Instant};

use tokio::io::AsyncWriteExt;
use zerostack_client_sdk::Command;
use zerostack_client_sdk::asynchronous::AsyncFleet;
use zerostack_client_sdk::binary::Preflight;
use zerostack_client_sdk::error::Error;
use zerostack_client_sdk::status::{InstanceState, Signal};

fn cmd(dir: &std::path::Path, body: &str) -> Command {
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let binary = support::stub_with_version(dir, &format!("zerostack-{n}"), body);
    Command::from_binary(&binary).print().message("go")
}

fn alive(pid: u32) -> bool {
    unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wait_all_reports_every_instance() {
    let dir = support::temp_dir();
    let mut fleet = AsyncFleet::new(support::fleet_options(|opts| {
        opts.status_dir = Some(dir.path().join("status"))
    }));

    let mut ids = Vec::new();
    for body in ["sleep 0.1\nexit 0", "sleep 0.2\nexit 4", "exit 7"] {
        ids.push(fleet.spawn(&cmd(dir.path(), body)).await.unwrap());
    }
    assert_eq!(fleet.len(), 3);
    assert!(!fleet.is_empty());

    let snapshots = fleet.wait_all(Some(Duration::from_secs(20))).await.unwrap();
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

    fleet.kill_all().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fleet_preflight_option_reaches_every_spawn() {
    let dir = support::temp_dir();
    // A stub that can never pass a full preflight: it reports neither a
    // parseable version nor any flag.
    let binary = support::stub(dir.path(), "no-probe", "echo ran");
    let command = Command::from_binary(&binary).print().message("go");

    let mut strict = AsyncFleet::new(support::fleet_options(|opts| {
        opts.status_dir = None;
        opts.preflight = Preflight::Full;
    }));
    let error = strict.spawn(&command).await.unwrap_err();
    assert!(error.to_string().contains("version"), "{error}");
    assert!(strict.is_empty(), "a refused spawn must not be tracked");

    let mut relaxed = AsyncFleet::new(support::fleet_options(|opts| {
        opts.status_dir = None;
        opts.preflight = Preflight::Off;
    }));
    let id = relaxed.spawn(&command).await.unwrap();
    let snapshots = relaxed
        .wait_all(Some(Duration::from_secs(20)))
        .await
        .unwrap();
    assert_eq!(snapshots.len(), 1);
    assert_eq!(snapshots[0].id, id);
    assert!(snapshots[0].exit.unwrap().success);
    let output = relaxed.output(&id).await.expect("tracked output");
    assert_eq!(output.text(), "ran");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn status_signals_are_merged_and_tagged() {
    let dir = support::temp_dir();
    let status_dir = dir.path().join("status");
    let mut fleet = AsyncFleet::new(support::fleet_options(|opts| {
        opts.status_dir = Some(status_dir.clone())
    }));

    let a = fleet.spawn(&cmd(dir.path(), "exec sleep 5")).await.unwrap();
    let b = fleet.spawn(&cmd(dir.path(), "exec sleep 5")).await.unwrap();

    for (id, line) in [(&a, "start"), (&b, "start")] {
        let socket = status_dir.join(format!("{id}.sock"));
        let mut stream = tokio::net::UnixStream::connect(&socket)
            .await
            .expect("status socket is bound");
        stream
            .write_all(format!("{line}\n").as_bytes())
            .await
            .unwrap();
    }

    let mut seen = Vec::new();
    while seen.len() < 2 {
        let (id, signal) = fleet
            .next_event(Duration::from_secs(10))
            .await
            .expect("next event")
            .expect("merged signal");
        seen.push((id, signal));
    }
    assert!(seen.iter().all(|(_, signal)| *signal == Signal::Start));
    assert!(seen.iter().any(|(id, _)| *id == a));
    assert!(seen.iter().any(|(id, _)| *id == b));

    let states: Vec<_> = fleet.list().unwrap().iter().map(|s| s.state).collect();
    assert!(
        states.iter().all(|s| *s == InstanceState::Working),
        "{states:?}"
    );

    fleet.kill_all().await.unwrap();
    let states: Vec<_> = fleet.list().unwrap().iter().map(|s| s.state).collect();
    assert!(
        states.iter().all(|s| *s == InstanceState::Exited),
        "{states:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn max_parallel_waits_asynchronously_for_a_slot() {
    let dir = support::temp_dir();
    let mut fleet = AsyncFleet::new(support::fleet_options(|opts| {
        opts.max_parallel = 1;
        opts.status_dir = None;
    }));

    fleet
        .spawn(&cmd(dir.path(), "exec sleep 0.4"))
        .await
        .unwrap();
    let started = Instant::now();
    fleet.spawn(&cmd(dir.path(), "exit 0")).await.unwrap();
    let waited = started.elapsed();
    assert!(
        waited >= Duration::from_millis(200),
        "second spawn should wait for the first to exit, waited {waited:?}"
    );

    assert_eq!(
        fleet
            .wait_all(Some(Duration::from_secs(10)))
            .await
            .unwrap()
            .len(),
        2
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn zero_max_parallel_is_an_error() {
    let dir = support::temp_dir();
    let mut fleet = AsyncFleet::new(support::fleet_options(|opts| {
        opts.max_parallel = 0;
        opts.status_dir = None;
    }));
    let err = fleet.spawn(&cmd(dir.path(), "exit 0")).await.unwrap_err();
    assert!(matches!(err, Error::InvalidArgs(_)), "{err}");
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fleet_exposes_sessions_and_output_for_its_instances() {
    let dir = support::temp_dir();
    let data = dir.path().join("data");
    let binary = support::stub_with_version(dir.path(), "zerostack-session", SESSION_STUB);
    let command = Command::from_binary(&binary)
        .print()
        .message("go")
        .data_dir(&data);

    let mut fleet = AsyncFleet::new(support::fleet_options(|opts| opts.status_dir = None));
    let id = fleet.spawn(&command).await.unwrap();
    fleet.wait_all(Some(Duration::from_secs(10))).await.unwrap();

    let session = fleet
        .wait_for_session(&id, Duration::from_secs(2))
        .await
        .unwrap()
        .expect("session file");
    assert_eq!(session.id, id.as_str());
    assert_eq!(session.name, id.as_str());
    assert_eq!(fleet.session(&id).await.unwrap().unwrap().id, id.as_str());

    let output = fleet.output(&id).await.expect("tracked output");
    assert_eq!(output.stdout, "done\n");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fleet_can_be_dropped_with_live_children() {
    let dir = support::temp_dir();
    let pid = {
        let mut fleet = AsyncFleet::new(support::fleet_options(|opts| opts.status_dir = None));
        let id = fleet
            .spawn(&cmd(dir.path(), "exec sleep 30"))
            .await
            .unwrap();
        fleet.get(&id).unwrap().pid()
    };
    for _ in 0..200 {
        if !alive(pid) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        !alive(pid),
        "dropping the fleet must not leave children running"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn finished_instances_can_be_evicted() {
    let dir = support::temp_dir();
    let mut fleet = AsyncFleet::new(support::fleet_options(|opts| opts.status_dir = None));
    let mut ids = Vec::new();
    for body in ["exit 0", "sleep 0.05\nexit 0", "exit 3"] {
        ids.push(fleet.spawn(&cmd(dir.path(), body)).await.unwrap());
    }
    fleet.wait_all(Some(Duration::from_secs(10))).await.unwrap();

    let finished = fleet.remove_finished().unwrap();
    assert_eq!(finished.len(), ids.len());
    assert_eq!(fleet.len(), 0);
    for id in &ids {
        assert!(fleet.output(id).await.is_none());
        assert!(fleet.get(id).is_none());
        assert!(fleet.session(id).await.unwrap().is_none());
    }
}
