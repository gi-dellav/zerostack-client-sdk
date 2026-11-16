//! Reading zerostack session files.

mod support;

use std::time::{Duration, Instant};

use zerostack_client_sdk::Command;
use zerostack_client_sdk::error::Error;
use zerostack_client_sdk::sessions::SessionStore;

const SESSION_A: &str = r#"{
  "id": "aaaaaaaa-1111",
  "name": "alpha",
  "messages": [
    {"role": "user", "content": "hello", "estimated_tokens": 2, "tool": null},
    {"role": "assistant", "content": "hi", "estimated_tokens": 1, "tool": null}
  ],
  "compactions": [],
  "created_at": "2026-01-01T00:00:00+00:00",
  "updated_at": "2026-01-01T00:10:00+00:00",
  "total_input_tokens": 10,
  "total_output_tokens": 5,
  "total_cost": 0.25,
  "model": "deepseek/deepseek-v4-pro",
  "provider": "openrouter",
  "working_dir": "/tmp/a",
  "brand_new_field": {"future": true}
}"#;

const SESSION_B: &str = r#"{
  "id": "bbbbbbbb-2222",
  "name": "beta",
  "messages": [],
  "created_at": "2026-01-02T00:00:00+00:00",
  "updated_at": "2026-01-02T00:10:00+00:00",
  "model": "m",
  "provider": "p",
  "working_dir": "/tmp/b"
}"#;

fn store() -> (tempfile::TempDir, SessionStore) {
    let dir = support::temp_dir();
    let data = dir.path().join("data");
    support::write(data.join("sessions/aaaaaaaa-1111.json"), SESSION_A);
    support::write(data.join("sessions/bbbbbbbb-2222.json"), SESSION_B);
    support::write(data.join("sessions/broken.json"), "{ not json");
    support::write(data.join("sessions/notes.txt"), "ignored");
    let store = SessionStore::at(&data);
    (dir, store)
}

#[test]
fn discover_uses_the_data_dir_layout() {
    let store = SessionStore::discover();
    assert!(
        store.dir().ends_with("sessions"),
        "{}",
        store.dir().display()
    );
}

#[test]
fn listing_skips_corrupt_files() {
    let (_dir, store) = store();
    let all = store.list().unwrap();
    assert_eq!(all.len(), 2, "corrupt and non-json entries are skipped");
    let names: Vec<_> = all.iter().map(|s| s.name.as_str()).collect();
    assert!(names.contains(&"alpha"));
    assert!(names.contains(&"beta"));
    // Newest first.
    assert_eq!(all[0].name, "beta");
}

#[test]
fn unknown_fields_are_preserved() {
    let (_dir, store) = store();
    let alpha = store.load("aaaaaaaa-1111").unwrap();
    assert_eq!(alpha.name, "alpha");
    assert_eq!(alpha.total_input_tokens, 10);
    assert_eq!(alpha.total_cost, 0.25);
    assert_eq!(alpha.messages.len(), 2);
    assert!(alpha.extra.contains_key("brand_new_field"));
    assert_eq!(alpha.last_message().unwrap().content, "hi");
}

#[test]
fn prefix_and_name_lookup() {
    let (_dir, store) = store();
    let by_prefix = store.find_by_prefix("aaaaaaaa").unwrap();
    assert_eq!(by_prefix.len(), 1);
    assert_eq!(by_prefix[0].id, "aaaaaaaa-1111");

    // Falls back to name matching, like `--session`.
    let by_name = store.find_by_prefix("bet").unwrap();
    assert_eq!(by_name.len(), 1);
    assert_eq!(by_name[0].id, "bbbbbbbb-2222");

    let exact = store
        .find_by_name("ALPHA")
        .unwrap()
        .expect("case-insensitive");
    assert_eq!(exact.id, "aaaaaaaa-1111");
    assert!(store.find_by_name("nope").unwrap().is_none());
}

#[test]
fn list_recent_is_ordered_by_mtime_and_limited() {
    let (_dir, store) = store();
    let recent = store.list_recent(1).unwrap();
    assert_eq!(recent.len(), 1);
}

#[test]
fn loading_a_missing_or_corrupt_session_is_an_error() {
    let (_dir, store) = store();
    assert!(store.load("missing").is_err());
    assert!(matches!(
        store.load("broken"),
        Err(zerostack_client_sdk::error::Error::Protocol(_))
    ));
}

#[test]
fn an_empty_store_is_not_an_error() {
    let dir = support::temp_dir();
    let store = SessionStore::from_sessions_dir(dir.path().join("nowhere"));
    assert!(store.list().unwrap().is_empty());
    assert!(store.list_recent(5).unwrap().is_empty());
    assert!(store.find_by_prefix("x").unwrap().is_empty());
}

