//! Async configured agents, durable checkpoints, and resume support.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use super::{AsyncFleet, AsyncLoop, AsyncRun, AsyncSessionStore};
use crate::agent::{
    Agent, AgentCheckpoint, AgentCheckpointStatus, AgentCheckpoints, AgentExecution, AgentOutput,
    exit_error,
};
use crate::instance::InstanceId;
use crate::r#loop::{LoopAttempt, LoopOutcome};
use crate::sessions::SessionRecord;
use crate::command::Command;
use crate::error::{Error, Result};
use crate::run::RunOptions;

/// A reusable, checkpointed async agent.
///
/// This mirrors [`crate::agent::Agent`] but executes attempts with [`AsyncRun`].
/// Checkpoint files are small and use the synchronous JSON store; the async
/// methods move that I/O to Tokio's blocking pool.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AsyncAgent {
    agent: Agent,
}

impl AsyncAgent {
    /// Create an agent with a unique, stable-for-this-process name.
    pub fn new(command: &Command) -> Self {
        Self {
            agent: Agent::new(command),
        }
    }

    /// Replace the default per-run options.
    pub fn with_options(mut self, options: RunOptions) -> Self {
        self.agent = self.agent.with_options(options);
        self
    }

    /// Give the agent a name for checkpoint lookup and history.
    pub fn with_name(mut self, name: impl Into<String>) -> Self {
        self.agent = self.agent.with_name(name);
        self
    }

    /// Use an explicit checkpoint directory for this agent.
    pub fn with_checkpoints(mut self, dir: impl Into<PathBuf>) -> Self {
        self.agent = self.agent.with_checkpoints(dir);
        self
    }

    /// Use a custom checkpoint backend.
    pub fn with_checkpoint_store(
        mut self,
        store: std::sync::Arc<dyn crate::agent::CheckpointStore>,
    ) -> Self {
        self.agent = self.agent.with_checkpoint_store(store);
        self
    }

    /// Disable checkpoint writes while keeping the rest of the agent API.
    pub fn without_checkpoints(mut self) -> Self {
        self.agent = self.agent.without_checkpoints();
        self
    }

    /// This agent's name.
    pub fn name(&self) -> &str {
        self.agent.name()
    }

    /// The base command, without per-run prompt/session mutation.
    pub fn command(&self) -> &Command {
        self.agent.command()
    }

    /// The default per-run options.
    pub fn options(&self) -> &RunOptions {
        self.agent.options()
    }

    /// Whether checkpoint writes are enabled.
    pub fn checkpoints_enabled(&self) -> bool {
        self.agent.checkpoints_enabled()
    }

    /// The filesystem checkpoint store this agent would use.
    pub fn checkpoints(&self) -> AgentCheckpoints {
        self.agent.checkpoints()
    }

    /// The checkpoint backend this agent uses.
    pub fn checkpoint_store(&self) -> std::sync::Arc<dyn crate::agent::CheckpointStore> {
        self.agent.checkpoint_store()
    }

    /// Use a custom session store for lookup, resume, and correlation.
    pub fn with_session_store(mut self, store: crate::sessions::SessionStore) -> Self {
        self.agent = self.agent.with_session_store(store);
        self
    }

    /// The async session store used by this agent.
    pub fn sessions(&self) -> AsyncSessionStore {
        AsyncSessionStore::from_store(self.agent.sessions())
    }

    /// Load a session by exact id or by an id prefix/name.
    pub async fn load_session(&self, id_or_name: &str) -> Result<Option<SessionRecord>> {
        self.sessions().load_matching(id_or_name).await
    }

    /// The most recently updated session for this agent's data directory.
    pub async fn latest_session(&self) -> Result<Option<SessionRecord>> {
        self.sessions().latest().await
    }

    /// Run one prompt and save the resulting checkpoint.
    ///
    /// Starts a new session unless the base command already selects one with
    /// `--session` or `--continue`.
    pub async fn run(&self, prompt: &str) -> Result<AgentOutput> {
        self.ensure_sessions()?;
        let previous = self.resolve_prior_session().await?;
        let (attempt, parent_id) = self.next_checkpoint_position().await?;
        self.run_once(prompt, previous, attempt, parent_id).await
    }

    /// Continue a session that was already loaded.
    pub async fn run_continuing(
        &self,
        session: &SessionRecord,
        prompt: &str,
    ) -> Result<AgentOutput> {
        self.ensure_sessions()?;
        let (attempt, parent_id) = self.next_checkpoint_position().await?;
        self.run_once(prompt, Some(session.clone()), attempt, parent_id)
            .await
    }

    /// Load a session by id/name and continue it.
    pub async fn continue_session(&self, id_or_name: &str, prompt: &str) -> Result<AgentOutput> {
        let session = self
            .load_session(id_or_name)
            .await?
            .ok_or_else(|| Error::InvalidArgs(format!("no session matches {id_or_name:?}")))?;
        self.run_continuing(&session, prompt).await
    }

