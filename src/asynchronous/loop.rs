//! Async checkpointed retry loops.
//!
//! [`AsyncLoop::without_check`] treats exit code 0 as success, and
//! [`AsyncLoop::run_in_fleet`] spawns attempts through an [`AsyncFleet`].

use std::path::PathBuf;
use std::time::SystemTime;

use tokio::time::Instant;

use super::{AsyncAgent, AsyncFleet};
use crate::agent::{AgentCheckpoint, AgentCheckpointStatus};
use crate::instance::InstanceId;
use crate::r#loop::{LoopAttempt, LoopFailure, LoopOptions, LoopOutcome};
use crate::{Command, Error, Result};

/// A checkpointed retry loop for async agents.
///
/// Mirrors [`crate::Loop`] and can drive either an [`AsyncAgent`] or a raw
/// [`Command`] through [`AsyncLoop::with_command`]. The check is a synchronous
/// Rust closure; it should not block for long because it runs on the async task.
type CheckFn = Box<dyn Fn(&LoopAttempt) -> bool + Send + Sync>;

pub struct AsyncLoop {
    agent: AsyncAgent,
    options: LoopOptions,
    check: Option<CheckFn>,
}

impl std::fmt::Debug for AsyncLoop {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AsyncLoop")
            .field("agent", &self.agent)
            .field("options", &self.options)
            .finish_non_exhaustive()
    }
}

impl AsyncLoop {
    /// Create a loop around `agent` with the default [`LoopOptions`].
    pub fn new<F>(agent: AsyncAgent, check: F) -> Self
    where
        F: Fn(&LoopAttempt) -> bool + Send + Sync + 'static,
    {
        Self {
            agent,
            options: LoopOptions::default(),
            check: Some(Box::new(check)),
        }
    }

    /// Create a loop without a user check.
    ///
    /// An attempt passes when it ran to completion with exit code 0. Spawn,
    /// wait, timeout, session, and non-zero-exit failures are retried and
    /// ultimately reported as a failed [`LoopOutcome`].
    pub fn without_check(agent: AsyncAgent) -> Self {
        Self {
            agent,
            options: LoopOptions::default(),
            check: None,
        }
    }

    /// Create a raw-command loop without a user check.
    pub fn with_command_without_check(command: &Command) -> Self {
        Self::without_check(AsyncAgent::new(command))
    }

    /// Create a loop around a raw [`Command`], without constructing an
    /// [`AsyncAgent`] first.
    pub fn with_command<F>(command: &Command, check: F) -> Self
    where
        F: Fn(&LoopAttempt) -> bool + Send + Sync + 'static,
    {
        Self::new(AsyncAgent::new(command), check)
    }

    /// [`AsyncLoop::with_command`] with an explicit checkpoint identity.
    pub fn with_command_named<F>(command: &Command, name: impl Into<String>, check: F) -> Self
    where
        F: Fn(&LoopAttempt) -> bool + Send + Sync + 'static,
    {
        Self::new(AsyncAgent::new(command).with_name(name), check)
    }

    /// Replace the loop options.
    pub fn with_options(mut self, options: LoopOptions) -> Self {
        self.options = options;
        self
    }

    /// Rename the checkpoint identity used by the loop.
    pub fn with_name(mut self, name: impl Into<String>) -> Self {
        self.agent = self.agent.with_name(name);
        self
    }

    /// Store checkpoints in `dir` instead of the agent's default directory.
    pub fn with_checkpoints(mut self, dir: impl Into<PathBuf>) -> Self {
        self.agent = self.agent.with_checkpoints(dir);
        self
    }

    /// Disable checkpoint writes for this loop.
    pub fn without_checkpoints(mut self) -> Self {
        self.agent = self.agent.without_checkpoints();
        self
    }

    /// The agent being driven.
    pub fn agent(&self) -> &AsyncAgent {
        &self.agent
    }

    /// The command being driven.
    pub fn command(&self) -> &Command {
        self.agent.command()
    }

    /// The loop options.
    pub fn options(&self) -> &LoopOptions {
        &self.options
    }

