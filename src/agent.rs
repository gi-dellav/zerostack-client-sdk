//! Configured agents and durable checkpoints.
//!
//! An [`Agent`] is a reusable wrapper around a [`Command`]: it owns the
//! per-run options, gives the run an identity, and records every attempt as an
//! [`AgentCheckpoint`] so a later process can inspect the history or resume
//! the same session.
//!
//! Checkpoints use only the dependencies already required by the SDK. They are
//! plain JSON files under `<data-dir>/agent-checkpoints/<agent>/`, written with
//! mode 0600 on Unix. Session files remain owned by zerostack; a checkpoint
//! stores the correlated session id, not a copy of the transcript.
//!
//! The retry loop built on these pieces lives in the crate's `loop` module.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

use crate::instance::InstanceId;
use crate::r#loop::{Loop, LoopAttempt, LoopOutcome};
use crate::sessions::{SessionRecord, SessionStore, data_dir, data_dir_for_command};
use crate::command::Command;
use crate::error::{Error, Result};
use crate::fleet::Fleet;
use crate::run::{Run, RunOptions, SessionOutput};
use crate::system_prompt::SystemPrompt;

/// Current on-disk checkpoint schema.
pub const AGENT_CHECKPOINT_VERSION: u32 = 1;

/// Token and cost usage for one agent turn.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Usage {
    /// Input tokens consumed by the turn.
    pub input_tokens: u64,
    /// Output tokens produced by the turn.
    pub output_tokens: u64,
    /// Input tokens served from the provider cache.
    pub cached_input_tokens: u64,
    /// Input tokens written to the provider cache.
    pub cache_creation_input_tokens: u64,
    /// Cost in USD, when zerostack reported one.
    pub cost_usd: f64,
}

impl Usage {
    /// Usage from a session record's cumulative totals.
    pub fn from_session(session: &SessionRecord) -> Self {
        Self {
            input_tokens: session.total_input_tokens,
            output_tokens: session.total_output_tokens,
            cached_input_tokens: session.total_cached_input_tokens,
            cache_creation_input_tokens: session.total_cache_creation_input_tokens,
            cost_usd: session.total_cost,
        }
    }

    /// The difference between two cumulative session snapshots.
    pub fn delta(before: Option<&SessionRecord>, after: Option<&SessionRecord>) -> Self {
        let before = before.map(Self::from_session).unwrap_or_default();
        let after = after.map(Self::from_session).unwrap_or_default();
        Self {
            input_tokens: after.input_tokens.saturating_sub(before.input_tokens),
            output_tokens: after.output_tokens.saturating_sub(before.output_tokens),
            cached_input_tokens: after
                .cached_input_tokens
                .saturating_sub(before.cached_input_tokens),
            cache_creation_input_tokens: after
                .cache_creation_input_tokens
                .saturating_sub(before.cache_creation_input_tokens),
            cost_usd: (after.cost_usd - before.cost_usd).max(0.0),
        }
    }

    /// Input plus output tokens.
    pub fn total_tokens(&self) -> u64 {
        self.input_tokens.saturating_add(self.output_tokens)
    }

    /// Whether every counter is zero.
    pub fn is_zero(&self) -> bool {
        self.input_tokens == 0
            && self.output_tokens == 0
            && self.cached_input_tokens == 0
            && self.cache_creation_input_tokens == 0
            && self.cost_usd == 0.0
    }
}

/// What one configured agent run produced.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct AgentOutput {
    /// Response text: stdout with trailing whitespace trimmed.
    pub text: String,
    /// Raw stdout.
    pub stdout: String,
    /// Raw stderr.
    pub stderr: String,
    /// Process exit code, or `None` when it was signalled.
    pub code: Option<i32>,
    /// At least one stream hit the capture cap or the drain timed out.
    pub truncated: bool,
    /// The updated session, when zerostack wrote one.
    pub session: Option<SessionRecord>,
    /// Usage for this turn, not the session's cumulative total.
    pub usage: Usage,
}

impl AgentOutput {
    /// Whether the child exited successfully.
    pub fn success(&self) -> bool {
        self.code == Some(0)
    }

    /// The updated session id, when there is one.
    pub fn session_id(&self) -> Option<&str> {
        self.session.as_ref().map(|session| session.id.as_str())
    }

    pub(crate) fn from_session_output(
        output: SessionOutput,
        before: Option<&SessionRecord>,
    ) -> Self {
        let usage = Usage::delta(before, output.session.as_ref());
        Self {
            text: output.output.text,
            stdout: output.output.stdout,
            stderr: output.output.stderr,
            code: output.output.code,
            truncated: output.output.truncated,
            session: output.session,
            usage,
        }
    }
}

