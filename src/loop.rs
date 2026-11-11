//! Checkpointed retry loops.
//!
//! A [`Loop`] saves a running checkpoint, runs one attempt, calls a Rust check
//! function, and either stops or continues the same session. It can drive a
//! configured [`Agent`] (the default) or a raw [`Command`] through
//! [`Loop::with_command`]. Failed attempts are returned as data in
//! [`LoopOutcome`], not printed or surfaced as an error; use
//! [`LoopOutcome::exit_code`] for a process-style success/failure code.
//!
//! Use [`Loop::without_check`] when there is no domain check and success is
//! just "the child exited 0", or [`Loop::run_in_fleet`] to spawn each attempt
//! through a [`Fleet`].

use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime};

use serde::{Deserialize, Serialize};

use crate::agent::{Agent, AgentCheckpoint, AgentCheckpointStatus, AgentOutput};
use crate::instance::InstanceId;
use crate::sessions::SessionRecord;
use crate::{Command, Error, Fleet, Result};

/// Settings for one checkpointed [`Loop`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct LoopOptions {
    /// Maximum attempts in one run/resume cycle.
    pub max_attempts: usize,
    /// Optional wall-clock budget for the whole loop.
    pub max_duration: Option<Duration>,
    /// Delay between attempts.
    pub retry_delay: Duration,
    /// Write running/final checkpoints.
    pub checkpoint: bool,
    /// Continue the previous attempt's session instead of starting fresh.
    pub continue_session: bool,
    /// Stop immediately when the agent cannot be spawned or waited for.
    pub stop_on_run_error: bool,
    /// Session name for the first attempt. A unique name is generated when
    /// unset.
    pub session_name: Option<String>,
}

impl Default for LoopOptions {
    fn default() -> Self {
        Self {
            max_attempts: 3,
            max_duration: None,
            retry_delay: Duration::ZERO,
            checkpoint: true,
            continue_session: true,
            stop_on_run_error: false,
            session_name: None,
        }
    }
}

impl LoopOptions {
    /// Default options.
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the per-cycle attempt budget.
    pub fn max_attempts(mut self, attempts: usize) -> Self {
        self.max_attempts = attempts;
        self
    }

    /// Set the overall wall-clock budget.
    pub fn max_duration(mut self, duration: Duration) -> Self {
        self.max_duration = Some(duration);
        self
    }

    /// Set the delay between attempts.
    pub fn retry_delay(mut self, delay: Duration) -> Self {
        self.retry_delay = delay;
        self
    }

    /// Enable or disable checkpoint writes.
    pub fn checkpoint(mut self, enabled: bool) -> Self {
        self.checkpoint = enabled;
        self
    }

    /// Continue the same session on the next attempt.
    pub fn continue_session(mut self, enabled: bool) -> Self {
        self.continue_session = enabled;
        self
    }

    /// Stop on spawn/wait/session errors instead of retrying them.
    pub fn stop_on_run_error(mut self, enabled: bool) -> Self {
        self.stop_on_run_error = enabled;
        self
    }

    /// Set the session name for the first attempt.
    pub fn session_name(mut self, name: impl Into<String>) -> Self {
        self.session_name = Some(name.into());
        self
    }
}

/// One attempt recorded by a [`Loop`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct LoopAttempt {
    /// Attempt number.
    pub attempt: u32,
    /// Output when the child started and its output could be captured.
    pub output: Option<AgentOutput>,
    /// Spawn/wait/session error, when the attempt produced no output.
    pub error: Option<String>,
    /// Result of the Rust check. `None` when no check was reached.
    pub check_passed: Option<bool>,
    /// The final checkpoint for this attempt, when checkpointing is enabled.
    pub checkpoint_id: Option<String>,
    /// Attempt start time.
    pub started_at: SystemTime,
    /// Attempt end time.
    pub finished_at: SystemTime,
}

impl LoopAttempt {
    /// Whether the check passed.
    pub fn passed(&self) -> bool {
        self.check_passed == Some(true)
    }