    /// Every checkpoint for the loop's agent, newest first.
    pub async fn history(&self) -> Result<Vec<AgentCheckpoint>> {
        self.agent.history().await
    }

    /// Start a fresh loop cycle.
    pub async fn run(self, prompt: &str) -> Result<LoopOutcome> {
        self.run_inner(prompt.to_string(), None, None).await
    }

    /// Start a fresh loop cycle, spawning each attempt through `fleet`.
    pub async fn run_in_fleet(self, fleet: &mut AsyncFleet, prompt: &str) -> Result<LoopOutcome> {
        self.run_inner(prompt.to_string(), None, Some(fleet)).await
    }

    /// Resume from the newest checkpoint and continue until the check passes
    /// or the new attempt budget is exhausted.
    pub async fn resume(self, prompt: &str) -> Result<LoopOutcome> {
        let checkpoint = self
            .agent
            .latest_checkpoint()
            .await?
            .ok_or_else(|| Error::InvalidArgs("no checkpoints to resume".into()))?;
        self.resume_from_checkpoint(prompt.to_string(), checkpoint, None)
            .await
    }

    /// Resume from the newest checkpoint, spawning attempts through `fleet`.
    pub async fn resume_in_fleet(
        self,
        fleet: &mut AsyncFleet,
        prompt: &str,
    ) -> Result<LoopOutcome> {
        let checkpoint = self
            .agent
            .latest_checkpoint()
            .await?
            .ok_or_else(|| Error::InvalidArgs("no checkpoints to resume".into()))?;
        self.resume_from_checkpoint(prompt.to_string(), checkpoint, Some(fleet))
            .await
    }

    /// Resume using the prompt stored in the newest checkpoint.
    pub async fn resume_latest(self) -> Result<LoopOutcome> {
        let checkpoint = self
            .agent
            .latest_checkpoint()
            .await?
            .ok_or_else(|| Error::InvalidArgs("no checkpoints to resume".into()))?;
        let prompt = checkpoint
            .prompt
            .clone()
            .ok_or_else(|| Error::InvalidArgs("the latest checkpoint has no prompt".into()))?;
        self.resume_from_checkpoint(prompt, checkpoint, None).await
    }

    /// Resume using the checkpoint's prompt, spawning attempts through
    /// `fleet`.
    pub async fn resume_latest_in_fleet(self, fleet: &mut AsyncFleet) -> Result<LoopOutcome> {
        let checkpoint = self
            .agent
            .latest_checkpoint()
            .await?
            .ok_or_else(|| Error::InvalidArgs("no checkpoints to resume".into()))?;
        let prompt = checkpoint
            .prompt
            .clone()
            .ok_or_else(|| Error::InvalidArgs("the latest checkpoint has no prompt".into()))?;
        self.resume_from_checkpoint(prompt, checkpoint, Some(fleet))
            .await
    }

    /// Resume from one checkpoint id.
    pub async fn resume_from(self, prompt: &str, checkpoint_id: &str) -> Result<LoopOutcome> {
        let checkpoint = self.agent.load_checkpoint(checkpoint_id).await?;
        self.resume_from_checkpoint(prompt.to_string(), checkpoint, None)
            .await
    }

    /// Resume from one checkpoint id, spawning attempts through `fleet`.
    pub async fn resume_from_in_fleet(
        self,
        fleet: &mut AsyncFleet,
        prompt: &str,
        checkpoint_id: &str,
    ) -> Result<LoopOutcome> {
        let checkpoint = self.agent.load_checkpoint(checkpoint_id).await?;
        self.resume_from_checkpoint(prompt.to_string(), checkpoint, Some(fleet))
            .await
    }

    async fn resume_from_checkpoint(
        self,
        prompt: String,
        checkpoint: AgentCheckpoint,
        fleet: Option<&mut AsyncFleet>,
    ) -> Result<LoopOutcome> {
        self.agent.ensure_checkpoint_belongs_to_agent(&checkpoint)?;
        if checkpoint.status == AgentCheckpointStatus::Succeeded {
            return Ok(LoopOutcome::Passed {
                attempts: Vec::new(),
                checkpoint: Some(checkpoint),
            });
        }
        self.run_inner(prompt, Some(checkpoint), fleet).await
    }