    /// Continue the most recently updated session.
    pub async fn continue_latest(&self, prompt: &str) -> Result<AgentOutput> {
        let session = self
            .latest_session()
            .await?
            .ok_or_else(|| Error::InvalidArgs("no sessions to continue".into()))?;
        self.run_continuing(&session, prompt).await
    }

    /// Resume from a checkpoint, using its session and next attempt number.
    pub async fn resume(&self, checkpoint: &AgentCheckpoint, prompt: &str) -> Result<AgentOutput> {
        self.ensure_sessions()?;
        self.agent.ensure_checkpoint_belongs_to_agent(checkpoint)?;
        let previous = match checkpoint.session_id() {
            Some(id) => Some(self.sessions().load(id).await?),
            None => None,
        };
        let attempt = if checkpoint.status == AgentCheckpointStatus::Running {
            checkpoint.attempt
        } else {
            checkpoint.attempt.saturating_add(1)
        };
        self.run_once(prompt, previous, attempt, Some(checkpoint.id.clone()))
            .await
    }

    /// Resume from the newest checkpoint.
    pub async fn resume_latest(&self, prompt: &str) -> Result<AgentOutput> {
        let checkpoint = self
            .latest_checkpoint()
            .await?
            .ok_or_else(|| Error::InvalidArgs("no checkpoints to resume".into()))?;
        self.resume(&checkpoint, prompt).await
    }

    /// Resume from one checkpoint id.
    pub async fn resume_from(&self, checkpoint_id: &str, prompt: &str) -> Result<AgentOutput> {
        let checkpoint = self.load_checkpoint(checkpoint_id).await?;
        self.resume(&checkpoint, prompt).await
    }

    /// Every checkpoint for this agent, newest first.
    pub async fn history(&self) -> Result<Vec<AgentCheckpoint>> {
        let agent = self.agent.clone();
        blocking(move || agent.history()).await
    }

    /// The newest checkpoint for this agent.
    pub async fn latest_checkpoint(&self) -> Result<Option<AgentCheckpoint>> {
        Ok(self.history().await?.into_iter().next())
    }

    /// Persist a checkpoint through this agent's store.
    pub async fn save_checkpoint(&self, checkpoint: &AgentCheckpoint) -> Result<()> {
        self.save_checkpoint_async(checkpoint.clone()).await
    }

    /// Run the agent until `check` passes, continuing the same session between
    /// attempts.
    pub async fn run_loop<F>(&self, prompt: &str, check: F) -> Result<LoopOutcome>
    where
        F: Fn(&LoopAttempt) -> bool + Send + Sync + 'static,
    {
        AsyncLoop::new(self.clone(), check).run(prompt).await
    }

    /// Run the agent until a fallible synchronous check passes.
    pub async fn try_run_loop<F>(&self, prompt: &str, check: F) -> Result<LoopOutcome>
    where
        F: Fn(&LoopAttempt) -> Result<bool> + Send + Sync + 'static,
    {
        AsyncLoop::try_new(self.clone(), check).run(prompt).await
    }

    /// Run the agent until an async check passes.
    pub async fn run_loop_async<F, Fut>(&self, prompt: &str, check: F) -> Result<LoopOutcome>
    where
        F: Fn(LoopAttempt) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = Result<bool>> + Send + 'static,
    {
        AsyncLoop::new_async(self.clone(), check).run(prompt).await
    }

    /// Run one attempt through an [`AsyncFleet`].
    pub async fn run_in_fleet(&self, fleet: &mut AsyncFleet, prompt: &str) -> Result<AgentOutput> {
        fleet.run_agent(self, prompt).await
    }

    /// Run the checkpoint loop without a domain-specific check.
    ///
    /// Attempts pass on exit code 0; I/O, process, timeout, and non-zero-exit
    /// failures are retried and reported as a failed [`LoopOutcome`].
    pub async fn run_loop_without_check(&self, prompt: &str) -> Result<LoopOutcome> {
        AsyncLoop::without_check(self.clone()).run(prompt).await
    }

    pub(crate) async fn save_checkpoint_async(&self, checkpoint: AgentCheckpoint) -> Result<()> {
        let store = self.agent.checkpoint_store();
        blocking(move || store.save(&checkpoint)).await
    }

    pub(crate) async fn load_checkpoint(&self, checkpoint_id: &str) -> Result<AgentCheckpoint> {
        let store = self.agent.checkpoint_store();
        let id = checkpoint_id.to_string();
        blocking(move || store.load(&id)).await
    }