    /// The attempt's output, if it produced one.
    pub fn output(&self) -> Option<&AgentOutput> {
        self.output.as_ref()
    }

    /// The attempt's exit code, if it produced one.
    pub fn exit_code(&self) -> Option<i32> {
        self.output.as_ref().and_then(|output| output.code)
    }
}

/// Why a loop stopped without passing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum LoopFailure {
    /// The attempt budget ran out with no passing check.
    AttemptsExhausted,
    /// The loop's wall-clock budget ran out.
    TimedOut,
    /// The agent could not run and `stop_on_run_error` was set.
    RunError(String),
}

/// What a loop returned.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum LoopOutcome {
    /// At least one attempt passed the check.
    Passed {
        /// Every attempt made in this cycle, oldest first.
        attempts: Vec<LoopAttempt>,
        /// The final checkpoint, when checkpointing was enabled.
        checkpoint: Option<AgentCheckpoint>,
    },
    /// No attempt passed.
    Failed {
        /// Every attempt made in this cycle, oldest first.
        attempts: Vec<LoopAttempt>,
        /// The final checkpoint, when checkpointing was enabled.
        checkpoint: Option<AgentCheckpoint>,
        /// Why the loop stopped.
        reason: LoopFailure,
    },
}

impl LoopOutcome {
    /// Whether the loop passed.
    pub fn passed(&self) -> bool {
        matches!(self, Self::Passed { .. })
    }

    /// A process-style exit code: 0 when passed, 1 otherwise.
    ///
    /// Intermediate failed attempts do not change this; only the final result
    /// does.
    pub fn exit_code(&self) -> i32 {
        if self.passed() { 0 } else { 1 }
    }

    /// Attempts in this cycle, oldest first.
    pub fn attempts(&self) -> &[LoopAttempt] {
        match self {
            Self::Passed { attempts, .. } | Self::Failed { attempts, .. } => attempts,
        }
    }

    /// The final checkpoint, when checkpointing was enabled.
    pub fn checkpoint(&self) -> Option<&AgentCheckpoint> {
        match self {
            Self::Passed { checkpoint, .. } | Self::Failed { checkpoint, .. } => {
                checkpoint.as_ref()
            }
        }
    }

    /// The failure reason, when the loop failed.
    pub fn failure(&self) -> Option<&LoopFailure> {
        match self {
            Self::Passed { .. } => None,
            Self::Failed { reason, .. } => Some(reason),
        }
    }

    /// The last attempt made, if any.
    pub fn last_attempt(&self) -> Option<&LoopAttempt> {
        self.attempts().last()
    }
}

/// A checkpointed retry loop: save, run, check, and continue or stop.
///
/// The check is an ordinary Rust closure. It receives the whole attempt, so it
/// can inspect stdout/stderr, the exit code, the session, or the filesystem.
/// Failed attempts are recorded in the history and returned in the outcome;
/// they are never printed by the SDK. Only checkpoint I/O and invalid
/// configuration are returned as `Err`; a failed or exhausted loop is a normal
/// [`LoopOutcome`].
type CheckFn = Box<dyn Fn(&LoopAttempt) -> bool + Send + Sync>;

pub struct Loop {
    agent: Agent,
    options: LoopOptions,
    check: Option<CheckFn>,
}

impl std::fmt::Debug for Loop {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Loop")
            .field("agent", &self.agent)
            .field("options", &self.options)
            .finish_non_exhaustive()
    }
}

impl Loop {
    /// Create a loop around `agent` with the default [`LoopOptions`].
    pub fn new<F>(agent: Agent, check: F) -> Self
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
    /// ultimately reported as a failed [`LoopOutcome`]. This is useful when
    /// there is no domain-specific validation but you still want the loop to
    /// catch I/O, process, and provider failures.
    pub fn without_check(agent: Agent) -> Self {
        Self {
            agent,
            options: LoopOptions::default(),
            check: None,
        }
    }

    /// Create a raw-command loop without a user check.
    pub fn with_command_without_check(command: &Command) -> Self {
        Self::without_check(Agent::new(command))
    }

