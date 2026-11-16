//! Async multi-turn conversations across separate headless runs.

use super::{AsyncRun, AsyncSessionStore};
use crate::command::Command;
use crate::error::{Error, Result};
use crate::instance::InstanceId;
use crate::run::{RunOptions, SessionOutput};
use crate::sessions::SessionRecord;

/// A stateful async conversation backed by zerostack sessions.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub struct AsyncConversation {
    command: Command,
    name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    session_id: Option<String>,
    store: AsyncSessionStore,
    options: RunOptions,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last: Option<SessionRecord>,
}

impl AsyncConversation {
    /// Start a new conversation with an automatically generated name.
    pub fn new(command: &Command) -> Result<Self> {
        Self::with_name(command, format!("conv-{}", InstanceId::new()))
    }

    /// Start a new conversation with an explicit session name.
    pub fn with_name(command: &Command, name: impl Into<String>) -> Result<Self> {
        Self::ensure_sessions(command)?;
        Ok(Self {
            command: command.clone(),
            name: name.into(),
            session_id: None,
            store: AsyncSessionStore::for_command(command),
            options: RunOptions::default(),
            last: None,
        })
    }

    /// Resume a session by id prefix or name.
    pub async fn resume(command: &Command, id_or_name: &str) -> Result<Self> {
        Self::ensure_sessions(command)?;
        let store = AsyncSessionStore::for_command(command);
        let session = store
            .resolve(id_or_name)
            .await?
            .ok_or_else(|| Error::InvalidArgs(format!("no session matches {id_or_name:?}")))?;
        Self::from_session_with_store(command, session, store)
    }

    /// Resume the most recently updated session, like `zerostack --continue`.
    pub async fn resume_latest(command: &Command) -> Result<Self> {
        Self::ensure_sessions(command)?;
        let store = AsyncSessionStore::for_command(command);
        let session = store
            .latest()
            .await?
            .ok_or_else(|| Error::InvalidArgs("no sessions to resume".into()))?;
        Self::from_session_with_store(command, session, store)
    }

    /// Continue from a session record that was already loaded.
    pub fn from_session(command: &Command, session: SessionRecord) -> Result<Self> {
        Self::ensure_sessions(command)?;
        let store = AsyncSessionStore::for_command(command);
        Self::from_session_with_store(command, session, store)
    }

    fn from_session_with_store(
        command: &Command,
        session: SessionRecord,
        store: AsyncSessionStore,
    ) -> Result<Self> {
        Self::ensure_sessions(command)?;
        let name = if session.name.is_empty() {
            format!("conv-{}", InstanceId::new())
        } else {
            session.name.clone()
        };
        Ok(Self {
            command: command.clone(),
            name,
            session_id: Some(session.id.clone()),
            store,
            options: RunOptions::default(),
            last: Some(session),
        })
    }

    fn ensure_sessions(command: &Command) -> Result<()> {
        if command.has_flag("--no-session") {
            return Err(Error::InvalidArgs(
                "Conversation needs session persistence; remove `--no-session`".into(),
            ));
        }
        Ok(())
    }

    /// Replace the per-turn run options.
    pub fn with_options(mut self, options: RunOptions) -> Self {
        if let Some(store) = &options.session_store {
            self.store = AsyncSessionStore::from_store(store.clone());
        }
        self.options = options;
        self
    }

    /// Use a custom session store for lookup and resume.
    pub fn with_session_store(mut self, store: crate::sessions::SessionStore) -> Self {
        self.store = AsyncSessionStore::from_store(store);
        self
    }

    /// Session name used by the first turn.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Session id, once the first turn has completed.
    pub fn session_id(&self) -> Option<&str> {
        self.session_id.as_deref()
    }

    /// The most recent session snapshot returned by [`AsyncConversation::send`].
    pub fn last_session(&self) -> Option<&SessionRecord> {
        self.last.as_ref()
    }

    /// The session store used for lookup and resume.
    pub fn store(&self) -> &AsyncSessionStore {
        &self.store
    }

    /// Send one prompt and return the response plus the updated session.
    pub async fn send(&mut self, prompt: &str) -> Result<SessionOutput> {
        let mut command = self.command.clone();
        if let Some(id) = &self.session_id {
            command = command.session(id);
        }

        let mut options = self.options.clone();
        options.session_store = Some(self.store.store().clone());
        options.spawn.session_name = if self.session_id.is_some() {
            None
        } else {
            Some(self.name.clone())
        };

        let output = if let Some(id) = &self.session_id {
            let print = AsyncRun::print_with_options(&command, prompt, &options).await?;
            let session = self.store.wait_for_id(id, options.session_timeout).await?;
            let session_name = session
                .as_ref()
                .map(|session| session.name.clone())
                .filter(|name| !name.is_empty())
                .or_else(|| Some(self.name.clone()));
            SessionOutput {
                output: print,
                session,
                session_name,
            }
        } else {
            AsyncRun::print_session_with_options(&command, prompt, &options).await?
        };

        if let Some(session) = &output.session {
            self.session_id = Some(session.id.clone());
            self.last = Some(session.clone());
            if !session.name.is_empty() {
                self.name = session.name.clone();
            }
        }
        Ok(output)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::command::Mode;

    #[test]
    fn async_conversation_serde_roundtrips() {
        let command = Command::from_program("/usr/bin/zerostack").mode(Mode::Print);
        let conversation = AsyncConversation::with_name(&command, "conv-test").unwrap();
        let json = serde_json::to_string(&conversation).unwrap();
        let back: AsyncConversation = serde_json::from_str(&json).unwrap();
        assert_eq!(back.name(), "conv-test");
        assert!(back.session_id().is_none());
        assert!(back.last_session().is_none());
    }
}
