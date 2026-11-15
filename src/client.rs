//! A configured entry point for common SDK workflows.
//!
//! [`Client`] keeps a binary, a base command, default run options, and an
//! optional custom session store in one place. It is a convenience layer: the
//! lower-level [`Run`], [`Agent`], [`Conversation`], and [`Fleet`] APIs
//! remain available and behave identically.

use std::path::PathBuf;

use crate::binary::Preflight;
use crate::sessions::SessionStore;
use crate::{
    Agent, Binary, Command, Conversation, Fleet, FleetOptions, PrintOutput, Result, Run,
    RunOptions, SessionOutput,
};

/// A binary plus reusable defaults for runs, agents, conversations, and fleets.
#[derive(Debug, Clone)]
pub struct Client {
    binary: Binary,
    base: Command,
    defaults: RunOptions,
    session_store: Option<SessionStore>,
}

impl Client {
    /// Build a client around an existing binary.
    pub fn new(binary: Binary) -> Self {
        let base = Command::new(&binary);
        Self {
            binary,
            base,
            defaults: RunOptions::default(),
            session_store: None,
        }
    }

    /// Resolve the binary with [`Binary::discover`] and build a client.
    pub fn discover() -> Result<Self> {
        Ok(Self::new(Binary::discover()?))
    }

    /// The binary this client uses.
    pub fn binary(&self) -> &Binary {
        &self.binary
    }

    /// The base command, without per-run prompt/session mutation.
    pub fn command(&self) -> &Command {
        &self.base
    }

    /// Apply a builder-style transformation to the base command.
    ///
    /// ```no_run
    /// # use zerostack_client_sdk::{Client, PermissionMode};
    /// # fn main() -> zerostack_client_sdk::Result<()> {
    /// let client = Client::discover()?
    ///     .with_command(|cmd| cmd.permission(PermissionMode::ReadOnly));
    /// # let _ = client;
    /// # Ok(())
    /// # }
    /// ```
    pub fn with_command(mut self, transform: impl FnOnce(Command) -> Command) -> Self {
        self.base = transform(self.base);
        self
    }

    /// Set `ZS_DATA_DIR` for the child, and use it for session lookup.
    pub fn with_data_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.base = self.base.data_dir(dir.into());
        self
    }

    /// Replace the default per-run options.
    pub fn with_run_options(mut self, options: RunOptions) -> Self {
        self.defaults = options;
        self
    }

    /// Choose how much binary probing runs before spawning.
    pub fn with_preflight(mut self, preflight: Preflight) -> Self {
        self.defaults.spawn.preflight = preflight;
        self
    }

    /// Use a custom session store.
    pub fn with_session_store(mut self, store: SessionStore) -> Self {
        self.session_store = Some(store);
        self
    }

    /// The effective per-run options, including the custom store.
    pub fn run_options(&self) -> RunOptions {
        let mut options = self.defaults.clone();
        if let Some(store) = &self.session_store {
            options.session_store = Some(store.clone());
        }
        options
    }

    /// The session store used by this client.
    pub fn sessions(&self) -> SessionStore {
        self.session_store
            .clone()
            .or_else(|| self.defaults.session_store.clone())
            .unwrap_or_else(|| SessionStore::for_command(&self.base))
    }

    /// Run one prompt and return the response.
    pub fn run(&self, prompt: &str) -> Result<PrintOutput> {
        Run::print_with_options(&self.base, prompt, &self.run_options())
    }

    /// Run one prompt and return the response plus its session record.
    pub fn run_session(&self, prompt: &str) -> Result<SessionOutput> {
        Run::print_session_with_options(&self.base, prompt, &self.run_options())
    }

    /// Run an already-built command with the client's default options.
    pub fn execute(&self, command: &Command) -> Result<PrintOutput> {
        Run::execute(command, &self.run_options())
    }

    /// Create an agent using the client's command and defaults.
    pub fn agent(&self, name: impl Into<String>) -> Agent {
        let agent = Agent::new(&self.base)
            .with_name(name)
            .with_options(self.run_options());
        match &self.session_store {
            Some(store) => agent.with_session_store(store.clone()),
            None => agent,
        }
    }

    /// Create a conversation using the client's command and defaults.
    pub fn conversation(&self, name: impl Into<String>) -> Result<Conversation> {
        let conversation =
            Conversation::with_name(&self.base, name)?.with_options(self.run_options());
        Ok(match &self.session_store {
            Some(store) => conversation.with_session_store(store.clone()),
            None => conversation,
        })
    }

    /// Create a fleet using the client's binary and session store.
    pub fn fleet(&self, options: FleetOptions) -> Fleet {
        let fleet = Fleet::new(options);
        match &self.session_store {
            Some(store) => fleet.with_session_store(store.clone()),
            None => fleet,
        }
    }

    /// The configured binary path, for callers that only need discovery.
    pub fn binary_path(&self) -> &std::path::Path {
        self.binary.path()
    }
}

#[cfg(feature = "async")]
impl Client {
    /// Async form of [`Client::run`].
    pub async fn run_async(&self, prompt: &str) -> Result<PrintOutput> {
        crate::AsyncRun::print_with_options(&self.base, prompt, &self.run_options()).await
    }

    /// Async form of [`Client::run_session`].
    pub async fn run_session_async(&self, prompt: &str) -> Result<SessionOutput> {
        crate::AsyncRun::print_session_with_options(&self.base, prompt, &self.run_options()).await
    }

    /// Async form of [`Client::execute`].
    pub async fn execute_async(&self, command: &Command) -> Result<PrintOutput> {
        crate::AsyncRun::execute(command, &self.run_options()).await
    }

    /// Create an async agent using the client's command and defaults.
    pub fn async_agent(&self, name: impl Into<String>) -> crate::AsyncAgent {
        let agent = crate::AsyncAgent::new(&self.base)
            .with_name(name)
            .with_options(self.run_options());
        match &self.session_store {
            Some(store) => agent.with_session_store(store.clone()),
            None => agent,
        }
    }

    /// Create an async conversation using the client's command and defaults.
    pub fn async_conversation(&self, name: impl Into<String>) -> Result<crate::AsyncConversation> {
        let conversation =
            crate::AsyncConversation::with_name(&self.base, name)?.with_options(self.run_options());
        Ok(match &self.session_store {
            Some(store) => conversation.with_session_store(store.clone()),
            None => conversation,
        })
    }

    /// Create an async fleet using the client's binary and session store.
    pub fn async_fleet(&self, options: FleetOptions) -> crate::AsyncFleet {
        let fleet = crate::AsyncFleet::new(options);
        match &self.session_store {
            Some(store) => fleet.with_session_store(store.clone()),
            None => fleet,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn client_is_cloneable_and_keeps_defaults() {
        let client = Client::new(Binary::at("/usr/bin/zerostack"))
            .with_data_dir("/tmp/zs")
            .with_command(|command| command.model("m"))
            .with_preflight(Preflight::VersionOnly);
        let clone = client.clone();
        assert_eq!(
            clone.binary_path(),
            std::path::Path::new("/usr/bin/zerostack")
        );
        assert_eq!(
            clone.command().redacted_argv(),
            ["/usr/bin/zerostack", "--model=m"]
        );
        assert_eq!(clone.run_options().spawn.preflight, Preflight::VersionOnly);
    }
}