    fn check_passed(&self, attempt: &LoopAttempt) -> bool {
        match &self.check {
            Some(check) => check(attempt),
            None => attempt
                .output
                .as_ref()
                .is_some_and(|output| output.success()),
        }
    }

    async fn run_inner(
        self,
        prompt: String,
        prior: Option<AgentCheckpoint>,
        mut fleet: Option<&mut AsyncFleet>,
    ) -> Result<LoopOutcome> {
        let checkpointing = self.options.checkpoint && self.agent.checkpoints_enabled();
        if checkpointing && self.agent.command().has_flag("--no-session") {
            return Err(Error::InvalidArgs(
                "Loop checkpoints need session persistence; remove `--no-session` or disable checkpoints".into(),
            ));
        }
        let mut session = match prior
            .as_ref()
            .and_then(|checkpoint| checkpoint.session_id())
        {
            Some(id) => self.agent.sessions().load(id).await.ok(),
            None => None,
        };
        let mut attempt = match &prior {
            Some(checkpoint) if checkpoint.status == AgentCheckpointStatus::Running => {
                checkpoint.attempt
            }
            Some(checkpoint) => checkpoint.attempt.saturating_add(1),
            None => 1,
        };
        let mut parent_id = prior.as_ref().map(|checkpoint| checkpoint.id.clone());
        let mut last_checkpoint = prior;
        let mut attempts = Vec::new();
        let mut completed = 0usize;
        let mut last_finished_attempt = match &last_checkpoint {
            Some(checkpoint) if checkpoint.status == AgentCheckpointStatus::Running => {
                checkpoint.attempt.saturating_sub(1)
            }
            Some(checkpoint) => checkpoint.attempt,
            None => 0,
        };
        let deadline = self
            .options
            .max_duration
            .map(|duration| Instant::now() + duration);
        let loop_session_name = self
            .options
            .session_name
            .clone()
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| format!("{}-loop-{}", self.agent.name(), InstanceId::new()));

        while completed < self.options.max_attempts {
            if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                if checkpointing {
                    let checkpoint = self.agent.make_checkpoint(
                        AgentCheckpointStatus::Exhausted,
                        last_finished_attempt,
                        parent_id.take(),
                        session.as_ref(),
                        &prompt,
                        None,
                        Some("loop timed out".into()),
                        None,
                    );
                    self.agent.save_checkpoint_async(checkpoint.clone()).await?;
                    last_checkpoint = Some(checkpoint);
                }
                return Ok(LoopOutcome::Failed {
                    attempts,
                    checkpoint: last_checkpoint,
                    reason: LoopFailure::TimedOut,
                });
            }

            let running = if checkpointing {
                let checkpoint = self.agent.make_checkpoint(
                    AgentCheckpointStatus::Running,
                    attempt,
                    parent_id.take(),
                    session.as_ref(),
                    &prompt,
                    None,
                    None,
                    None,
                );
                self.agent.save_checkpoint_async(checkpoint.clone()).await?;
                parent_id = Some(checkpoint.id.clone());
                last_checkpoint = Some(checkpoint.clone());
                Some(checkpoint)
            } else {
                None
            };

            let started_at = SystemTime::now();
            let result = if let Some(fleet) = fleet.as_mut() {
                fleet
                    .run_agent_attempt(
                        &self.agent,
                        &prompt,
                        if self.options.continue_session {
                            session.as_ref()
                        } else {
                            None
                        },
                    )
                    .await
            } else if self.options.continue_session && session.is_some() {
                self.agent.execute(&prompt, session.as_ref(), None).await
            } else {
                self.agent
                    .execute(&prompt, None, Some(&loop_session_name))
                    .await
            };
            let finished_at = SystemTime::now();