/// Lifecycle of one checkpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum AgentCheckpointStatus {
    /// Saved before an attempt; a process crash can leave this as the latest.
    Running,
    /// The attempt finished and its check (when present) passed.
    Succeeded,
    /// The attempt finished but its check did not pass.
    Failed,
    /// Spawning, waiting, or session correlation failed.
    Error,
    /// The loop gave up because of its attempt or time budget.
    Exhausted,
}

impl AgentCheckpointStatus {
    /// Whether this checkpoint ended an attempt.
    pub fn is_terminal(self) -> bool {
        !matches!(self, Self::Running)
    }
}

/// One persisted snapshot of an agent attempt.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct AgentCheckpoint {
    /// On-disk schema version.
    pub version: u32,
    /// Unique checkpoint id.
    pub id: String,
    /// The checkpoint this one follows, when any.
    pub parent_id: Option<String>,
    /// Agent name that produced it.
    pub agent: String,
    /// Checkpoint state.
    pub status: AgentCheckpointStatus,
    /// Attempt number within the agent's history.
    pub attempt: u32,
    /// Session id used by the attempt.
    pub session_id: Option<String>,
    /// Session name, when known.
    pub session_name: Option<String>,
    /// Prompt used by the attempt.
    pub prompt: Option<String>,
    /// Response text, when the attempt produced one.
    pub text: Option<String>,
    /// Per-turn usage.
    pub usage: Usage,
    /// Process exit code, when the attempt produced one.
    pub exit_code: Option<i32>,
    /// A process-level failure message. Check failures are represented by
    /// [`AgentCheckpointStatus::Failed`] instead.
    pub error: Option<String>,
    /// Whether the loop check passed; `None` outside a loop.
    pub checked: Option<bool>,
    /// When the snapshot was written.
    pub created_at: SystemTime,
    /// Alias of `created_at`, kept for readable history output.
    pub updated_at: SystemTime,
}

impl AgentCheckpoint {
    /// Whether this checkpoint records a successful attempt.
    pub fn succeeded(&self) -> bool {
        self.status == AgentCheckpointStatus::Succeeded
    }

    /// The session this checkpoint can continue, if one was correlated.
    pub fn session_id(&self) -> Option<&str> {
        self.session_id.as_deref()
    }
}

/// Storage for agent checkpoints.
///
/// [`AgentCheckpoints`] is the default JSON filesystem implementation. Implement
/// this trait to keep checkpoints in a database, object store, or in-memory test
/// fixture.
pub trait CheckpointStore: Send + Sync + std::fmt::Debug {
    /// Write a checkpoint atomically where the backend supports it.
    fn save(&self, checkpoint: &AgentCheckpoint) -> Result<()>;
    /// Load one checkpoint by exact id.
    fn load(&self, id: &str) -> Result<AgentCheckpoint>;
    /// Every readable checkpoint, newest first.
    fn history(&self) -> Result<Vec<AgentCheckpoint>>;
    /// The newest checkpoint, if any.
    fn latest(&self) -> Result<Option<AgentCheckpoint>> {
        Ok(self.history()?.into_iter().next())
    }
    /// Remove one checkpoint.
    fn delete(&self, id: &str) -> Result<()>;
    /// Remove every checkpoint visible to this store.
    fn clear(&self) -> Result<()>;
}

/// A JSON checkpoint directory for one agent.
///
/// The directory is the agent's own; the agent name also lives inside each
/// checkpoint, so a directory can be moved or inspected independently.
/// Checkpoints contain the prompt and response text, so treat the directory as
/// sensitive even though files are created with mode 0600 on Unix.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct AgentCheckpoints {
    dir: PathBuf,
}

impl AgentCheckpoints {
    /// `<data-dir>/agent-checkpoints/<agent-key>`, where the key is derived
    /// from `agent`.
    pub fn discover(agent: &str) -> Self {
        Self {
            dir: data_dir().join("agent-checkpoints").join(agent_key(agent)),
        }
    }

    /// Resolve the data directory from a child command, then key it by agent.
    pub fn for_command(command: &Command, agent: &str) -> Self {
        Self {
            dir: data_dir_for_command(command)
                .join("agent-checkpoints")
                .join(agent_key(agent)),
        }
    }

    /// Use `dir` verbatim for this agent's checkpoints.
    pub fn at(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    /// The directory scanned.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn checkpoint_path(&self, id: &str) -> Result<PathBuf> {
        if !crate::path::is_safe_component(id) {
            return Err(Error::InvalidArgs(format!(
                "invalid checkpoint id {id:?}: must be a single filename component"
            )));
        }
        Ok(self.dir.join(format!("{id}.json")))
    }

    fn ensure_dir(&self) -> Result<()> {
        if self.dir.exists() {
            return Ok(());
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            let mut builder = std::fs::DirBuilder::new();
            builder.recursive(true).mode(0o700);
            builder.create(&self.dir)?;
        }
        #[cfg(not(unix))]
        std::fs::create_dir_all(&self.dir)?;
        Ok(())
    }

