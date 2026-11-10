//! Multi-turn conversations backed by session files.

mod support;

use zerostack_client_sdk::{Command, Conversation, PermissionMode};

const CONVERSATION_STUB: &str = r#"name=""
session=""
prompt=""
prev=""
for arg in "$@"; do
  case "$prev" in
    --name) name="$arg"; prev=""; continue;;
    --session) session="$arg"; prev=""; continue;;
  esac
  case "$arg" in
    --name|--session) prev="$arg";;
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
    let binary = support::stub(dir, "zerostack-conversation", CONVERSATION_STUB);
    Command::new(&binary)
        .permission(PermissionMode::ReadOnly)
        .data_dir(dir.join("data"))
}

#[test]
fn first_turn_names_the_session_and_later_turns_resume_it() {
    let dir = support::temp_dir();
    let cmd = command(dir.path());
    let mut conversation = Conversation::with_name(&cmd, "conv-test");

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
    let mut conversation = Conversation::with_name(&cmd, "resume-me");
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
        matches!(err, zerostack_client_sdk::Error::InvalidArgs(_)),
        "{err}"
    );
}