const TYPED_SESSION: &str = r#"{
  "id": "cccccccc-3333",
  "name": "typed",
  "messages": [
    {"role": "tool_call", "content": "read x", "tool": {"id": 7, "name": "read", "args": {"path": "x"}}},
    {"role": "tool_result", "content": "contents", "tool": {"call_id": 7, "name": "read", "truncated": true, "full_output_path": "/tmp/out"}},
    {"role": "subagent_tool_call", "content": "grep", "tool": {"parent_call_id": 7, "name": "grep", "args": {"pattern": "x"}}},
    {"role": "future_role", "content": "?"}
  ],
  "compactions": [{"summary": "s", "first_kept_index": 2, "summarized_count": 2, "token_savings": 40, "created_at": "now"}],
  "total_input_tokens": 10,
  "total_output_tokens": 5,
  "total_cached_input_tokens": 3,
  "total_cache_creation_input_tokens": 2,
  "total_cost": 0.5,
  "context_window": 128000,
  "permission_allowlist": [{"tool": "bash", "pattern": "ls *"}],
  "prompt": {"name": "default", "source": "user_file"},
  "brand_new_field": true
}"#;

#[test]
fn typed_fields_tools_and_prompts_are_exposed() {
    let dir = support::temp_dir();
    let data = dir.path().join("data");
    support::write(data.join("sessions/cccccccc-3333.json"), TYPED_SESSION);
    let store = SessionStore::at(&data);
    let session = store.load("cccccccc-3333").unwrap();

    assert_eq!(session.total_tokens(), 15);
    assert_eq!(session.total_cached_input_tokens, 3);
    assert_eq!(session.context_window, 128000);
    assert_eq!(session.permission_allowlist[0].tool, "bash");
    assert_eq!(session.prompt.as_ref().unwrap().name, "default");
    assert_eq!(
        session.prompt.as_ref().unwrap().source,
        zerostack_client_sdk::sessions::PromptSource::UserFile
    );
    assert_eq!(session.compactions[0].token_savings, 40);
    assert!(session.extra.contains_key("brand_new_field"));

    let calls: Vec<_> = session.tool_calls().collect();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].name(), Some("read"));
    assert_eq!(calls[0].args().unwrap()["path"], "x");
    assert!(session.tool_results().next().unwrap().is_result());
    assert_eq!(session.subagent_calls().count(), 1);
    assert_eq!(session.messages[3].role, "future_role");
}

#[test]
fn for_command_uses_the_childs_data_dir() {
    let dir = support::temp_dir();
    let data = dir.path().join("child-data");
    let command = Command::from_program("/bin/true").data_dir(&data);

    let store = SessionStore::for_command(&command);
    assert_eq!(store.dir(), data.join("sessions"));
}

#[test]
fn for_command_resolves_a_relative_data_dir_against_the_child_cwd() {
    let dir = support::temp_dir();
    let work = dir.path().join("work");
    let command = Command::from_program("/bin/true")
        .cwd(&work)
        .data_dir("data");

    assert_eq!(
        SessionStore::for_command(&command).dir(),
        work.join("data/sessions")
    );
}

#[cfg(unix)]
#[test]
fn for_command_matches_the_childs_empty_data_dir_and_relative_xdg() {
    let dir = support::temp_dir();
    let work = dir.path().join("work");
    let home = dir.path().join("home");

    let empty = Command::from_program("/bin/true")
        .env_clear()
        .home(&home)
        .cwd(&work)
        .env("ZS_DATA_DIR", "");
    assert_eq!(
        SessionStore::for_command(&empty).dir(),
        work.join("sessions"),
        "an empty ZS_DATA_DIR means the child's cwd"
    );

    #[cfg(target_os = "macos")]
    let home_data = home.join("Library/Application Support/zerostack/sessions");
    #[cfg(not(target_os = "macos"))]
    let home_data = home.join(".local/share/zerostack/sessions");

    // `dirs` ignores a relative XDG_DATA_HOME, so the child falls back to HOME.
    let relative_xdg = Command::from_program("/bin/true")
        .env_clear()
        .home(&home)
        .env("XDG_DATA_HOME", "relative-data");
    assert_eq!(SessionStore::for_command(&relative_xdg).dir(), home_data);

    // A relative HOME is resolved against the child's cwd too.
    let relative_home = Command::from_program("/bin/true")
        .env_clear()
        .cwd(&work)
        .home("home");
    #[cfg(target_os = "macos")]
    let work_home_data = work.join("home/Library/Application Support/zerostack/sessions");
    #[cfg(not(target_os = "macos"))]
    let work_home_data = work.join("home/.local/share/zerostack/sessions");
    assert_eq!(
        SessionStore::for_command(&relative_home).dir(),
        work_home_data
    );
}