    /// Write a checkpoint atomically.
    ///
    /// New checkpoint ids are expected; saving two checkpoints with the same
    /// id is last-writer-wins.
    pub fn save(&self, checkpoint: &AgentCheckpoint) -> Result<()> {
        self.ensure_dir()?;
        let path = self.checkpoint_path(&checkpoint.id)?;
        let tmp = self
            .dir
            .join(format!(".{}.tmp-{}", checkpoint.id, InstanceId::new()));
        let json = serde_json::to_vec_pretty(checkpoint)
            .map_err(|e| Error::Protocol(format!("cannot serialize agent checkpoint: {e}")))?;

        let write = || -> Result<()> {
            use std::io::Write;
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let mut file = options.open(&tmp)?;
            file.write_all(&json)?;
            file.write_all(b"\n")?;
            file.sync_all()?;
            Ok(())
        };
        if let Err(e) = write().and_then(|()| std::fs::rename(&tmp, &path).map_err(Error::Io)) {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
        Ok(())
    }

    /// Load one checkpoint by exact id.
    pub fn load(&self, id: &str) -> Result<AgentCheckpoint> {
        let path = self.checkpoint_path(id)?;
        if !std::fs::symlink_metadata(&path)?.file_type().is_file() {
            return Err(Error::Protocol(format!(
                "checkpoint {} is not a regular file",
                path.display()
            )));
        }
        let json = std::fs::read_to_string(&path)?;
        let checkpoint: AgentCheckpoint = serde_json::from_str(&json).map_err(|e| {
            Error::Protocol(format!("checkpoint {} is unreadable: {e}", path.display()))
        })?;
        if checkpoint.id != id {
            return Err(Error::Protocol(format!(
                "checkpoint {} contains id {:?}",
                path.display(),
                checkpoint.id
            )));
        }
        Ok(checkpoint)
    }

    /// Every readable checkpoint, newest first.
    pub fn history(&self) -> Result<Vec<AgentCheckpoint>> {
        let entries = match std::fs::read_dir(&self.dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(Error::Io(e)),
        };
        let mut checkpoints = Vec::new();
        for entry in entries {
            let entry = entry?;
            if !entry.file_type()?.is_file() {
                continue;
            }
            let path = entry.path();
            if path.extension().is_none_or(|extension| extension != "json") {
                continue;
            }
            let mtime = entry
                .metadata()
                .and_then(|metadata| metadata.modified())
                .unwrap_or(SystemTime::UNIX_EPOCH);
            let json = match std::fs::read_to_string(&path) {
                Ok(json) => json,
                Err(e) => {
                    log::warn!("skipping {}: {e}", path.display());
                    continue;
                }
            };
            match serde_json::from_str::<AgentCheckpoint>(&json) {
                Ok(checkpoint) => checkpoints.push((mtime, checkpoint)),
                Err(e) => log::warn!("skipping {}: {e}", path.display()),
            }
        }
        checkpoints.sort_by(|(a_mtime, a), (b_mtime, b)| {
            b_mtime
                .cmp(a_mtime)
                .then_with(|| b.created_at.cmp(&a.created_at))
                .then_with(|| b.id.cmp(&a.id))
        });
        Ok(checkpoints
            .into_iter()
            .map(|(_, checkpoint)| checkpoint)
            .collect())
    }

    /// The newest checkpoint, if any.
    pub fn latest(&self) -> Result<Option<AgentCheckpoint>> {
        Ok(self.history()?.into_iter().next())
    }

    /// Remove one checkpoint.
    pub fn delete(&self, id: &str) -> Result<()> {
        match std::fs::remove_file(self.checkpoint_path(id)?) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(Error::Io(e)),
        }
    }

    /// Remove every checkpoint in this directory.
    pub fn clear(&self) -> Result<()> {
        let entries = match std::fs::read_dir(&self.dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(Error::Io(e)),
        };
        for entry in entries {
            let entry = entry?;
            let path = entry.path();
            if path
                .extension()
                .is_some_and(|extension| extension == "json")
            {
                std::fs::remove_file(path)?;
            }
        }
        Ok(())
    }
}

impl CheckpointStore for AgentCheckpoints {
    fn save(&self, checkpoint: &AgentCheckpoint) -> Result<()> {
        AgentCheckpoints::save(self, checkpoint)
    }

    fn load(&self, id: &str) -> Result<AgentCheckpoint> {
        AgentCheckpoints::load(self, id)
    }

    fn history(&self) -> Result<Vec<AgentCheckpoint>> {
        AgentCheckpoints::history(self)
    }

    fn latest(&self) -> Result<Option<AgentCheckpoint>> {
        AgentCheckpoints::latest(self)
    }

