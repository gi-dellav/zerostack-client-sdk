//! Multi-turn conversations across separate headless runs.
//!
//! zerostack's `-p` mode is one process per prompt. A [`Conversation`] keeps
//! the session id between calls and passes `--session <id>` on every turn
//! after the first, so the agent sees the full conversation history without
//! the SDK driving a TUI or a protocol server.

use crate::instance::InstanceId;
use crate::sessions::{SessionRecord, SessionStore};
use crate::command::Command;
use crate::error::{Error, Result};
use crate::run::{Run, RunOptions, SessionOutput};

/// A stateful conversation backed by zerostack sessions.
///
/// The first [`Conversation::send`] names the session; later sends resume it
/// by id. Each turn is still a separate `-p` process, so callers can use the
/// same timeouts, capture settings and output observers as a one-shot run.
///
/// The base command must not set `--no-session`: without a session file there
/// is no history to resume, so [`Conversation::new`], [`Conversation::with_name`],
/// and [`Conversation::resume`] reject such commands with
/// [`crate::error::Error::InvalidArgs`].
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub struct Conversation {
    command: Command,
    name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    session_id: Option<String>,
    store: SessionStore,
    options: RunOptions,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last: Option<SessionRecord>,
}

impl Conversation {
    /// Start a new conversation with an automatically generated name.
    pub fn new(command: &Command) -> Result<Self> {
        Self::with_name(command, format!("conv-{}", InstanceId::new()))
    }

    /// Start a new conversation with an explicit session name.
    ///
    /// The name should be unique; it is how the first turn's session file is
    /// located.
    pub fn with_name(command: &Command, name: impl Into<String>) -> Result<Self> {
        Self::ensure_sessions(command)?;
        Ok(Self {
            command: command.clone(),
            name: name.into(),
            session_id: None,
            store: SessionStore::for_command(command),
            options: RunOptions::default(),
            last: None,
        })
    }

    /// Resume a session by id prefix or name.
    pub fn resume(command: &Command, id_or_name: &str) -> Result<Self> {
        Self::ensure_sessions(command)?;
        let store = SessionStore::for_command(command);
        let session = store
            .resolve(id_or_name)?
            .ok_or_else(|| Error::InvalidArgs(format!("no session matches {id_or_name:?}")))?;
        Self::from_session_with_store(command, session, store)
    }

    /// Resume the most recently updated session, like `zerostack --continue`.
    pub fn resume_latest(command: &Command) -> Result<Self> {
        Self::ensure_sessions(command)?;
        let store = SessionStore::for_command(command);
        let session = store
            .latest()?
            .ok_or_else(|| Error::InvalidArgs("no sessions to resume".into()))?;
        Self::from_session_with_store(command, session, store)
    }

    /// Continue from a session record that was already loaded.
    ///
    /// This avoids resolving the same record through [`SessionStore`] a second
    /// time when the caller already has it (for example from
    /// [`SessionStore::list_recent`]).
    pub fn from_session(command: &Command, session: SessionRecord) -> Result<Self> {
        Self::ensure_sessions(command)?;
        let store = SessionStore::for_command(command);
        Self::from_session_with_store(command, session, store)
    }

    fn from_session_with_store(
        command: &Command,
        session: SessionRecord,
        store: SessionStore,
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
    ///
    /// The conversation owns the `--name`/`--session` flags; a session name in
    /// these options is ignored.
    pub fn with_options(mut self, options: RunOptions) -> Self {
        if let Some(store) = &options.session_store {
            self.store = store.clone();
        }
        self.options = options;
        self
    }

    /// Use a custom session store for lookup and resume.
    pub fn with_session_store(mut self, store: SessionStore) -> Self {
        self.store = store;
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

    /// The most recent session snapshot returned by [`Conversation::send`].
    pub fn last_session(&self) -> Option<&SessionRecord> {
        self.last.as_ref()
    }

    /// The session store used for lookup and resume.
    pub fn store(&self) -> &SessionStore {
        &self.store
    }

    /// Send one prompt and return the response plus the updated session.
    pub fn send(&mut self, prompt: &str) -> Result<SessionOutput> {
        let mut command = self.command.clone();
        if let Some(id) = &self.session_id {
            command = command.session(id);
        }

        let mut options = self.options.clone();
        options.session_store = Some(self.store.clone());
        // Only the first turn uses `--name`: it is how `Run::print_session`
        // locates the session it just created. A resumed run is matched by id
        // (zerostack ignores `--name` when `--session` is set and keeps the
        // session's original name), so a name-based lookup would be wrong for
        // unnamed sessions.
        options.spawn.session_name = if self.session_id.is_some() {
            None
        } else {
            Some(self.name.clone())
        };

        let output = if let Some(id) = &self.session_id {
            let print = Run::print_with_options(&command, prompt, &options)?;
            let session = self.store.wait_for_id(id, options.session_timeout)?;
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
            Run::print_session_with_options(&command, prompt, &options)?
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
    fn conversation_serde_roundtrips() {
        let command = Command::from_program("/usr/bin/zerostack").mode(Mode::Print);
        let conversation = Conversation::with_name(&command, "conv-test").unwrap();
        let json = serde_json::to_string(&conversation).unwrap();
        let back: Conversation = serde_json::from_str(&json).unwrap();
        assert_eq!(back.name(), "conv-test");
        assert!(back.session_id().is_none());
        assert!(back.last_session().is_none());
    }
}