#[cfg(unix)]
#[test]
fn for_command_follows_the_child_home_and_expands_home_forms() {
    let dir = support::temp_dir();
    let home = dir.path().join("home");

    #[cfg(target_os = "macos")]
    let expected = home.join("Library/Application Support/zerostack/sessions");
    #[cfg(not(target_os = "macos"))]
    let expected = home.join(".local/share/zerostack/sessions");

    let command = Command::from_program("/bin/true").env_clear().home(&home);
    assert_eq!(SessionStore::for_command(&command).dir(), expected);

    let dollar_home = Command::from_program("/bin/true")
        .home(&home)
        .data_dir("$HOME/session-data");
    assert_eq!(
        SessionStore::for_command(&dollar_home).dir(),
        home.join("session-data/sessions")
    );

    let other_user = Command::from_program("/bin/true")
        .home(&home)
        .data_dir("~other/session-data");
    assert_eq!(
        SessionStore::for_command(&other_user).dir(),
        std::path::Path::new("~other/session-data/sessions")
    );

    let xdg = dir.path().join("xdg");
    let with_xdg = Command::from_program("/bin/true")
        .home(&home)
        .env("XDG_DATA_HOME", &xdg);
    assert_eq!(
        SessionStore::for_command(&with_xdg).dir(),
        xdg.join("zerostack/sessions")
    );
}

#[test]
fn wait_for_name_polls_until_the_file_appears() {
    let dir = support::temp_dir();
    let sessions = dir.path().join("sessions");
    let store = SessionStore::from_sessions_dir(&sessions);
    let writer_sessions = sessions.clone();
    let writer = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(75));
        support::write(
            writer_sessions.join("dddddddd-4444.json"),
            r#"{"id": "dddddddd-4444", "name": "appears-later"}"#,
        );
    });

    let found = store
        .wait_for_name("appears-later", Duration::from_secs(2))
        .unwrap()
        .expect("file appears before the timeout");
    writer.join().unwrap();
    assert_eq!(found.id, "dddddddd-4444");
    assert!(
        store
            .wait_for_name("never", Duration::from_millis(50))
            .unwrap()
            .is_none()
    );
}

#[test]
fn resolve_rejects_ambiguous_prefixes() {
    let dir = support::temp_dir();
    let data = dir.path().join("data");
    support::write(
        data.join("sessions/aaaa.json"),
        r#"{"id": "aaaa", "name": "duplicate-one"}"#,
    );
    support::write(
        data.join("sessions/bbbb.json"),
        r#"{"id": "bbbb", "name": "duplicate-two"}"#,
    );
    let store = SessionStore::at(&data);

    let err = store.resolve("duplicate").unwrap_err();
    assert!(matches!(err, Error::InvalidArgs(_)), "{err}");
    assert_eq!(store.resolve("aaaa").unwrap().unwrap().id, "aaaa");
}

#[test]
fn prefix_lookup_unions_id_and_name_matches() {
    let dir = support::temp_dir();
    let data = dir.path().join("data");
    support::write(
        data.join("sessions/aaaa.json"),
        r#"{"id": "aaaa", "name": "unrelated"}"#,
    );
    support::write(
        data.join("sessions/bbbb.json"),
        r#"{"id": "bbbb", "name": "x-aaaa-y"}"#,
    );
    let store = SessionStore::at(&data);

    // zerostack matches either the file-stem prefix or a name containing the
    // needle, so both sessions must be returned and `--session aaaa` is
    // ambiguous in the real CLI too.
    let ids: Vec<_> = store
        .find_by_prefix("aaaa")
        .unwrap()
        .into_iter()
        .map(|session| session.id)
        .collect();
    assert!(ids.contains(&"aaaa".to_string()), "{ids:?}");
    assert!(ids.contains(&"bbbb".to_string()), "{ids:?}");
    assert!(matches!(store.resolve("aaaa"), Err(Error::InvalidArgs(_))));
}

#[test]
fn session_ids_cannot_escape_the_store() {
    let (_dir, store) = store();

    for id in ["../escape", "/etc/passwd", "a/b", "..", "."] {
        let err = store.load(id).unwrap_err();
        assert!(
            matches!(err, Error::InvalidArgs(_)),
            "{id:?} was not rejected: {err}"
        );
    }

    let started = Instant::now();
    let err = store
        .wait_for_id("../escape", Duration::from_secs(1))
        .unwrap_err();
    assert!(matches!(err, Error::InvalidArgs(_)), "{err}");
    assert!(
        started.elapsed() < Duration::from_millis(500),
        "invalid ids must fail immediately"
    );
}

#[derive(Debug)]
struct AcceptAnyId;

