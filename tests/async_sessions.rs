#![cfg(feature = "async")]

//! Async session lookup and binary probing.

mod support;

use std::time::Duration;

use zerostack_client_sdk::Command;
use zerostack_client_sdk::asynchronous::AsyncSessionStore;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_store_lists_and_finds_records() {
    let dir = support::temp_dir();
    let data = dir.path().join("data");
    support::write(
        data.join("sessions/a.json"),
        r#"{"id":"a","name":"Alpha","updated_at":"2026-01-01T00:00:00+00:00"}"#,
    );
    support::write(
        data.join("sessions/b.json"),
        r#"{"id":"b","name":"Beta","updated_at":"2026-02-01T00:00:00+00:00"}"#,
    );
    let store = AsyncSessionStore::at(&data);

    let all = store.list().await.unwrap();
    assert_eq!(all.len(), 2);
    assert_eq!(all[0].id, "b");
    assert_eq!(store.load("a").await.unwrap().name, "Alpha");
    assert_eq!(store.find_by_name("beta").await.unwrap().unwrap().id, "b");
    assert_eq!(store.resolve("Alp").await.unwrap().unwrap().id, "a");
    assert_eq!(store.find_by_prefix("Alp").await.unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wait_for_name_observes_a_late_file() {
    let dir = support::temp_dir();
    let data = dir.path().join("data");
    let path = data.join("sessions/late.json");
    let store = AsyncSessionStore::at(&data);

    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        support::write(
            path,
            r#"{"id":"late","name":"late-session","updated_at":"2026-01-01T00:00:00+00:00"}"#,
        );
    });

    let session = store
        .wait_for_name("late-session", Duration::from_secs(2))
        .await
        .unwrap()
        .expect("late session");
    assert_eq!(session.id, "late");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wait_for_id_retries_a_partial_write() {
    let dir = support::temp_dir();
    let data = dir.path().join("data");
    let path = data.join("sessions/partial.json");
    let store = AsyncSessionStore::at(&data);
    support::write(&path, r#"{"id":"partial","name":"#);

    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(75)).await;
        support::write(&path, r#"{"id":"partial","name":"completed"}"#);
    });

    let session = store
        .wait_for_id("partial", Duration::from_secs(2))
        .await
        .unwrap()
        .expect("completed session");
    assert_eq!(session.name, "completed");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wait_for_id_returns_none_for_a_permanently_unreadable_file() {
    let dir = support::temp_dir();
    let data = dir.path().join("data");
    support::write(data.join("sessions/broken.json"), "{ not json");
    let store = AsyncSessionStore::at(&data);

    let found = store
        .wait_for_id("broken", Duration::from_millis(75))
        .await
        .unwrap();
    assert!(found.is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn binary_capabilities_can_be_probed_asynchronously() {
    let dir = support::temp_dir();
    let binary = support::stub_with_version(dir.path(), "zerostack-probe", "echo hi");

    let caps = binary.capabilities_async().await.unwrap();
    assert!(caps.has("--print"));
    assert_eq!(binary.version_async().await.unwrap(), "1.8.0+stub");

    let command = Command::from_binary(&binary).print().message("go");
    command.check_binary_async().await.unwrap();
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn async_custom_sources_also_reject_unsafe_session_ids() {
    let dir = support::temp_dir();
    let store =
        AsyncSessionStore::from_store(zerostack_client_sdk::sessions::SessionStore::with_source(
            dir.path().join("data"),
            std::sync::Arc::new(AcceptAnyId),
        ));
    assert_eq!(store.load("safe-id").await.unwrap().id, "safe-id");
    for id in ["../escape", "/etc/passwd", "a/b", "..", "."] {
        let err = store.load(id).await.unwrap_err();
        assert!(
            matches!(err, zerostack_client_sdk::error::Error::InvalidArgs(_)),
            "{id:?} was not rejected: {err}"
        );
    }

    let err = store
        .wait_for_id("../escape", Duration::from_secs(1))
        .await
        .unwrap_err();
    assert!(
        matches!(err, zerostack_client_sdk::error::Error::InvalidArgs(_)),
        "{err}"
    );
}