    fn delete(&self, id: &str) -> Result<()> {
        AgentCheckpoints::delete(self, id)
    }

    fn clear(&self) -> Result<()> {
        AgentCheckpoints::clear(self)
    }
}

/// A reusable, checkpointed agent.
///
/// The command must not use `--no-session` while checkpoints are enabled:
/// without a session there is nothing to resume. Call
/// [`Agent::without_checkpoints`] for ephemeral use.
///
/// `Agent` is `Clone` and serializable. Serialization round-trips the command,
/// name, run options, and checkpoint settings; as with [`Command`], the child
/// environment (and therefore provider API keys) is intentionally not
/// serialized, and secret argument values are redacted. Re-supply credentials
/// after deserializing before running a provider-backed agent. `Copy` is not
/// possible because the command and name own data.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Agent {
    command: Command,
    name: String,
    options: RunOptions,
    checkpoint_dir: Option<PathBuf>,
    checkpoints_enabled: bool,
    #[serde(skip)]
    checkpoint_store: Option<Arc<dyn CheckpointStore>>,
    #[serde(skip)]
    session_store: Option<SessionStore>,
}

impl Agent {
    /// Create an agent with a unique, stable-for-this-process name.
    pub fn new(command: &Command) -> Self {
        Self {
            command: command.clone(),
            name: format!("agent-{}", InstanceId::new()),
            options: RunOptions::default(),
            checkpoint_dir: None,
            checkpoints_enabled: true,
            checkpoint_store: None,
            session_store: None,
        }
    }

    /// Replace the default per-run options.
    pub fn with_options(mut self, options: RunOptions) -> Self {
        self.options = options;
        self
    }

    /// Give the agent a name for checkpoint lookup and history.
    pub fn with_name(mut self, name: impl Into<String>) -> Self {
        self.name = name.into();
        self
    }

    /// Select the system prompt by ID for every run of this agent.
    ///
    /// A zerostack prompt is an ID, not prompt text: the ID names a `.md` file
    /// whose contents become the system prompt. The ID is resolved through the
    /// prompt precedence chain (compiled-in prompts, the global data dir,
    /// `data/prompts/`, `.zerostack/prompts/`, then any
    /// [`Command::prompts_dir`] directory), with a later directory winning for
    /// a same-named prompt.
    ///
    /// [`SystemPrompt`] lists every prompt shipped with zerostack;
    /// [`SystemPrompt::Generic`] carries any other ID, including a user-defined
    /// file. An unknown ID makes zerostack exit with `unknown prompt` before
    /// calling the model.
    ///
    /// This delegates to [`Command::system_prompt`] on the agent's base
    /// command, so it replaces any prompt selected earlier.
    pub fn with_system_prompt(mut self, prompt: SystemPrompt) -> Self {
        self.command = self.command.clone().system_prompt(prompt);
        self
    }

    /// Use an explicit checkpoint directory for this agent.
    pub fn with_checkpoints(mut self, dir: impl Into<PathBuf>) -> Self {
        self.checkpoint_dir = Some(dir.into());
        self.checkpoints_enabled = true;
        self.checkpoint_store = None;
        self
    }

    /// Use a custom checkpoint backend.
    ///
    /// The store is not serialized; re-supply it after deserializing an agent.
    pub fn with_checkpoint_store(mut self, store: Arc<dyn CheckpointStore>) -> Self {
        self.checkpoint_store = Some(store);
        self.checkpoints_enabled = true;
        self
    }

    /// Disable checkpoint writes while keeping the rest of the agent API.
    pub fn without_checkpoints(mut self) -> Self {
        self.checkpoints_enabled = false;
        self
    }

    /// This agent's name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The base command, without per-run prompt/session mutation.
    pub fn command(&self) -> &Command {
        &self.command
    }

    /// The default per-run options.
    pub fn options(&self) -> &RunOptions {
        &self.options
    }

    /// Whether checkpoint writes are enabled.
    pub fn checkpoints_enabled(&self) -> bool {
        self.checkpoints_enabled
    }

    /// The filesystem checkpoint store this agent would use.
    ///
    /// When [`Agent::with_checkpoint_store`] is configured, internal operations
    /// use that store instead; use [`Agent::checkpoint_store`] to reach it.
    pub fn checkpoints(&self) -> AgentCheckpoints {
        match &self.checkpoint_dir {
            Some(dir) => AgentCheckpoints::at(dir),
            None => AgentCheckpoints::for_command(&self.command, &self.name),
        }
    }

    /// The checkpoint backend this agent uses.
    pub fn checkpoint_store(&self) -> Arc<dyn CheckpointStore> {
        match &self.checkpoint_store {
            Some(store) => Arc::clone(store),
            None => Arc::new(self.checkpoints()),
        }
    }