impl zerostack_client_sdk::sessions::SessionSource for AcceptAnyId {
    fn load(
        &self,
        id: &str,
    ) -> zerostack_client_sdk::error::Result<zerostack_client_sdk::sessions::SessionRecord> {
        let mut record = zerostack_client_sdk::sessions::SessionRecord::default();
        record.id = id.to_string();
        Ok(record)
    }

    fn list(
        &self,
    ) -> zerostack_client_sdk::error::Result<Vec<zerostack_client_sdk::sessions::SessionRecord>>
    {
        Ok(Vec::new())
    }
}

#[test]
fn custom_sources_also_reject_unsafe_session_ids() {
    let dir = support::temp_dir();
    let store =
        SessionStore::with_source(dir.path().join("data"), std::sync::Arc::new(AcceptAnyId));
    assert_eq!(store.load("safe-id").unwrap().id, "safe-id");
    for id in ["../escape", "/etc/passwd", "a/b", "..", "."] {
        let err = store.load(id).unwrap_err();
        assert!(
            matches!(err, Error::InvalidArgs(_)),
            "{id:?} was not rejected: {err}"
        );
    }

    let err = store
        .wait_for_id("../escape", Duration::from_secs(1))
        .unwrap_err();
    assert!(matches!(err, Error::InvalidArgs(_)), "{err}");
}

#[test]
fn wait_for_name_excluding_ignores_older_matches() {
    let dir = support::temp_dir();
    let data = dir.path().join("data");
    support::write(
        data.join("sessions/old.json"),
        r#"{"id": "old", "name": "reused", "updated_at": "2026-01-01T00:00:00+00:00"}"#,
    );
    let store = SessionStore::at(&data);

    let existing = store.find_all_by_name("reused").unwrap();
    assert_eq!(existing.len(), 1);

    let started = Instant::now();
    let found = store
        .wait_for_name_excluding(
            "reused",
            &[existing[0].id.clone()],
            Duration::from_millis(100),
        )
        .unwrap();
    assert!(found.is_none(), "{found:?}");
    assert!(started.elapsed() >= Duration::from_millis(90));
}

#[test]
fn wait_for_id_retries_a_partial_write() {
    let dir = support::temp_dir();
    let sessions = dir.path().join("sessions");
    let store = SessionStore::from_sessions_dir(&sessions);
    let path = sessions.join("partial.json");
    support::write(&path, r#"{"id":"partial","name":"#);

    let writer_path = path.clone();
    let writer = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(75));
        support::write(&writer_path, r#"{"id":"partial","name":"completed"}"#);
    });

    let found = store
        .wait_for_id("partial", Duration::from_secs(2))
        .unwrap()
        .expect("the completed session is found");
    writer.join().unwrap();
    assert_eq!(found.name, "completed");
}

#[test]
fn wait_for_name_retries_a_partial_write() {
    let dir = support::temp_dir();
    let sessions = dir.path().join("sessions");
    let store = SessionStore::from_sessions_dir(&sessions);
    let path = sessions.join("partial-name.json");
    support::write(&path, r#"{"id":"partial-name","name":"#);

    let writer_path = path.clone();
    let writer = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(75));
        support::write(
            &writer_path,
            r#"{"id":"partial-name","name":"appears-after-partial"}"#,
        );
    });

    let found = store
        .wait_for_name("appears-after-partial", Duration::from_secs(2))
        .unwrap()
        .expect("the completed session is found");
    writer.join().unwrap();
    assert_eq!(found.id, "partial-name");
}

#[test]
fn wait_for_id_returns_none_for_a_permanently_unreadable_file() {
    let dir = support::temp_dir();
    let sessions = dir.path().join("sessions");
    let store = SessionStore::from_sessions_dir(&sessions);
    support::write(sessions.join("broken.json"), "{ not json");

    let found = store
        .wait_for_id("broken", Duration::from_millis(75))
        .unwrap();
    assert!(found.is_none());
}

#[test]
fn wait_for_id_polls_until_the_file_appears() {
    let dir = support::temp_dir();
    let sessions = dir.path().join("sessions");
    let store = SessionStore::from_sessions_dir(&sessions);
    let writer_sessions = sessions.clone();
    let writer = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(75));
        support::write(
            writer_sessions.join("eeeeeeee-5555.json"),
            r#"{"id": "eeeeeeee-5555", "name": "late-id"}"#,
        );
    });

    let found = store
        .wait_for_id("eeeeeeee-5555", Duration::from_secs(2))
        .unwrap()
        .expect("file appears before the timeout");
    writer.join().unwrap();
    assert_eq!(found.name, "late-id");
    assert!(
        store
            .wait_for_id("ffffffff-6666", Duration::from_millis(50))
            .unwrap()
            .is_none()
    );
}
