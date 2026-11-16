//! Async checkpointed retry loops.
//!
//! [`AsyncLoop::without_check`] treats exit code 0 as success, and
//! [`AsyncLoop::run_in_fleet`] spawns attempts through an [`AsyncFleet`].

use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::time::{Duration, SystemTime};

use tokio::time::Instant;

use super::{AsyncAgent, AsyncFleet};
use crate::agent::{AgentCheckpoint, AgentCheckpointStatus};
use crate::command::Command;
use crate::error::{Error, Result};
use crate::instance::InstanceId;
use crate::r#loop::{
    AttemptEndHook, AttemptStartHook, BackoffFn, LoopAttempt, LoopFailure, LoopOptions,
    LoopOutcome, PromptFn,
};

/// A checkpointed retry loop for async agents.
///
/// Mirrors [`crate::r#loop::Loop`] and can drive either an [`AsyncAgent`] or a raw
/// [`Command`] through [`AsyncLoop::with_command`]. The check is a synchronous
/// Rust closure; it should not block for long because it runs on the async task.
type BoxCheckFuture = Pin<Box<dyn Future<Output = Result<bool>> + Send>>;
type SyncCheck = Box<dyn Fn(&LoopAttempt) -> Result<bool> + Send + Sync>;

enum AsyncCheck {
    Sync(SyncCheck),
    Async(Box<dyn Fn(LoopAttempt) -> BoxCheckFuture + Send + Sync>),
}