    /// Use a custom session store for lookup, resume, and correlation.
    ///
    /// The store is not serialized; re-supply it after deserializing an agent.
    pub fn with_session_store(mut self, store: SessionStore) -> Self {
        self.session_store = Some(store);
        self
    }

    /// The session store used by this agent.
    ///
    /// An explicit store wins over one configured in [`RunOptions`], which in
    /// turn wins over the command's child environment.
    pub fn sessions(&self) -> SessionStore {
        self.session_store
            .clone()
            .or_else(|| self.options.session_store.clone())
            .unwrap_or_else(|| SessionStore::for_command(&self.command))
    }

    /// Load a session by exact id or by an id prefix/name.
    pub fn load_session(&self, id_or_name: &str) -> Result<Option<SessionRecord>> {
        self.sessions().load_matching(id_or_name)
    }

    /// The most recently updated session for this agent's data directory.
    pub fn latest_session(&self) -> Result<Option<SessionRecord>> {
        self.sessions().latest()
    }

    /// Run one prompt and save the resulting checkpoint.
    ///
    /// Starts a new session unless the base command already selects one with
    /// `--session` or `--continue`.
    pub fn run(&self, prompt: &str) -> Result<AgentOutput> {
        self.ensure_sessions()?;
        let previous = self.resolve_prior_session()?;
        let (attempt, parent_id) = self.next_checkpoint_position()?;
        self.run_once(prompt, previous, attempt, parent_id)
    }

    /// Continue a session that was already loaded.
    ///
    /// This is the "load once, continue many times" form: it does not resolve
    /// the session again through the store.
    pub fn run_continuing(&self, session: &SessionRecord, prompt: &str) -> Result<AgentOutput> {
        self.ensure_sessions()?;
        let (attempt, parent_id) = self.next_checkpoint_position()?;
        self.run_once(prompt, Some(session.clone()), attempt, parent_id)
    }

    /// Load a session by id/name and continue it.
    pub fn continue_session(&self, id_or_name: &str, prompt: &str) -> Result<AgentOutput> {
        let session = self
            .load_session(id_or_name)?
            .ok_or_else(|| Error::InvalidArgs(format!("no session matches {id_or_name:?}")))?;
        self.run_continuing(&session, prompt)
    }

    /// Continue the most recently updated session.
    pub fn continue_latest(&self, prompt: &str) -> Result<AgentOutput> {
        let session = self
            .latest_session()?
            .ok_or_else(|| Error::InvalidArgs("no sessions to continue".into()))?;
        self.run_continuing(&session, prompt)
    }

    /// Resume from a checkpoint, using its session and next attempt number.
    pub fn resume(&self, checkpoint: &AgentCheckpoint, prompt: &str) -> Result<AgentOutput> {
        self.ensure_sessions()?;
        self.ensure_checkpoint_belongs_to_agent(checkpoint)?;
        let previous = match checkpoint.session_id() {
            Some(id) => Some(self.sessions().load(id)?),
            None => None,
        };
        let attempt = if checkpoint.status == AgentCheckpointStatus::Running {
            checkpoint.attempt
        } else {
            checkpoint.attempt.saturating_add(1)
        };
        self.run_once(prompt, previous, attempt, Some(checkpoint.id.clone()))
    }

    /// Resume from the newest checkpoint for this agent.
    pub fn resume_latest(&self, prompt: &str) -> Result<AgentOutput> {
        let checkpoint = self
            .latest_checkpoint()?
            .ok_or_else(|| Error::InvalidArgs("no checkpoints to resume".into()))?;
        self.resume(&checkpoint, prompt)
    }

    /// Resume from one checkpoint id.
    pub fn resume_from(&self, checkpoint_id: &str, prompt: &str) -> Result<AgentOutput> {
        let checkpoint = self.checkpoint_store().load(checkpoint_id)?;
        self.resume(&checkpoint, prompt)
    }

    /// Every checkpoint for this agent, newest first.
    ///
    /// A custom checkpoint directory can contain several agents; entries whose
    /// stored `agent` name does not match are ignored.
    pub fn history(&self) -> Result<Vec<AgentCheckpoint>> {
        Ok(self
            .checkpoint_store()
            .history()?
            .into_iter()
            .filter(|checkpoint| checkpoint.agent == self.name)
            .collect())
    }

    /// The newest checkpoint for this agent.
    pub fn latest_checkpoint(&self) -> Result<Option<AgentCheckpoint>> {
        Ok(self.history()?.into_iter().next())
    }

    /// Persist a checkpoint through this agent's store.
    pub fn save_checkpoint(&self, checkpoint: &AgentCheckpoint) -> Result<()> {
        self.checkpoint_store().save(checkpoint)
    }

