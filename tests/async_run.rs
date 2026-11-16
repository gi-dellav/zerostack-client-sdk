#![cfg(feature = "async")]

//! Async one-shot runs, sessions, and conversations.

mod support;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use zerostack_client_sdk::sessions::{SessionRecord, SessionSource, SessionStore};
use zerostack_client_sdk::asynchronous::AsyncConversation;
use zerostack_client_sdk::asynchronous::AsyncRun;
use zerostack_client_sdk::Command;
use zerostack_client_sdk::error::Error;
use zerostack_client_sdk::PermissionMode;
use zerostack_client_sdk::run::RunOptions;

fn stub_command(dir: &std::path::Path, body: &str) -> Command {
    let binary = support::stub_with_version(dir, "zerostack", body);
    Command::from_binary(&binary).permission(PermissionMode::ReadOnly)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn print_returns_stdout_as_the_response() {
    let dir = support::temp_dir();
    let command = stub_command(dir.path(), r#"echo "the answer""#);

    let out = AsyncRun::print(&command, "a prompt with spaces")
        .await
        .unwrap();
    assert_eq!(out.text, "the answer");
    assert_eq!(out.stdout, "the answer\n");
    assert_eq!(out.code, Some(0));
    assert!(!out.truncated);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn print_reports_a_non_zero_exit_with_the_stderr_tail() {
    let dir = support::temp_dir();
    let command = stub_command(dir.path(), "echo boom >&2\nexit 7");

    let err = AsyncRun::print(&command, "p").await.unwrap_err();
    match err {
        Error::Exit { code, stderr_tail } => {
            assert_eq!(code, Some(7));
            assert!(stderr_tail.contains("boom"), "{stderr_tail}");
        }
        other => panic!("expected Exit, got {other}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn print_times_out_and_kills_the_child() {
    let dir = support::temp_dir();
    let command = stub_command(dir.path(), "exec sleep 10");
    let err = AsyncRun::print_with_timeout(&command, "p", Duration::from_millis(150))
        .await
        .unwrap_err();
    assert!(matches!(err, Error::Timeout(_)), "{err}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn config_reads_print_config_output() {
    let dir = support::temp_dir();
    let command = stub_command(dir.path(), "echo resolved-config");

    let out = AsyncRun::config(&command).await.unwrap();
    assert_eq!(out.text, "resolved-config");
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn print_session_returns_the_named_session_record() {
    let dir = support::temp_dir();
    let command = session_command(dir.path());

    let out = AsyncRun::print_session(&command, "remember this")
        .await
        .unwrap();
    let name = out.session_name.clone().expect("auto-generated name");
    assert!(name.starts_with("run-"), "{name}");
    let session = out.session.expect("session file found");
    assert_eq!(session.name, name);
    assert_eq!(session.messages[0].role, "assistant");
    assert_eq!(session.total_tokens(), 5);
    assert_eq!(session.total_cost, 0.5);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn print_session_with_a_reused_name_returns_the_new_session() {
    let dir = support::temp_dir();
    support::write(
        dir.path().join("data/sessions/old.json"),
        r#"{"id": "old-session", "name": "reused", "updated_at": "2026-01-01T00:00:00+00:00"}"#,
    );
    let command = session_command(dir.path());
    let options = RunOptions::default().session_name("reused");

    let out = AsyncRun::print_session_with_options(&command, "p", &options)
        .await
        .unwrap();
    assert_eq!(out.session.unwrap().id, "sess-1");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn conversation_keeps_the_session_across_turns() {
    let dir = support::temp_dir();
    let command = session_command(dir.path());
    let mut conversation = AsyncConversation::new(&command).unwrap();

    let first = conversation.send("one").await.unwrap();
    assert_eq!(first.session.unwrap().id, "sess-1");
    assert_eq!(conversation.session_id(), Some("sess-1"));

    let second = conversation.send("two").await.unwrap();
    assert_eq!(second.session.unwrap().id, "sess-1");
    assert_eq!(conversation.session_id(), Some("sess-1"));
    assert!(second.output.text.contains("session=sess-1"));
    assert_eq!(conversation.last_session().unwrap().id, "sess-1");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_can_be_continued_from_a_loaded_record() {
    let dir = support::temp_dir();
    let command = session_command(dir.path());

    let first = AsyncRun::print_session(&command, "one").await.unwrap();
    let session = first.session.expect("first session");

    let second = AsyncRun::print_session_continuing(&command, &session, "two")
        .await
        .unwrap();
    assert_eq!(second.session.unwrap().id, "sess-1");

    let mut conversation = AsyncConversation::from_session(&command, session).unwrap();
    let turn = conversation.send("three").await.unwrap();
    assert_eq!(turn.session.unwrap().id, "sess-1");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_non_zero_exit_can_be_read_without_an_error() {
    let dir = support::temp_dir();
    let command = stub_command(dir.path(), "echo partial >&2\nexit 9");

    let out = AsyncRun::print_allow_failure(&command, "p").await.unwrap();
    assert_eq!(out.code, Some(9));
    assert!(out.stderr.contains("partial"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn conversation_uses_its_custom_session_store_on_the_first_turn() {
    let dir = support::temp_dir();
    let command = session_command(dir.path());
    let calls = Arc::new(AtomicUsize::new(0));
    let store = SessionStore::with_source(
        dir.path().join("data"),
        Arc::new(CountingSessions {
            inner: SessionStore::at(dir.path().join("data")),
            calls: Arc::clone(&calls),
        }),
    );
    let mut conversation = AsyncConversation::with_name(&command, "counted")
        .unwrap()
        .with_session_store(store);

    let first = conversation.send("one").await.unwrap();
    assert!(
        calls.load(Ordering::SeqCst) > 0,
        "the conversation's custom source was not consulted"
    );
    assert_eq!(first.session.unwrap().name, "counted");
}

#[derive(Debug)]
struct CountingSessions {
    inner: SessionStore,
    calls: Arc<AtomicUsize>,
}

impl SessionSource for CountingSessions {
    fn load(&self, id: &str) -> zerostack_client_sdk::error::Result<SessionRecord> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.inner.load(id)
    }

    fn list(&self) -> zerostack_client_sdk::error::Result<Vec<SessionRecord>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.inner.list()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_auto_named_runs_find_their_own_sessions() {
    let dir = support::temp_dir();
    let binary = support::stub_with_version(
        dir.path(),
        "zerostack-auto-concurrent",
        support::CONCURRENT_SESSION_STUB,
    );
    let command = Command::from_binary(&binary)
        .permission(PermissionMode::ReadOnly)
        .data_dir(dir.path().join("data"));

    let (first, second) = tokio::join!(
        AsyncRun::print_session(&command, "first"),
        AsyncRun::print_session(&command, "second")
    );
    let first = first.unwrap();
    let second = second.unwrap();

    assert_ne!(first.session_name, second.session_name);
    let first_session = first.session.expect("first session");
    let second_session = second.session.expect("second session");
    assert_ne!(first_session.id, second_session.id);
    assert!(first_session.messages[0].content.contains("first"));
    assert!(second_session.messages[0].content.contains("second"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_same_name_sessions_are_serialized() {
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

    let started = Instant::now();
    let (first, second) = tokio::join!(
        AsyncRun::print_session_with_options(&command, "first", &options),
        AsyncRun::print_session_with_options(&command, "second", &options)
    );
    let elapsed = started.elapsed();

    assert!(
        elapsed >= Duration::from_millis(300),
        "same-name runs were not serialized: {elapsed:?}"
    );
    let first = first.unwrap();
    let second = second.unwrap();
    let first_session = first.session.expect("first session");
    let second_session = second.session.expect("second session");
    assert_ne!(first_session.id, second_session.id);
    assert!(first_session.messages[0].content.contains("first"));
    assert!(second_session.messages[0].content.contains("second"));
}
