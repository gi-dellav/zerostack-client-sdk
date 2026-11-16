//! Async, read-only access to zerostack session files.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::sessions::{SessionRecord, SessionStore};
use crate::sessions::{parse_session, parse_session_lossy};
use crate::command::Command;
use crate::error::{Error, Result};

/// Async handle on a zerostack `sessions` directory.
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct AsyncSessionStore {
    store: SessionStore,
}

impl AsyncSessionStore {
    /// Resolve the directory zerostack itself would use.
    pub fn discover() -> Self {
        Self {
            store: SessionStore::discover(),
        }
    }

    /// Resolve the directory from a child [`Command`]'s environment.
    pub fn for_command(command: &Command) -> Self {
        Self {
            store: SessionStore::for_command(command),
        }
    }

    /// Use `<data_dir>/sessions` explicitly.
    pub fn at(data_dir: impl Into<PathBuf>) -> Self {
        Self {
            store: SessionStore::at(data_dir),
        }
    }

    /// Use a `sessions` directory verbatim.
    pub fn from_sessions_dir(dir: impl Into<PathBuf>) -> Self {
        Self {
            store: SessionStore::from_sessions_dir(dir),
        }
    }

    /// Wrap an existing [`SessionStore`], including a custom source.
    pub fn from_store(store: SessionStore) -> Self {
        Self { store }
    }

    /// The wrapped synchronous store.
    pub fn store(&self) -> &SessionStore {
        &self.store
    }

    /// The directory scanned.
    pub fn dir(&self) -> &Path {
        self.store.dir()
    }