    /// Run the agent until `check` passes, continuing the same session between
    /// attempts.
    pub fn run_loop<F>(&self, prompt: &str, check: F) -> Result<LoopOutcome>
    where
        F: Fn(&LoopAttempt) -> bool + Send + Sync + 'static,
    {
        Loop::new(self.clone(), check).run(prompt)
    }

    /// Run the agent with a fallible check closure.
    pub fn try_run_loop<F>(&self, prompt: &str, check: F) -> Result<LoopOutcome>
    where
        F: Fn(&LoopAttempt) -> Result<bool> + Send + Sync + 'static,
    {
        Loop::try_new(self.clone(), check).run(prompt)
    }

    /// Run one attempt through a [`Fleet`], so the process is tracked and
    /// observable through the fleet's status events.
    pub fn run_in_fleet(&self, fleet: &mut Fleet, prompt: &str) -> Result<AgentOutput> {
        fleet.run_agent(self, prompt)
    }

    /// Run the checkpoint loop without a domain-specific check.
    ///
    /// Attempts pass on exit code 0; I/O, process, timeout, and non-zero-exit
    /// failures are retried and reported as a failed [`LoopOutcome`].
    pub fn run_loop_without_check(&self, prompt: &str) -> Result<LoopOutcome> {
        Loop::without_check(self.clone()).run(prompt)
    }

    pub(crate) fn ensure_sessions(&self) -> Result<()> {
        if self.checkpoints_enabled && self.command.has_flag("--no-session") {
            return Err(Error::InvalidArgs(
                "Agent checkpoints need session persistence; remove `--no-session` or call `without_checkpoints`".into(),
            ));
        }
        Ok(())
    }

    /// Per-run options with this agent's explicit session store filled in.
    ///
    /// A store already present in [`RunOptions`] is kept; otherwise the
    /// agent's [`Agent::with_session_store`] value is used. The resulting
    /// options are shared by the sync and async execution paths.
    pub(crate) fn execution_options(&self) -> RunOptions {
        let mut options = self.options.clone();
        if options.session_store.is_none() {
            options.session_store = self.session_store.clone();
        }
        options
    }

    pub(crate) fn ensure_checkpoint_belongs_to_agent(
        &self,
        checkpoint: &AgentCheckpoint,
    ) -> Result<()> {
        if checkpoint.agent != self.name {
            return Err(Error::InvalidArgs(format!(
                "checkpoint {} belongs to agent {:?}, not {:?}",
                checkpoint.id, checkpoint.agent, self.name
            )));
        }
        Ok(())
    }

    pub(crate) fn resolve_prior_session(&self) -> Result<Option<SessionRecord>> {
        let store = self.sessions();
        if let Some(value) = self.command.session_value() {
            let prefix = value
                .to_str()
                .ok_or_else(|| Error::InvalidArgs("--session value is not valid UTF-8".into()))?;
            return store.load_matching(prefix);
        }
        if self.command.has_flag("--continue") {
            return store.latest();
        }
        Ok(None)
    }

    pub(crate) fn next_checkpoint_position(&self) -> Result<(u32, Option<String>)> {
        if !self.checkpoints_enabled {
            return Ok((1, None));
        }
        match self.latest_checkpoint()? {
            Some(checkpoint) => Ok((checkpoint.attempt.saturating_add(1), Some(checkpoint.id))),
            None => Ok((1, None)),
        }
    }

    fn run_once(
        &self,
        prompt: &str,
        previous: Option<SessionRecord>,
        attempt: u32,
        parent_id: Option<String>,
    ) -> Result<AgentOutput> {
        let running_id = if self.checkpoints_enabled {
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
            self.checkpoint_store().save(&checkpoint)?;
            Some(checkpoint.id)
        } else {
            None
        };

        let execution = self.execute(prompt, previous.as_ref(), None);

        match execution {
            Ok(execution) => {
                let error = execution.failure.clone();
                let status = if error.is_some() {
                    AgentCheckpointStatus::Error
                } else {
                    AgentCheckpointStatus::Succeeded
                };
                if self.checkpoints_enabled {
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
                    self.checkpoint_store().save(&checkpoint)?;
                }
                if error.is_some() {
                    Err(exit_error(&execution.output))
                } else {
                    Ok(execution.output)
                }
            }
            Err(error) => {
                if self.checkpoints_enabled {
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
                    self.checkpoint_store().save(&checkpoint)?;
                }
                Err(error)
            }
        }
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
        let now = SystemTime::now();
        AgentCheckpoint {
            version: AGENT_CHECKPOINT_VERSION,
            id: InstanceId::new().to_string(),
            parent_id,
            agent: self.name.clone(),
            status,
            attempt,
            session_id: output
                .and_then(|output| output.session_id().map(str::to_owned))
                .or_else(|| session.map(|session| session.id.clone())),
            session_name: output
                .and_then(|output| output.session.as_ref())
                .or(session)
                .map(|session| session.name.clone())
                .filter(|name| !name.is_empty()),
            prompt: Some(prompt.to_string()),
            text: output.map(|output| output.text.clone()),
            usage: output.map(|output| output.usage).unwrap_or_default(),
            exit_code: output.and_then(|output| output.code),
            error,
            checked,
            created_at: now,
            updated_at: now,
        }
    }