            match result {
                Ok(execution) => {
                    if let Some(updated) = &execution.output.session {
                        session = Some(updated.clone());
                    }
                    let mut attempt_record = LoopAttempt {
                        attempt,
                        output: Some(execution.output.clone()),
                        error: execution.failure.clone(),
                        check_passed: None,
                        checkpoint_id: running.as_ref().map(|checkpoint| checkpoint.id.clone()),
                        started_at,
                        finished_at,
                    };
                    let passed = self.check_passed(&attempt_record);
                    attempt_record.check_passed = Some(passed);

                    if checkpointing {
                        let checkpoint = self.agent.make_checkpoint(
                            if passed {
                                AgentCheckpointStatus::Succeeded
                            } else {
                                AgentCheckpointStatus::Failed
                            },
                            attempt,
                            running.as_ref().map(|checkpoint| checkpoint.id.clone()),
                            execution.output.session.as_ref().or(session.as_ref()),
                            &prompt,
                            Some(&execution.output),
                            execution.failure.clone(),
                            Some(passed),
                        );
                        self.agent.save_checkpoint_async(checkpoint.clone()).await?;
                        attempt_record.checkpoint_id = Some(checkpoint.id.clone());
                        last_checkpoint = Some(checkpoint);
                    }

                    attempts.push(attempt_record);
                    completed += 1;
                    last_finished_attempt = attempt;
                    if passed {
                        return Ok(LoopOutcome::Passed {
                            attempts,
                            checkpoint: last_checkpoint,
                        });
                    }
                    if execution.failure.is_some() && self.options.stop_on_run_error {
                        return Ok(LoopOutcome::Failed {
                            attempts,
                            checkpoint: last_checkpoint,
                            reason: LoopFailure::RunError(execution.failure.unwrap_or_default()),
                        });
                    }
                    attempt = attempt.saturating_add(1);
                    if !self.options.retry_delay.is_zero() {
                        tokio::time::sleep(self.options.retry_delay).await;
                    }
                }
                Err(error) => {
                    let message = error.to_string();
                    let mut attempt_record = LoopAttempt {
                        attempt,
                        output: None,
                        error: Some(message.clone()),
                        check_passed: None,
                        checkpoint_id: running.as_ref().map(|checkpoint| checkpoint.id.clone()),
                        started_at,
                        finished_at,
                    };
                    let passed = self.check_passed(&attempt_record);
                    attempt_record.check_passed = Some(passed);

                    if checkpointing {
                        let checkpoint = self.agent.make_checkpoint(
                            if passed {
                                AgentCheckpointStatus::Succeeded
                            } else {
                                AgentCheckpointStatus::Error
                            },
                            attempt,
                            running.as_ref().map(|checkpoint| checkpoint.id.clone()),
                            session.as_ref(),
                            &prompt,
                            None,
                            Some(message.clone()),
                            Some(passed),
                        );
                        self.agent.save_checkpoint_async(checkpoint.clone()).await?;
                        attempt_record.checkpoint_id = Some(checkpoint.id.clone());
                        last_checkpoint = Some(checkpoint);
                    }

                    attempts.push(attempt_record);
                    completed += 1;
                    last_finished_attempt = attempt;
                    if passed {
                        return Ok(LoopOutcome::Passed {
                            attempts,
                            checkpoint: last_checkpoint,
                        });
                    }
                    if self.options.stop_on_run_error {
                        return Ok(LoopOutcome::Failed {
                            attempts,
                            checkpoint: last_checkpoint,
                            reason: LoopFailure::RunError(message),
                        });
                    }
                    attempt = attempt.saturating_add(1);
                    if !self.options.retry_delay.is_zero() {
                        tokio::time::sleep(self.options.retry_delay).await;
                    }
                }
            }
        }

        if checkpointing {
            let checkpoint = self.agent.make_checkpoint(
                AgentCheckpointStatus::Exhausted,
                last_finished_attempt,
                last_checkpoint
                    .as_ref()
                    .map(|checkpoint| checkpoint.id.clone())
                    .or(parent_id),
                session.as_ref(),
                &prompt,
                None,
                Some("attempt limit reached".into()),
                None,
            );
            self.agent.save_checkpoint_async(checkpoint.clone()).await?;
            last_checkpoint = Some(checkpoint);
        }
        Ok(LoopOutcome::Failed {
            attempts,
            checkpoint: last_checkpoint,
            reason: LoopFailure::AttemptsExhausted,
        })
    }
}