    async fn blocking<T, F>(&self, function: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(SessionStore) -> Result<T> + Send + 'static,
    {
        let store = self.store.clone();
        tokio::task::spawn_blocking(move || function(store))
            .await
            .map_err(|error| Error::Protocol(format!("session task failed: {error}")))?
    }

    async fn session_files(&self) -> Result<Vec<(SystemTime, PathBuf)>> {
        let mut entries = match tokio::fs::read_dir(self.dir()).await {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(Error::Io(e)),
        };
        let mut files = Vec::new();
        while let Some(entry) = entries.next_entry().await? {
            let path = entry.path();
            if path
                .extension()
                .is_some_and(|extension| extension == "json")
            {
                let mtime = entry
                    .metadata()
                    .await
                    .and_then(|metadata| metadata.modified())
                    .unwrap_or(SystemTime::UNIX_EPOCH);
                files.push((mtime, path));
            }
        }
        Ok(files)
    }

    async fn read_skipping_bad(&self, path: &Path) -> Option<SessionRecord> {
        let json = match tokio::fs::read_to_string(path).await {
            Ok(json) => json,
            Err(e) => {
                log::warn!("skipping {}: {e}", path.display());
                return None;
            }
        };
        parse_session_lossy(path, &json)
    }

    /// Load one session by exact id.
    pub async fn load(&self, id: &str) -> Result<SessionRecord> {
        let path = self.store.session_path(id)?;
        if self.store.has_custom_source() {
            let id = id.to_string();
            return self.blocking(move |store| store.load(&id)).await;
        }
        let json = tokio::fs::read_to_string(&path).await?;
        parse_session(&path, &json)
    }

    /// Load by exact id, or resolve an id prefix/name.
    pub async fn load_matching(&self, id_or_name: &str) -> Result<Option<SessionRecord>> {
        self.resolve(id_or_name).await
    }

    /// The most recently modified readable session.
    pub async fn latest(&self) -> Result<Option<SessionRecord>> {
        if self.store.has_custom_source() {
            return self.blocking(|store| store.latest()).await;
        }
        let mut files = self.session_files().await?;
        files.sort_by_key(|(mtime, _)| std::cmp::Reverse(*mtime));
        let Some((_, path)) = files.into_iter().next() else {
            return Ok(None);
        };
        Ok(self.read_skipping_bad(&path).await)
    }

    /// Sessions ordered newest first by file mtime.
    pub async fn list_recent(&self, limit: usize) -> Result<Vec<SessionRecord>> {
        if self.store.has_custom_source() {
            return self.blocking(move |store| store.list_recent(limit)).await;
        }
        let mut files = self.session_files().await?;
        files.sort_by_key(|(mtime, _)| std::cmp::Reverse(*mtime));
        let mut sessions = Vec::new();
        for (_, path) in files {
            if sessions.len() >= limit {
                break;
            }
            if let Some(session) = self.read_skipping_bad(&path).await {
                sessions.push(session);
            }
        }
        Ok(sessions)
    }

    /// Sessions whose id starts with `prefix`, or whose name contains it
    /// (case-insensitive).
    pub async fn find_by_prefix(&self, prefix: &str) -> Result<Vec<SessionRecord>> {
        if self.store.has_custom_source() {
            let prefix = prefix.to_string();
            return self
                .blocking(move |store| store.find_by_prefix(&prefix))
                .await;
        }
        let needle = prefix.to_lowercase();
        let mut found = Vec::new();
        for (_, path) in self.session_files().await? {
            let id_matches = path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .is_some_and(|stem| stem.starts_with(prefix));
            let Some(session) = self.read_skipping_bad(&path).await else {
                continue;
            };
            if id_matches || session.name.to_lowercase().contains(&needle) {
                found.push(session);
            }
        }
        found.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
        found.dedup_by(|a, b| a.id == b.id);
        Ok(found)
    }

    /// Resolve exactly one session by id prefix or name.
    pub async fn resolve(&self, id_or_name: &str) -> Result<Option<SessionRecord>> {
        let mut found = self.find_by_prefix(id_or_name).await?;
        match found.len() {
            0 => Ok(None),
            1 => Ok(found.pop()),
            _ => {
                let ids: Vec<_> = found.iter().map(|session| session.id.as_str()).collect();
                Err(Error::InvalidArgs(format!(
                    "session {id_or_name:?} is ambiguous: matches {}",
                    ids.join(", ")
                )))
            }
        }
    }

    /// Every session whose `name` matches exactly, ignoring case, newest first.
    pub async fn find_all_by_name(&self, name: &str) -> Result<Vec<SessionRecord>> {
        if self.store.has_custom_source() {
            let name = name.to_string();
            return self
                .blocking(move |store| store.find_all_by_name(&name))
                .await;
        }
        let needle = name.to_lowercase();
        let mut matches = Vec::new();
        for (_, path) in self.session_files().await? {
            let Some(session) = self.read_skipping_bad(&path).await else {
                continue;
            };
            if session.name.to_lowercase() == needle {
                matches.push(session);
            }
        }
        matches.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
        Ok(matches)
    }

    /// Session whose `name` matches exactly, ignoring case.
    pub async fn find_by_name(&self, name: &str) -> Result<Option<SessionRecord>> {
        Ok(self.find_all_by_name(name).await?.into_iter().next())
    }

    /// Wait up to `timeout` for a session with this exact name to appear.
    pub async fn wait_for_name(
        &self,
        name: &str,
        timeout: Duration,
    ) -> Result<Option<SessionRecord>> {
        self.wait_for_name_excluding(name, &[], timeout).await
    }

    /// Wait up to `timeout` for a session with this exact name whose id is not
    /// in `exclude`.
    pub async fn wait_for_name_excluding(
        &self,
        name: &str,
        exclude: &[String],
        timeout: Duration,
    ) -> Result<Option<SessionRecord>> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if let Some(session) = self
                .find_all_by_name(name)
                .await?
                .into_iter()
                .find(|session| !exclude.iter().any(|id| id == &session.id))
            {
                return Ok(Some(session));
            }
            if tokio::time::Instant::now() >= deadline {
                return Ok(None);
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    /// Wait up to `timeout` for a session with this exact id to appear.
    ///
    /// A missing or not-yet-readable file is retried, so a partial write is
    /// tolerated. An invalid id is reported immediately. A file that never
    /// becomes readable before the timeout returns `Ok(None)` with a warning.
    pub async fn wait_for_id(&self, id: &str, timeout: Duration) -> Result<Option<SessionRecord>> {
        let deadline = tokio::time::Instant::now() + timeout;
        let mut last_protocol_error = None;
        loop {
            match self.load(id).await {
                Ok(session) => return Ok(Some(session)),
                Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(Error::Protocol(error)) => last_protocol_error = Some(error),
                Err(e) => return Err(e),
            }
            if tokio::time::Instant::now() >= deadline {
                if let Some(error) = last_protocol_error {
                    log::warn!("session {id} did not become readable before the timeout: {error}");
                }
                return Ok(None);
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    /// Every readable session, newest first.
    pub async fn list(&self) -> Result<Vec<SessionRecord>> {
        if self.store.has_custom_source() {
            return self.blocking(|store| store.list()).await;
        }
        let mut sessions = Vec::new();
        for (_, path) in self.session_files().await? {
            if let Some(session) = self.read_skipping_bad(&path).await {
                sessions.push(session);
            }
        }
        sessions.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
        Ok(sessions)
    }

    pub(crate) async fn newest_session_id(&self) -> Result<Option<String>> {
        Ok(self.latest().await?.map(|session| session.id))
    }
}