    /// Create a loop around a raw [`Command`], without constructing an
    /// [`Agent`] first.
    ///
    /// Checkpoints are enabled and named `loop-<id>`; use [`Loop::with_name`]
    /// when the checkpoint identity must be stable across processes.
    pub fn with_command<F>(command: &Command, check: F) -> Self
    where
        F: Fn(&LoopAttempt) -> bool + Send + Sync + 'static,
    {
        Self::new(Agent::new(command), check)
    }

    /// [`Loop::with_command`] with an explicit checkpoint identity.
    pub fn with_command_named<F>(command: &Command, name: impl Into<String>, check: F) -> Self
    where
        F: Fn(&LoopAttempt) -> bool + Send + Sync + 'static,
    {
        Self::new(Agent::new(command).with_name(name), check)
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
    ///
    /// A command-based loop returns the internal agent built from that
    /// command.
    pub fn agent(&self) -> &Agent {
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
    pub fn history(&self) -> Result<Vec<AgentCheckpoint>> {
        self.agent.history()
    }

    /// Start a fresh loop cycle.
    pub fn run(self, prompt: &str) -> Result<LoopOutcome> {
        self.run_inner(prompt.to_string(), None, None)
    }

    /// Start a fresh loop cycle, spawning each attempt through `fleet`.
    pub fn run_in_fleet(self, fleet: &mut Fleet, prompt: &str) -> Result<LoopOutcome> {
        self.run_inner(prompt.to_string(), None, Some(fleet))
    }

    /// Resume from the newest checkpoint and continue until the check passes
    /// or the new attempt budget is exhausted.
    ///
    /// A newest checkpoint that already succeeded returns `Passed` without
    /// running the agent again.
    pub fn resume(self, prompt: &str) -> Result<LoopOutcome> {
        let checkpoint = self
            .agent
            .latest_checkpoint()?
            .ok_or_else(|| Error::InvalidArgs("no checkpoints to resume".into()))?;
        self.resume_from_checkpoint(prompt.to_string(), checkpoint, None)
    }

    /// Resume from the newest checkpoint, spawning attempts through `fleet`.
    pub fn resume_in_fleet(self, fleet: &mut Fleet, prompt: &str) -> Result<LoopOutcome> {
        let checkpoint = self
            .agent
            .latest_checkpoint()?
            .ok_or_else(|| Error::InvalidArgs("no checkpoints to resume".into()))?;
        self.resume_from_checkpoint(prompt.to_string(), checkpoint, Some(fleet))
    }

    /// Resume using the prompt stored in the newest checkpoint.
    pub fn resume_latest(self) -> Result<LoopOutcome> {
        let checkpoint = self
            .agent
            .latest_checkpoint()?
            .ok_or_else(|| Error::InvalidArgs("no checkpoints to resume".into()))?;
        let prompt = checkpoint
            .prompt
            .clone()
            .ok_or_else(|| Error::InvalidArgs("the latest checkpoint has no prompt".into()))?;
        self.resume_from_checkpoint(prompt, checkpoint, None)
    }

    /// Resume using the checkpoint's prompt, spawning attempts through
    /// `fleet`.
    pub fn resume_latest_in_fleet(self, fleet: &mut Fleet) -> Result<LoopOutcome> {
        let checkpoint = self
            .agent
            .latest_checkpoint()?
            .ok_or_else(|| Error::InvalidArgs("no checkpoints to resume".into()))?;
        let prompt = checkpoint
            .prompt
            .clone()
            .ok_or_else(|| Error::InvalidArgs("the latest checkpoint has no prompt".into()))?;
        self.resume_from_checkpoint(prompt, checkpoint, Some(fleet))
    }

    /// Resume from one checkpoint id.
    pub fn resume_from(self, prompt: &str, checkpoint_id: &str) -> Result<LoopOutcome> {
        let checkpoint = self.agent.checkpoints().load(checkpoint_id)?;
        self.resume_from_checkpoint(prompt.to_string(), checkpoint, None)
    }

    /// Resume from one checkpoint id, spawning attempts through `fleet`.
    pub fn resume_from_in_fleet(
        self,
        fleet: &mut Fleet,
        prompt: &str,
        checkpoint_id: &str,
    ) -> Result<LoopOutcome> {
        let checkpoint = self.agent.checkpoints().load(checkpoint_id)?;
        self.resume_from_checkpoint(prompt.to_string(), checkpoint, Some(fleet))
    }

    fn resume_from_checkpoint(
        self,
        prompt: String,
        checkpoint: AgentCheckpoint,
        fleet: Option<&mut Fleet>,
    ) -> Result<LoopOutcome> {
        self.agent.ensure_checkpoint_belongs_to_agent(&checkpoint)?;
        if checkpoint.status == AgentCheckpointStatus::Succeeded {
            return Ok(LoopOutcome::Passed {
                attempts: Vec::new(),
                checkpoint: Some(checkpoint),
            });
        }
        self.run_inner(prompt, Some(checkpoint), fleet)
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

    fn run_inner(
        self,
        prompt: String,
        prior: Option<AgentCheckpoint>,
        mut fleet: Option<&mut Fleet>,
    ) -> Result<LoopOutcome> {
        let store = self.agent.checkpoints();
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
            Some(id) => self.agent.sessions().load(id).ok(),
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
                    let checkpoint = checkpoint(
                        &self.agent,
                        AgentCheckpointStatus::Exhausted,
                        last_finished_attempt,
                        parent_id.take(),
                        session.as_ref(),
                        &prompt,
                        None,
                        Some("loop timed out".into()),
                        None,
                    );
                    store.save(&checkpoint)?;
                    last_checkpoint = Some(checkpoint);
                }
                return Ok(LoopOutcome::Failed {
                    attempts,
                    checkpoint: last_checkpoint,
                    reason: LoopFailure::TimedOut,
                });
            }

            let running = if checkpointing {
                let checkpoint = checkpoint(
                    &self.agent,
                    AgentCheckpointStatus::Running,
                    attempt,
                    parent_id.take(),
                    session.as_ref(),
                    &prompt,
                    None,
                    None,
                    None,
                );
                store.save(&checkpoint)?;
                parent_id = Some(checkpoint.id.clone());
                last_checkpoint = Some(checkpoint.clone());
                Some(checkpoint)
            } else {
                None
            };

            let started_at = SystemTime::now();
            let result = if let Some(fleet) = fleet.as_mut() {
                fleet.run_agent_attempt(
                    &self.agent,
                    &prompt,
                    if self.options.continue_session {
                        session.as_ref()
                    } else {
                        None
                    },
                )
            } else if self.options.continue_session && session.is_some() {
                self.agent.execute(&prompt, session.as_ref(), None)
            } else {
                self.agent.execute(&prompt, None, Some(&loop_session_name))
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
                        let checkpoint = checkpoint(
                            &self.agent,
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
                        store.save(&checkpoint)?;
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
                        std::thread::sleep(self.options.retry_delay);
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
                        let checkpoint = checkpoint(
                            &self.agent,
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
                        store.save(&checkpoint)?;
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
                        std::thread::sleep(self.options.retry_delay);
                    }
                }
            }
        }

        if checkpointing {
            let checkpoint = checkpoint(
                &self.agent,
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
            store.save(&checkpoint)?;
            last_checkpoint = Some(checkpoint);
        }
        Ok(LoopOutcome::Failed {
            attempts,
            checkpoint: last_checkpoint,
            reason: LoopFailure::AttemptsExhausted,
        })
    }
}

#[allow(clippy::too_many_arguments)]
fn checkpoint(
    agent: &Agent,
    status: AgentCheckpointStatus,
    attempt: u32,
    parent_id: Option<String>,
    session: Option<&SessionRecord>,
    prompt: &str,
    output: Option<&AgentOutput>,
    error: Option<String>,
    checked: Option<bool>,
) -> AgentCheckpoint {
    agent.make_checkpoint(
        status, attempt, parent_id, session, prompt, output, error, checked,
    )
}
