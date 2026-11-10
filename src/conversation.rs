//! Multi-turn conversations across separate headless runs.
//!
//! zerostack's `-p` mode is one process per prompt. A [`Conversation`] keeps
//! the session id between calls and passes `--session <id>` on every turn
//! after the first, so the agent sees the full conversation history without
//! the SDK driving a TUI or a protocol server.

use crate::{
    Command, Error, InstanceId, Result, Run, RunOptions, SessionOutput, SessionRecord, SessionStore,
};

/// A stateful conversation backed by zerostack sessions.
///
/// The first [`Conversation::send`] names the session; later sends resume it
/// by id. Each turn is still a separate `-p` process, so callers can use the
/// same timeouts, capture settings and output observers as a one-shot run.
///
/// The base command must not set `--no-session`: without a session file there
/// is no history to resume.
#[derive(Debug)]
pub struct Conversation {
    command: Command,
    name: String,
    session_id: Option<String>,
    store: SessionStore,
    options: RunOptions,
    last: Option<SessionRecord>,
}

impl Conversation {
    /// Start a new conversation with an automatically generated name.
    pub fn new(command: &Command) -> Self {
        Self::with_name(command, format!("conv-{}", InstanceId::new()))
    }

    /// Start a new conversation with an explicit session name.
    ///
    /// The name should be unique; it is how the first turn's session file is
    /// located.
    pub fn with_name(command: &Command, name: impl Into<String>) -> Self {
        Self {
            command: command.clone(),
            name: name.into(),
            session_id: None,
            store: SessionStore::for_command(command),
            options: RunOptions::default(),
            last: None,
        }
    }

    /// Resume a session by id prefix or name.
    pub fn resume(command: &Command, id_or_name: &str) -> Result<Self> {
        let store = SessionStore::for_command(command);
        let session = store
            .resolve(id_or_name)?
            .ok_or_else(|| Error::InvalidArgs(format!("no session matches {id_or_name:?}")))?;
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

    /// Replace the per-turn run options.
    ///
    /// The conversation owns the `--name`/`--session` flags; a session name in
    /// these options is ignored.
    pub fn with_options(mut self, options: RunOptions) -> Self {
        self.options = options;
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

        // `Instance::spawn` appends `--name` from these options, so the first
        // turn is named here and later turns keep the same correlation key.
        let mut options = self.options.clone();
        options.spawn.session_name = Some(self.name.clone());

        let output = Run::print_session_with_options(&command, prompt, &options)?;
        if let Some(session) = &output.session {
            self.session_id = Some(session.id.clone());
            self.last = Some(session.clone());
        }
        Ok(output)
    }
}