    pub(crate) fn ensure_checkpoint_belongs_to_agent(
        &self,
        checkpoint: &AgentCheckpoint,
    ) -> Result<()> {
        self.agent.ensure_checkpoint_belongs_to_agent(checkpoint)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn make_checkpoint(
        &self,
        status: AgentCheckpointStatus,
        attempt: u32,
        parent_id: Option<String>,
        session: Option<&SessionRecord>,
        prompt: &str,
        output: Option<&AgentOutput>,
        error: Option<String>,
        checked: Option<bool>,
    ) -> AgentCheckpoint {
        self.agent.make_checkpoint(
            status, attempt, parent_id, session, prompt, output, error, checked,
        )
    }

    pub(crate) fn ensure_sessions(&self) -> Result<()> {
        if self.agent.checkpoints_enabled() && self.agent.command().has_flag("--no-session") {
            return Err(Error::InvalidArgs(
                "Agent checkpoints need session persistence; remove `--no-session` or call `without_checkpoints`".into(),
            ));
        }
        Ok(())
    }

    pub(crate) async fn resolve_prior_session(&self) -> Result<Option<SessionRecord>> {
        let store = self.sessions();
        if let Some(value) = self.agent.command().session_value() {
            let prefix = value
                .to_str()
                .ok_or_else(|| Error::InvalidArgs("--session value is not valid UTF-8".into()))?;
            return store.load_matching(prefix).await;
        }
        if self.agent.command().has_flag("--continue") {
            return store.latest().await;
        }
        Ok(None)
    }

    pub(crate) async fn next_checkpoint_position(&self) -> Result<(u32, Option<String>)> {
        if !self.agent.checkpoints_enabled() {
            return Ok((1, None));
        }
        match self.latest_checkpoint().await? {
            Some(checkpoint) => Ok((checkpoint.attempt.saturating_add(1), Some(checkpoint.id))),
            None => Ok((1, None)),
        }
    }

    async fn run_once(
        &self,
        prompt: &str,
        previous: Option<SessionRecord>,
        attempt: u32,
        parent_id: Option<String>,
    ) -> Result<AgentOutput> {
        let running_id = if self.agent.checkpoints_enabled() {
            let checkpoint = self.make_checkpoint(
                AgentCheckpointStatus::Running,
                attempt,
                parent_id,
                previous.as_ref(),
                prompt,
                None,
                None,
                None,
            );
            self.save_checkpoint_async(checkpoint.clone()).await?;
            Some(checkpoint.id)
        } else {
            None
        };

        let execution = self.execute(prompt, previous.as_ref(), None).await;

        match execution {
            Ok(execution) => {
                let error = execution.failure.clone();
                let status = if error.is_some() {
                    AgentCheckpointStatus::Error
                } else {
                    AgentCheckpointStatus::Succeeded
                };
                if self.agent.checkpoints_enabled() {
                    let checkpoint = self.make_checkpoint(
                        status,
                        attempt,
                        running_id,
                        execution.output.session.as_ref().or(previous.as_ref()),
                        prompt,
                        Some(&execution.output),
                        error.clone(),
                        None,
                    );
                    self.save_checkpoint_async(checkpoint).await?;
                }
                if error.is_some() {
                    Err(exit_error(&execution.output))
                } else {
                    Ok(execution.output)
                }
            }
            Err(error) => {
                if self.agent.checkpoints_enabled() {
                    let checkpoint = self.make_checkpoint(
                        AgentCheckpointStatus::Error,
                        attempt,
                        running_id,
                        previous.as_ref(),
                        prompt,
                        None,
                        Some(error.to_string()),
                        None,
                    );
                    self.save_checkpoint_async(checkpoint).await?;
                }
                Err(error)
            }
        }
    }

    pub(crate) fn command_for_attempt(
        &self,
        prompt: &str,
        previous: Option<&SessionRecord>,
    ) -> Command {
        let mut command = self.agent.command().clone().print().message(prompt);
        if let Some(previous) = previous {
            command = command.resume_session(previous);
        }
        command
    }

    pub(crate) async fn execute(
        &self,
        prompt: &str,
        previous: Option<&SessionRecord>,
        session_name: Option<&str>,
    ) -> Result<AgentExecution> {
        let mut command = self.agent.command().clone();
        let mut options = self.agent.execution_options();
        if let Some(previous) = previous {
            command = command.resume_session(previous);
        }
        let continuing =
            previous.is_some() || command.has_flag("--session") || command.has_flag("--continue");
        if continuing {
            options.spawn.session_name = None;
        } else {
            let name = session_name
                .map(str::to_owned)
                .or_else(|| options.spawn.session_name.clone())
                .or_else(|| {
                    command
                        .name_value()
                        .filter(|name| !name.is_empty())
                        .map(|name| name.to_string_lossy().into_owned())
                })
                .filter(|name| !name.is_empty())
                .unwrap_or_else(|| format!("{}-{}", self.agent.name(), InstanceId::new()));
            options.spawn.session_name = Some(name);
        }

        let output =
            AsyncRun::print_session_allow_failure_with_options(&command, prompt, &options).await?;
        let failure = match output.output.code {
            Some(0) => None,
            Some(code) => Some(format!("zerostack exited with code {code}")),
            None => Some("zerostack exited without a status code".to_string()),
        };
        Ok(AgentExecution {
            output: AgentOutput::from_session_output(output, previous),
            failure,
        })
    }
}

async fn blocking<T, F>(function: F) -> Result<T>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T> + Send + 'static,
{
    tokio::task::spawn_blocking(function)
        .await
        .map_err(|error| Error::Protocol(format!("blocking agent task failed: {error}")))?
}