pub struct AsyncLoop {
    agent: AsyncAgent,
    options: LoopOptions,
    check: Option<AsyncCheck>,
    prompt_fn: Option<PromptFn>,
    on_start: Option<AttemptStartHook>,
    on_end: Option<AttemptEndHook>,
    backoff: Option<BackoffFn>,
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
            check: Some(AsyncCheck::Sync(Box::new(move |attempt| {
                Ok(check(attempt))
            }))),
            prompt_fn: None,
            on_start: None,
            on_end: None,
            backoff: None,
        }
    }

    /// Create a loop with a fallible synchronous check closure.
    pub fn try_new<F>(agent: AsyncAgent, check: F) -> Self
    where
        F: Fn(&LoopAttempt) -> Result<bool> + Send + Sync + 'static,
    {
        Self {
            agent,
            options: LoopOptions::default(),
            check: Some(AsyncCheck::Sync(Box::new(check))),
            prompt_fn: None,
            on_start: None,
            on_end: None,
            backoff: None,
        }
    }

    /// Create a loop whose check is an async closure.
    ///
    /// The closure receives the attempt by value so it can be awaited.
    pub fn new_async<F, Fut>(agent: AsyncAgent, check: F) -> Self
    where
        F: Fn(LoopAttempt) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<bool>> + Send + 'static,
    {
        Self {
            agent,
            options: LoopOptions::default(),
            check: Some(AsyncCheck::Async(Box::new(move |attempt| {
                Box::pin(check(attempt))
            }))),
            prompt_fn: None,
            on_start: None,
            on_end: None,
            backoff: None,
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
            prompt_fn: None,
            on_start: None,
            on_end: None,
            backoff: None,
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

    /// Derive the next attempt's prompt from the previous attempt.
    pub fn with_prompt_fn<F>(mut self, prompt_fn: F) -> Self
    where
        F: Fn(&LoopAttempt) -> Option<String> + Send + Sync + 'static,
    {
        self.prompt_fn = Some(Box::new(prompt_fn));
        self
    }

    /// Call `hook` with the attempt number before each attempt starts.
    pub fn on_attempt_start<F>(mut self, hook: F) -> Self
    where
        F: Fn(u32) + Send + Sync + 'static,
    {
        self.on_start = Some(Box::new(hook));
        self
    }

    /// Call `hook` after each attempt's final checkpoint is written.
    pub fn on_attempt_end<F>(mut self, hook: F) -> Self
    where
        F: Fn(&LoopAttempt) + Send + Sync + 'static,
    {
        self.on_end = Some(Box::new(hook));
        self
    }

    /// Use a dynamic delay before retrying; overrides [`LoopOptions::retry_delay`].
    pub fn with_backoff<F>(mut self, backoff: F) -> Self
    where
        F: Fn(u32) -> Duration + Send + Sync + 'static,
    {
        self.backoff = Some(Box::new(backoff));
        self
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

    async fn check_passed(&self, attempt: &LoopAttempt) -> Result<bool> {
        match &self.check {
            Some(AsyncCheck::Sync(check)) => check(attempt),
            Some(AsyncCheck::Async(check)) => check(attempt.clone()).await,
            None => Ok(attempt
                .output
                .as_ref()
                .is_some_and(|output| output.success())),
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
        let mut current_prompt = prompt;

        while completed < self.options.max_attempts {
            if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                if checkpointing {
                    let checkpoint = self.agent.make_checkpoint(
                        AgentCheckpointStatus::Exhausted,
                        last_finished_attempt,
                        parent_id.take(),
                        session.as_ref(),
                        &current_prompt,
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
                    &current_prompt,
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

            if let Some(hook) = &self.on_start {
                hook(attempt);
            }
            let started_at = SystemTime::now();
            let result = if let Some(fleet) = fleet.as_mut() {
                fleet
                    .run_agent_attempt(
                        &self.agent,
                        &current_prompt,
                        if self.options.continue_session {
                            session.as_ref()
                        } else {
                            None
                        },
                    )
                    .await
            } else if self.options.continue_session && session.is_some() {
                self.agent
                    .execute(&current_prompt, session.as_ref(), None)
                    .await
            } else {
                self.agent
                    .execute(&current_prompt, None, Some(&loop_session_name))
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
                        check_error: None,
                        checkpoint_id: running.as_ref().map(|checkpoint| checkpoint.id.clone()),
                        started_at,
                        finished_at,
                    };
                    let (passed, check_error) = match self.check_passed(&attempt_record).await {
                        Ok(passed) => (passed, None),
                        Err(error) => (false, Some(error.to_string())),
                    };
                    attempt_record.check_passed = Some(passed);
                    attempt_record.check_error = check_error.clone();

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
                            &current_prompt,
                            Some(&execution.output),
                            execution.failure.clone().or_else(|| check_error.clone()),
                            Some(passed),
                        );
                        self.agent.save_checkpoint_async(checkpoint.clone()).await?;
                        attempt_record.checkpoint_id = Some(checkpoint.id.clone());
                        parent_id = Some(checkpoint.id.clone());
                        last_checkpoint = Some(checkpoint);
                    }

                    if let Some(hook) = &self.on_end {
                        hook(&attempt_record);
                    }
                    let next_prompt = self
                        .prompt_fn
                        .as_ref()
                        .and_then(|prompt_fn| prompt_fn(&attempt_record));
                    attempts.push(attempt_record);
                    completed += 1;
                    last_finished_attempt = attempt;
                    if passed {
                        return Ok(LoopOutcome::Passed {
                            attempts,
                            checkpoint: last_checkpoint,
                        });
                    }
                    if let Some(error) = check_error {
                        return Ok(LoopOutcome::Failed {
                            attempts,
                            checkpoint: last_checkpoint,
                            reason: LoopFailure::CheckError(error),
                        });
                    }
                    if execution.failure.is_some() && self.options.stop_on_run_error {
                        return Ok(LoopOutcome::Failed {
                            attempts,
                            checkpoint: last_checkpoint,
                            reason: LoopFailure::RunError(execution.failure.unwrap_or_default()),
                        });
                    }
                    if let Some(next_prompt) = next_prompt {
                        current_prompt = next_prompt;
                    }
                    let delay = self
                        .backoff
                        .as_ref()
                        .map(|backoff| backoff(attempt))
                        .unwrap_or(self.options.retry_delay);
                    attempt = attempt.saturating_add(1);
                    if !delay.is_zero() {
                        tokio::time::sleep(delay).await;
                    }
                }
                Err(error) => {
                    let message = error.to_string();
                    let mut attempt_record = LoopAttempt {
                        attempt,
                        output: None,
                        error: Some(message.clone()),
                        check_passed: None,
                        check_error: None,
                        checkpoint_id: running.as_ref().map(|checkpoint| checkpoint.id.clone()),
                        started_at,
                        finished_at,
                    };
                    let (passed, check_error) = match self.check_passed(&attempt_record).await {
                        Ok(passed) => (passed, None),
                        Err(error) => (false, Some(error.to_string())),
                    };
                    attempt_record.check_passed = Some(passed);
                    attempt_record.check_error = check_error.clone();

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
                            &current_prompt,
                            None,
                            Some(message.clone()),
                            Some(passed),
                        );
                        self.agent.save_checkpoint_async(checkpoint.clone()).await?;
                        attempt_record.checkpoint_id = Some(checkpoint.id.clone());
                        parent_id = Some(checkpoint.id.clone());
                        last_checkpoint = Some(checkpoint);
                    }

                    if let Some(hook) = &self.on_end {
                        hook(&attempt_record);
                    }
                    let next_prompt = self
                        .prompt_fn
                        .as_ref()
                        .and_then(|prompt_fn| prompt_fn(&attempt_record));
                    attempts.push(attempt_record);
                    completed += 1;
                    last_finished_attempt = attempt;
                    if passed {
                        return Ok(LoopOutcome::Passed {
                            attempts,
                            checkpoint: last_checkpoint,
                        });
                    }
                    if let Some(error) = check_error {
                        return Ok(LoopOutcome::Failed {
                            attempts,
                            checkpoint: last_checkpoint,
                            reason: LoopFailure::CheckError(error),
                        });
                    }
                    if self.options.stop_on_run_error {
                        return Ok(LoopOutcome::Failed {
                            attempts,
                            checkpoint: last_checkpoint,
                            reason: LoopFailure::RunError(message),
                        });
                    }
                    if let Some(next_prompt) = next_prompt {
                        current_prompt = next_prompt;
                    }
                    let delay = self
                        .backoff
                        .as_ref()
                        .map(|backoff| backoff(attempt))
                        .unwrap_or(self.options.retry_delay);
                    attempt = attempt.saturating_add(1);
                    if !delay.is_zero() {
                        tokio::time::sleep(delay).await;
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
                &current_prompt,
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