    pub(crate) fn command_for_attempt(
        &self,
        prompt: &str,
        previous: Option<&SessionRecord>,
    ) -> Command {
        let mut command = self.command.clone().print().message(prompt);
        if let Some(previous) = previous {
            command = command.resume_session(previous);
        }
        command
    }

    pub(crate) fn execute(
        &self,
        prompt: &str,
        previous: Option<&SessionRecord>,
        session_name: Option<&str>,
    ) -> Result<AgentExecution> {
        let mut command = self.command.clone();
        let mut options = self.execution_options();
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
                .unwrap_or_else(|| format!("{}-{}", self.name, InstanceId::new()));
            options.spawn.session_name = Some(name);
        }

        let output = Run::print_session_allow_failure_with_options(&command, prompt, &options)?;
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

pub(crate) struct AgentExecution {
    pub(crate) output: AgentOutput,
    pub(crate) failure: Option<String>,
}

pub(crate) fn exit_error(output: &AgentOutput) -> Error {
    Error::Exit {
        code: output.code,
        stderr_tail: crate::run::tail(&output.stderr),
    }
}

fn agent_key(name: &str) -> String {
    if crate::path::is_safe_component(name) && name.len() <= 64 {
        return name.to_string();
    }
    let mut hasher = DefaultHasher::new();
    name.hash(&mut hasher);
    format!("agent-{:016x}", hasher.finish())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn usage_delta_is_not_cumulative() {
        let before = SessionRecord {
            total_input_tokens: 10,
            total_output_tokens: 4,
            total_cached_input_tokens: 2,
            total_cache_creation_input_tokens: 1,
            total_cost: 0.25,
            ..SessionRecord::default()
        };
        let after = SessionRecord {
            total_input_tokens: 17,
            total_output_tokens: 9,
            total_cached_input_tokens: 5,
            total_cache_creation_input_tokens: 1,
            total_cost: 0.40,
            ..SessionRecord::default()
        };
        let usage = Usage::delta(Some(&before), Some(&after));
        assert_eq!(usage.input_tokens, 7);
        assert_eq!(usage.output_tokens, 5);
        assert_eq!(usage.cached_input_tokens, 3);
        assert_eq!(usage.cache_creation_input_tokens, 0);
        assert!((usage.cost_usd - 0.15).abs() < f64::EPSILON);
    }

    #[test]
    fn agent_serde_roundtrips_without_child_environment() {
        let command = Command::from_program("/usr/bin/zerostack")
            .data_dir("/tmp/zs-data")
            .env("SECRET_TOKEN", "do-not-serialize");
        let agent = Agent::new(&command)
            .with_name("reviewer")
            .with_options(RunOptions::default().timeout(Duration::from_secs(10)))
            .with_checkpoints("/tmp/checkpoints");

        let json = serde_json::to_string(&agent).unwrap();
        assert!(!json.contains("do-not-serialize"), "{json}");
        let back: Agent = serde_json::from_str(&json).unwrap();
        assert_eq!(back.name(), "reviewer");
        assert_eq!(back.command().program(), Path::new("/usr/bin/zerostack"));
        assert_eq!(back.options().timeout, Duration::from_secs(10));
        assert!(back.checkpoints_enabled());
        assert_eq!(back.checkpoints().dir(), Path::new("/tmp/checkpoints"));
    }

    #[test]
    fn agent_key_is_deterministic_and_safe() {
        assert_eq!(agent_key("reviewer"), "reviewer");
        assert_eq!(agent_key("a/b"), agent_key("a/b"));
        assert_ne!(agent_key("a/b"), agent_key("a\\b"));
        assert!(crate::path::is_safe_component(&agent_key("a/b")));
    }

    #[test]
    fn with_system_prompt_selects_the_command_prompt() {
        let agent = Agent::new(&Command::from_program("/usr/bin/zerostack"))
            .with_system_prompt(SystemPrompt::Ask);
        assert!(
            agent
                .command()
                .redacted_argv()
                .contains(&"--load-prompt=ask".to_string())
        );

        let agent = agent.with_system_prompt(SystemPrompt::Generic("mine".into()));
        assert!(
            agent
                .command()
                .redacted_argv()
                .contains(&"--load-prompt=mine".to_string())
        );
    }

    #[test]
    fn checkpoint_store_roundtrips_and_history_is_newest_first() {
        let dir = std::env::temp_dir().join(format!("zs-agent-cp-{}", InstanceId::new()));
        let store = AgentCheckpoints::at(&dir);
        let agent = Agent::new(&Command::from_program("/usr/bin/zerostack"));
        let mut first = agent.make_checkpoint(
            AgentCheckpointStatus::Running,
            1,
            None,
            None,
            "one",
            None,
            None,
            None,
        );
        first.created_at = SystemTime::UNIX_EPOCH + Duration::from_secs(1);
        let mut second = first.clone();
        second.id = InstanceId::new().to_string();
        second.status = AgentCheckpointStatus::Succeeded;
        second.created_at = SystemTime::UNIX_EPOCH + Duration::from_secs(2);
        store.save(&first).unwrap();
        store.save(&second).unwrap();
        let history = store.history().unwrap();
        assert_eq!(history.len(), 2);
        assert_eq!(history[0].id, second.id);
        assert_eq!(
            store.load(&first.id).unwrap().status,
            AgentCheckpointStatus::Running
        );
        store.clear().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn checkpoint_ids_cannot_escape_the_store() {
        let store = AgentCheckpoints::at("/tmp/agent-checkpoints");
        let err = store.load("../escape").unwrap_err();
        assert!(matches!(err, Error::InvalidArgs(_)), "{err}");
    }

    #[test]
    fn usage_delta_handles_missing_snapshots_and_regressions() {
        let zero = Usage::delta(None, None);
        assert!(zero.is_zero());
        assert_eq!(zero.total_tokens(), 0);

        let after = SessionRecord {
            total_input_tokens: 5,
            total_output_tokens: 3,
            total_cost: 0.5,
            ..SessionRecord::default()
        };
        let usage = Usage::delta(None, Some(&after));
        assert_eq!(usage.input_tokens, 5);
        assert_eq!(usage.output_tokens, 3);
        assert_eq!(usage.total_tokens(), 8);
        assert!((usage.cost_usd - 0.5).abs() < f64::EPSILON);

        let before = SessionRecord {
            total_input_tokens: 9,
            total_output_tokens: 9,
            total_cost: 1.0,
            ..SessionRecord::default()
        };
        let regression = Usage::delta(Some(&before), Some(&after));
        assert!(
            regression.is_zero(),
            "regressions must clamp to zero: {regression:?}"
        );
    }

    #[test]
    fn checkpoint_history_skips_corrupt_files_and_clear_leaves_other_files() {
        let dir = std::env::temp_dir().join(format!("zs-agent-cp-{}", InstanceId::new()));
        let store = AgentCheckpoints::at(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("broken.json"), "{ not json").unwrap();
        std::fs::write(dir.join("notes.txt"), "keep me").unwrap();

        assert!(store.history().unwrap().is_empty());

        let agent = Agent::new(&Command::from_program("/usr/bin/zerostack"));
        let checkpoint = agent.make_checkpoint(
            AgentCheckpointStatus::Succeeded,
            1,
            None,
            None,
            "prompt",
            None,
            None,
            None,
        );
        store.save(&checkpoint).unwrap();
        assert_eq!(store.latest().unwrap().unwrap().id, checkpoint.id);

        store.clear().unwrap();
        assert!(store.history().unwrap().is_empty());
        assert!(dir.join("notes.txt").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn checkpoint_load_rejects_a_mismatched_id_and_delete_is_idempotent() {
        let dir = std::env::temp_dir().join(format!("zs-agent-cp-{}", InstanceId::new()));
        let store = AgentCheckpoints::at(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("one.json"),
            r#"{"version":1,"id":"other","parent_id":null,"agent":"a","status":"succeeded","attempt":1,"session_id":null,"session_name":null,"prompt":null,"text":null,"usage":{"input_tokens":0,"output_tokens":0,"cached_input_tokens":0,"cache_creation_input_tokens":0,"cost_usd":0.0},"exit_code":null,"error":null,"checked":null,"created_at":{"secs_since_epoch":0,"nanos_since_epoch":0},"updated_at":{"secs_since_epoch":0,"nanos_since_epoch":0}}"#,
        )
        .unwrap();

        let err = store.load("one").unwrap_err();
        assert!(matches!(err, Error::Protocol(_)), "{err}");
        store.delete("missing").unwrap();
        let err = store.delete("../escape").unwrap_err();
        assert!(matches!(err, Error::InvalidArgs(_)), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn long_agent_names_are_hashed_to_a_safe_key() {
        let long = "a".repeat(65);
        let key = agent_key(&long);
        assert!(key.starts_with("agent-"), "{key}");
        assert!(key.len() <= 64, "{key}");
        assert!(crate::path::is_safe_component(&key));
        assert_eq!(key, agent_key(&long));
    }
}
