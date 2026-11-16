//! Multi-turn conversations backed by session files.

mod support;

use std::time::Duration;

use zerostack_client_sdk::Command;
use zerostack_client_sdk::PermissionMode;
use zerostack_client_sdk::conversation::Conversation;
use zerostack_client_sdk::run::RunOptions;

const CONVERSATION_STUB: &str = r#"name=""
session=""
prompt=""
for arg in "$@"; do
  case "$arg" in
    --name=*) name="${arg#--name=}";;
    --session=*) session="${arg#--session=}";;
    -*) ;;
    *) prompt="$arg";;
  esac
done
id="${session:-sess-1}"
mkdir -p "$ZS_DATA_DIR/sessions"
cat > "$ZS_DATA_DIR/sessions/$id.json" <<SESSION_EOF
{"id":"$id","name":"$name","messages":[{"role":"user","content":"$prompt"}]}
SESSION_EOF
echo "session=${session:-none} name=$name prompt=$prompt""#;

fn command(dir: &std::path::Path) -> Command {
    let binary = support::stub_with_version(dir, "zerostack-conversation", CONVERSATION_STUB);
    Command::from_binary(&binary)
        .permission(PermissionMode::ReadOnly)
        .data_dir(dir.join("data"))
}

#[test]
fn first_turn_names_the_session_and_later_turns_resume_it() {
    let dir = support::temp_dir();
    let cmd = command(dir.path());
    let mut conversation = Conversation::with_name(&cmd, "conv-test").unwrap();

    let first = conversation.send("one").unwrap();
    assert_eq!(conversation.session_id(), Some("sess-1"));
    assert_eq!(first.session.as_ref().unwrap().id, "sess-1");
    assert_eq!(first.session.as_ref().unwrap().name, "conv-test");
    assert!(first.output.text.contains("session=none"));
    assert!(first.output.text.contains("prompt=one"));

    let second = conversation.send("two").unwrap();
    assert_eq!(conversation.session_id(), Some("sess-1"));
    assert_eq!(second.session_name.as_deref(), Some("conv-test"));
    assert!(
        second.output.text.contains("session=sess-1"),
        "{}",
        second.output.text
    );
    assert!(second.output.text.contains("prompt=two"));
    assert_eq!(
        conversation.last_session().unwrap().messages[0].content,
        "two"
    );
}

#[test]
fn resume_finds_an_existing_session_by_name_or_id() {
    let dir = support::temp_dir();
    let cmd = command(dir.path());
    let mut conversation = Conversation::with_name(&cmd, "resume-me").unwrap();
    conversation.send("first").unwrap();

    let mut resumed = Conversation::resume(&cmd, "resume-me").unwrap();
    assert_eq!(resumed.session_id(), Some("sess-1"));
    assert_eq!(resumed.name(), "resume-me");
    let out = resumed.send("second").unwrap();
    assert!(
        out.output.text.contains("session=sess-1"),
        "{}",
        out.output.text
    );

    let by_id = Conversation::resume(&cmd, "sess-1").unwrap();
    assert_eq!(by_id.session_id(), Some("sess-1"));
}

#[test]
fn resuming_an_unknown_session_is_an_error() {
    let dir = support::temp_dir();
    let cmd = command(dir.path());
    let err = Conversation::resume(&cmd, "missing").unwrap_err();
    assert!(
        matches!(err, zerostack_client_sdk::error::Error::InvalidArgs(_)),
        "{err}"
    );
}

#[test]
fn conversations_reject_ephemeral_commands() {
    let dir = support::temp_dir();
    let cmd = command(dir.path()).no_session();

    for err in [
        Conversation::new(&cmd).unwrap_err(),
        Conversation::with_name(&cmd, "x").unwrap_err(),
        Conversation::resume(&cmd, "missing").unwrap_err(),
    ] {
        assert!(
            matches!(err, zerostack_client_sdk::error::Error::InvalidArgs(_)),
            "{err}"
        );
    }
}

const RESUME_STUB: &str = r#"session=""
prompt=""
for arg in "$@"; do
  case "$arg" in
    --session=*) session="${arg#--session=}";;
    -*) ;;
    *) prompt="$arg";;
  esac
done
# Like zerostack, `--name` does not rename a session resumed with --session.
id="${session:-new-session}"
if [ ! -f "$ZS_DATA_DIR/sessions/$id.json" ]; then
  mkdir -p "$ZS_DATA_DIR/sessions"
  printf '{"id":"%s","name":"","messages":[]}' "$id" > "$ZS_DATA_DIR/sessions/$id.json"
fi
echo "session=${session:-none} prompt=$prompt""#;

#[test]
fn resuming_an_unnamed_session_correlates_by_id() {
    let dir = support::temp_dir();
    let data = dir.path().join("data");
    support::write(
        data.join("sessions/unnamed-1.json"),
        r#"{"id":"unnamed-1","name":"","messages":[{"role":"user","content":"old"}]}"#,
    );
    let binary = support::stub_with_version(dir.path(), "zerostack-resume-unnamed", RESUME_STUB);
    let cmd = Command::from_binary(&binary)
        .permission(PermissionMode::ReadOnly)
        .data_dir(&data);

    let mut conversation = Conversation::resume(&cmd, "unnamed-1").unwrap();
    // A name lookup could never succeed here: zerostack keeps the original
    // (empty) name on resume, so the record must be found by id instead.
    conversation = conversation
        .with_options(RunOptions::default().session_timeout(Duration::from_millis(200)));
    let out = conversation.send("next").unwrap();

    assert!(out.output.text.contains("session=unnamed-1"));
    let session = out.session.expect("resumed session record");
    assert_eq!(session.id, "unnamed-1");
    assert_eq!(conversation.session_id(), Some("unnamed-1"));
    assert_eq!(
        conversation.last_session().unwrap().id,
        "unnamed-1",
        "the resumed turn must update last_session"
    );
}
