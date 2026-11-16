//! Managing many instances at once.

use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime};

/// Bound for the merged Fleet event queue; slow consumers lose events rather
/// than growing memory without limit.
const EVENT_QUEUE: usize = 1024;

use crate::agent::{Agent, AgentExecution, AgentOutput, exit_error};
use crate::binary::Preflight;
use crate::command::Command;
use crate::error::{Error, Result};
use crate::instance::{Capture, ExitStatus, Instance, InstanceId, Output, SpawnOptions};
use crate::run::{PrintOutput, SessionOutput};
use crate::sessions::{SessionRecord, SessionStore};
use crate::status::{InstanceState, Signal};

/// Fleet-wide defaults.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[non_exhaustive]
pub struct FleetOptions {
    /// Output capture for every instance.
    pub capture: Capture,
    /// Directory for per-instance status sockets. `None` disables status
    /// signals (instances then only ever report `Starting`/`Exited`).
    ///
    /// The default uses a short temp directory because Unix socket paths are
    /// limited to roughly 100 bytes. A long custom directory is rejected by
    /// [`crate::status::StatusListener::bind`] with [`crate::error::Error::InvalidArgs`].
    pub status_dir: Option<PathBuf>,
    /// Upper bound on concurrently live instances; [`Fleet::spawn`] blocks
    /// while the fleet is full. `usize::MAX` means unlimited.
    pub max_parallel: usize,
    /// `SIGTERM` → `SIGKILL` grace per instance.
    pub termination_grace: Duration,
    /// How much binary probing each spawn performs.
    ///
    /// [`Preflight::Off`] is not recommended.
    pub preflight: Preflight,
}

impl Default for FleetOptions {
    fn default() -> Self {
        Self {
            capture: Capture::Piped,
            status_dir: {
                #[cfg(unix)]
                {
                    Some(
                        crate::path::short_temp_root()
                            .join(format!("zerostack-sdk-{}", std::process::id())),
                    )
                }
                #[cfg(not(unix))]
                {
                    None
                }
            },
            max_parallel: usize::MAX,
            termination_grace: Duration::from_secs(5),
            preflight: Preflight::Full,
        }
    }
}

impl FleetOptions {
    /// Default options.
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the concurrent instance limit.
    pub fn max_parallel(mut self, max_parallel: usize) -> Self {
        self.max_parallel = max_parallel;
        self
    }

    /// Set the per-instance termination grace period.
    pub fn termination_grace(mut self, grace: Duration) -> Self {
        self.termination_grace = grace;
        self
    }

    /// Set the output capture strategy.
    pub fn capture(mut self, capture: Capture) -> Self {
        self.capture = capture;
        self
    }

    /// Set the directory for per-instance status sockets.
    pub fn status_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.status_dir = Some(dir.into());
        self
    }

    /// Disable per-instance status sockets.
    pub fn without_status_sockets(mut self) -> Self {
        self.status_dir = None;
        self
    }

    /// Choose how much binary probing each spawn performs.
    pub fn preflight(mut self, preflight: Preflight) -> Self {
        self.preflight = preflight;
        self
    }
}

/// A point-in-time view of one managed instance.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[non_exhaustive]
pub struct InstanceSnapshot {
    /// SDK-side id.
    pub id: InstanceId,
    /// OS process id.
    pub pid: u32,
    /// State reported by status signals (or `Exited`).
    pub state: InstanceState,
    /// `--name` given to the child, if any.
    pub session_name: Option<String>,
    /// Spawn time.
    pub started_at: SystemTime,
    /// Exit status once the process is gone.
    pub exit: Option<ExitStatus>,
}

/// A set of zerostack instances plus their merged status-signal stream.
///
/// Each instance gets its own socket under [`FleetOptions::status_dir`] and a
/// `--name` equal to its [`InstanceId`], so an instance, its socket and its
/// session file all share one key.
///
/// The merged event stream is bounded: a consumer that falls behind loses
/// events rather than growing memory without limit. Completed instances are
/// retained (with their captured output) until [`Fleet::remove`] or
/// [`Fleet::remove_finished`] evicts them.
///
/// Dropping the fleet kills every child's process group (best effort: a
/// `SIGKILL`ed SDK process cannot run destructors).
#[derive(Debug)]
pub struct Fleet {
    opts: FleetOptions,
    entries: Vec<Entry>,
    events_tx: SyncSender<(InstanceId, Signal)>,
    events_rx: Receiver<(InstanceId, Signal)>,
    session_store: Option<SessionStore>,
}

#[derive(Debug)]
struct Entry {
    instance: Instance,
    /// Session store resolved from the command's child environment.
    sessions: SessionStore,
    /// Ends when the instance's listener drops its subscribers; detached, so
    /// a `Drop` never blocks on it.
    #[allow(dead_code)]
    forwarder: Option<JoinHandle<()>>,
    /// Set by `spawn_agent`; consumed by `wait_agent`.
    agent_run: Option<AgentFleetRun>,
}

#[derive(Debug)]
struct AgentFleetRun {
    agent: Agent,
    attempt: u32,
    running_checkpoint_id: Option<String>,
    previous: Option<SessionRecord>,
    prompt: String,
}

impl Fleet {
    /// An empty fleet.
    pub fn new(opts: FleetOptions) -> Self {
        let (events_tx, events_rx) = mpsc::sync_channel(EVENT_QUEUE);
        Self {
            opts,
            entries: Vec::new(),
            events_tx,
            events_rx,
            session_store: None,
        }
    }

    /// Use a custom session store for every spawned instance.
    pub fn with_session_store(mut self, store: SessionStore) -> Self {
        self.session_store = Some(store);
        self
    }

    /// Fleet-wide settings in use.
    pub fn options(&self) -> &FleetOptions {
        &self.opts
    }

    /// Spawn `command` as a new instance.
    ///
    /// Blocks while `max_parallel` instances are already alive.
    pub fn spawn(&mut self, command: &Command) -> Result<InstanceId> {
        self.spawn_with_state(command, None, None)
    }

    fn spawn_with_state(
        &mut self,
        command: &Command,
        agent_run: Option<AgentFleetRun>,
        sessions_hint: Option<SessionStore>,
    ) -> Result<InstanceId> {
        self.make_room()?;
        let id = InstanceId::new();
        // An explicit fleet store applies to every instance; otherwise an
        // agent run keeps its own configured store before falling back to the
        // command's child environment.
        let sessions = self
            .session_store
            .clone()
            .or(sessions_hint)
            .or_else(|| agent_run.as_ref().map(|run| run.agent.sessions()))
            .unwrap_or_else(|| SessionStore::for_command(command));
        let mut opts = SpawnOptions {
            capture: self.opts.capture.clone(),
            termination_grace: self.opts.termination_grace,
            preflight: self.opts.preflight,
            session_name: Some(id.to_string()),
            ..SpawnOptions::default()
        };
        opts = opts.id(id.clone());
        if let Some(dir) = &self.opts.status_dir {
            // `StatusListener::bind` creates missing parents with 0700.
            opts = opts.status_socket(dir.join(format!("{id}.sock")));
        }

        let mut instance = Instance::spawn(command, opts)?;
        let forwarder = match instance.status_listener() {
            Some(listener) => {
                let rx = listener.subscribe();
                let tx = self.events_tx.clone();
                let id = instance.id().clone();
                match thread::Builder::new()
                    .name(format!("zerostack-fleet-forward:{id}"))
                    .spawn(move || {
                        for signal in rx {
                            match tx.try_send((id.clone(), signal)) {
                                Ok(()) | Err(TrySendError::Full(_)) => {}
                                Err(TrySendError::Disconnected(_)) => break,
                            }
                        }
                    }) {
                    Ok(handle) => Some(handle),
                    Err(e) => {
                        let _ = instance.terminate();
                        return Err(Error::Io(e));
                    }
                }
            }
            None => None,
        };

        self.entries.push(Entry {
            instance,
            sessions,
            forwarder,
            agent_run,
        });
        Ok(id)
    }

    /// Spawn one [`Agent`] attempt as a fleet instance.
    ///
    /// The instance uses the fleet's usual `--name` (its id), and a Running
    /// checkpoint is written before spawning. Use [`Fleet::wait_agent`] to
    /// collect the result and write the final checkpoint, or
    /// [`Fleet::run_agent`] for both steps.
    pub fn spawn_agent(&mut self, agent: &Agent, prompt: &str) -> Result<InstanceId> {
        agent.ensure_sessions()?;
        let previous = agent.resolve_prior_session()?;
        let (attempt, parent_id) = agent.next_checkpoint_position()?;
        let running_checkpoint_id = if agent.checkpoints_enabled() {
            let checkpoint = agent.make_checkpoint(
                crate::agent::AgentCheckpointStatus::Running,
                attempt,
                parent_id,
                previous.as_ref(),
                prompt,
                None,
                None,
                None,
            );
            agent.save_checkpoint(&checkpoint)?;
            Some(checkpoint.id)
        } else {
            None
        };

        let command = agent.command_for_attempt(prompt, previous.as_ref());
        let state = AgentFleetRun {
            agent: agent.clone(),
            attempt,
            running_checkpoint_id: running_checkpoint_id.clone(),
            previous: previous.clone(),
            prompt: prompt.to_string(),
        };
        match self.spawn_with_state(&command, Some(state), None) {
            Ok(id) => Ok(id),
            Err(error) => {
                if agent.checkpoints_enabled() {
                    let checkpoint = agent.make_checkpoint(
                        crate::agent::AgentCheckpointStatus::Error,
                        attempt,
                        running_checkpoint_id,
                        previous.as_ref(),
                        prompt,
                        None,
                        Some(error.to_string()),
                        None,
                    );
                    agent.save_checkpoint(&checkpoint)?;
                }
                Err(error)
            }
        }
    }

    /// Wait for an agent spawned with [`Fleet::spawn_agent`] and write its
    /// final checkpoint.
    ///
    /// Like [`Agent::run`], a non-zero child exit is returned as
    /// [`Error::Exit`] after the checkpoint is persisted.
    pub fn wait_agent(&mut self, id: &InstanceId) -> Result<AgentOutput> {
        let position = self
            .entries
            .iter()
            .position(|entry| entry.instance.id() == id)
            .ok_or_else(|| Error::InvalidArgs(format!("no fleet instance {id}")))?;
        let state = self.entries[position]
            .agent_run
            .take()
            .ok_or_else(|| Error::InvalidArgs(format!("{id} was not spawned by spawn_agent")))?;

        let wait = self.entries[position]
            .instance
            .wait(Some(state.agent.options().timeout));
        let status = match wait {
            Ok(status) => status,
            Err(error) => {
                save_agent_error_checkpoint(&state, error.to_string());
                return Err(error);
            }
        };
        let session = {
            let entry = &self.entries[position];
            match &state.previous {
                Some(previous) => entry
                    .sessions
                    .wait_for_id(&previous.id, state.agent.options().session_timeout),
                None => entry
                    .sessions
                    .wait_for_name(id.as_str(), state.agent.options().session_timeout),
            }
        };
        let session = match session {
            Ok(session) => session,
            Err(error) => {
                save_agent_error_checkpoint(&state, error.to_string());
                return Err(error);
            }
        };
        let output = self.entries[position].instance.output();
        let session_output = SessionOutput {
            output: PrintOutput::from_parts(status, output),
            session,
            session_name: Some(id.to_string()),
        };
        let agent_output =
            AgentOutput::from_session_output(session_output, state.previous.as_ref());
        let failure = match agent_output.code {
            Some(0) => None,
            Some(code) => Some(format!("zerostack exited with code {code}")),
            None => Some("zerostack exited without a status code".to_string()),
        };
        if state.agent.checkpoints_enabled() {
            let checkpoint = state.agent.make_checkpoint(
                if failure.is_some() {
                    crate::agent::AgentCheckpointStatus::Error
                } else {
                    crate::agent::AgentCheckpointStatus::Succeeded
                },
                state.attempt,
                state.running_checkpoint_id.clone(),
                agent_output.session.as_ref().or(state.previous.as_ref()),
                &state.prompt,
                Some(&agent_output),
                failure.clone(),
                None,
            );
            state.agent.save_checkpoint(&checkpoint)?;
        }
        if failure.is_some() {
            Err(exit_error(&agent_output))
        } else {
            Ok(agent_output)
        }
    }

    /// Spawn an agent and wait for it.
    ///
    /// The finished instance is removed from the fleet; use
    /// [`Fleet::spawn_agent`] + [`Fleet::wait_agent`] to keep its snapshot.
    pub fn run_agent(&mut self, agent: &Agent, prompt: &str) -> Result<AgentOutput> {
        let id = self.spawn_agent(agent, prompt)?;
        let output = self.wait_agent(&id);
        let _ = self.remove(&id);
        output
    }

    /// Run one raw agent attempt through the fleet for a [`crate::r#loop::Loop`].
    ///
    /// This does not write checkpoints; the loop owns them. The instance is
    /// removed from the fleet after its output is collected.
    pub(crate) fn run_agent_attempt(
        &mut self,
        agent: &Agent,
        prompt: &str,
        previous: Option<&SessionRecord>,
    ) -> Result<AgentExecution> {
        let command = agent.command_for_attempt(prompt, previous);
        let id = self.spawn_with_state(&command, None, Some(agent.sessions()))?;
        let position = match self
            .entries
            .iter()
            .position(|entry| entry.instance.id() == &id)
        {
            Some(position) => position,
            None => {
                return Err(Error::Protocol("spawned instance disappeared".into()));
            }
        };
        let wait = self.entries[position]
            .instance
            .wait(Some(agent.options().timeout));
        let status = match wait {
            Ok(status) => status,
            Err(error) => {
                let _ = self.remove(&id);
                return Err(error);
            }
        };
        let session = {
            let entry = &self.entries[position];
            match previous {
                Some(previous) => entry
                    .sessions
                    .wait_for_id(&previous.id, agent.options().session_timeout),
                None => entry
                    .sessions
                    .wait_for_name(id.as_str(), agent.options().session_timeout),
            }
        };
        let session = match session {
            Ok(session) => session,
            Err(error) => {
                let _ = self.remove(&id);
                return Err(error);
            }
        };
        let output = self.entries[position].instance.output();
        let _ = self.remove(&id);
        let session_output = SessionOutput {
            output: PrintOutput::from_parts(status, output),
            session,
            session_name: Some(id.to_string()),
        };
        let agent_output = AgentOutput::from_session_output(session_output, previous);
        let failure = match agent_output.code {
            Some(0) => None,
            Some(code) => Some(format!("zerostack exited with code {code}")),
            None => Some("zerostack exited without a status code".to_string()),
        };
        Ok(AgentExecution {
            output: agent_output,
            failure,
        })
    }

    /// Merged status signal stream, tagged with the instance it came from.
    ///
    /// Bounded: if this receiver falls behind, incoming events are dropped
    /// rather than stalling status handling. Instance state remains
    /// authoritative.
    pub fn events(&self) -> &Receiver<(InstanceId, Signal)> {
        &self.events_rx
    }

    /// Next merged status event, or `None` when `timeout` elapses.
    pub fn next_event(&self, timeout: Duration) -> Result<Option<(InstanceId, Signal)>> {
        match self.events_rx.recv_timeout(timeout) {
            Ok(event) => Ok(Some(event)),
            Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => Ok(None),
        }
    }

    /// The session file for `id`, once the run has written it.
    pub fn session(&self, id: &InstanceId) -> Result<Option<SessionRecord>> {
        let Some(entry) = self.entries.iter().find(|entry| entry.instance.id() == id) else {
            return Ok(None);
        };
        if let Some(previous) = entry
            .agent_run
            .as_ref()
            .and_then(|run| run.previous.as_ref())
        {
            return match entry.sessions.load(&previous.id) {
                Ok(session) => Ok(Some(session)),
                Err(Error::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(error) => Err(error),
            };
        }
        entry.sessions.find_by_name(id.as_str())
    }

    /// Wait up to `timeout` for `id`'s session file to appear.
    pub fn wait_for_session(
        &self,
        id: &InstanceId,
        timeout: Duration,
    ) -> Result<Option<SessionRecord>> {
        let Some(entry) = self.entries.iter().find(|entry| entry.instance.id() == id) else {
            return Ok(None);
        };
        if let Some(previous) = entry
            .agent_run
            .as_ref()
            .and_then(|run| run.previous.as_ref())
        {
            return entry.sessions.wait_for_id(&previous.id, timeout);
        }
        entry.sessions.wait_for_name(id.as_str(), timeout)
    }

    /// Collected output for a tracked instance.
    ///
    /// Waits at most the instance's output drain timeout for the reader threads
    /// to finish. Prefer [`Instance::subscribe_output`] or
    /// [`Fleet::next_event`] for live progress.
    pub fn output(&mut self, id: &InstanceId) -> Option<Output> {
        self.entries
            .iter_mut()
            .find(|entry| entry.instance.id() == id)
            .map(|entry| entry.instance.output())
    }

    /// Live instance handle.
    pub fn get(&self, id: &InstanceId) -> Option<&Instance> {
        self.entries
            .iter()
            .find(|e| e.instance.id() == id)
            .map(|e| &e.instance)
    }

    /// Live instance handle, mutably.
    pub fn get_mut(&mut self, id: &InstanceId) -> Option<&mut Instance> {
        self.entries
            .iter_mut()
            .find(|e| e.instance.id() == id)
            .map(|e| &mut e.instance)
    }

    /// Number of tracked instances, exited ones included.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether the fleet tracks nothing.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Remove and return one tracked instance.
    ///
    /// It is removed from the fleet's session lookup immediately. If it is
    /// still running, the returned handle owns it and its `Drop` kills it.
    /// Collect any wanted output or session before calling this.
    pub fn remove(&mut self, id: &InstanceId) -> Option<Instance> {
        let position = self
            .entries
            .iter()
            .position(|entry| entry.instance.id() == id)?;
        Some(self.entries.remove(position).instance)
    }

    /// Drop every exited instance and return its final snapshot.
    ///
    /// Captured output and session lookup for removed instances are dropped
    /// with them; collect those first with [`Fleet::output`],
    /// [`Fleet::session`], or [`Fleet::wait_for_session`]. This is what bounds
    /// memory in a long-lived fleet.
    pub fn remove_finished(&mut self) -> Result<Vec<InstanceSnapshot>> {
        let mut finished = Vec::new();
        let mut index = 0;
        while index < self.entries.len() {
            self.entries[index].instance.poll()?;
            if self.entries[index].instance.state() == InstanceState::Exited {
                let entry = self.entries.remove(index);
                finished.push(snapshot(&entry.instance));
            } else {
                index += 1;
            }
        }
        Ok(finished)
    }

    /// Snapshot of every tracked instance, with states refreshed.
    pub fn list(&mut self) -> Result<Vec<InstanceSnapshot>> {
        let mut snapshots = Vec::with_capacity(self.entries.len());
        for entry in &mut self.entries {
            entry.instance.poll()?;
            snapshots.push(snapshot(&entry.instance));
        }
        Ok(snapshots)
    }

    /// Wait until every instance has exited, or `timeout` elapses.
    pub fn wait_all(&mut self, timeout: Option<Duration>) -> Result<Vec<InstanceSnapshot>> {
        let deadline = timeout.map(|t| Instant::now() + t);
        loop {
            let mut all_done = true;
            for entry in &mut self.entries {
                entry.instance.poll()?;
                all_done &= entry.instance.state() == InstanceState::Exited;
            }
            if all_done {
                return self.list();
            }
            if let Some(deadline) = deadline
                && Instant::now() >= deadline
            {
                return Err(Error::Timeout(timeout.unwrap_or_default()));
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    /// Terminate every live instance (`SIGTERM`, then `SIGKILL` after the
    /// grace period). Keeps the snapshots available afterwards.
    pub fn kill_all(&mut self) -> Result<()> {
        let mut first_error = None;
        for entry in &mut self.entries {
            if let Err(e) = entry.instance.terminate()
                && first_error.is_none()
            {
                first_error = Some(e);
            }
        }
        match first_error {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    fn live(&mut self) -> Result<usize> {
        let mut live = 0;
        for entry in &mut self.entries {
            entry.instance.poll()?;
            if entry.instance.state() != InstanceState::Exited {
                live += 1;
            }
        }
        Ok(live)
    }

    fn make_room(&mut self) -> Result<()> {
        if self.opts.max_parallel == 0 {
            return Err(Error::InvalidArgs(
                "FleetOptions::max_parallel must be at least 1".into(),
            ));
        }
        while self.live()? >= self.opts.max_parallel {
            thread::sleep(Duration::from_millis(10));
        }
        Ok(())
    }
}

impl Drop for Fleet {
    fn drop(&mut self) {
        let _ = self.kill_all();
        // Dropping the entries closes their listeners, which ends the
        // forwarder threads.
        self.entries.clear();
    }
}

fn save_agent_error_checkpoint(state: &AgentFleetRun, error: String) {
    if !state.agent.checkpoints_enabled() {
        return;
    }
    let checkpoint = state.agent.make_checkpoint(
        crate::agent::AgentCheckpointStatus::Error,
        state.attempt,
        state.running_checkpoint_id.clone(),
        state.previous.as_ref(),
        &state.prompt,
        None,
        Some(error),
        None,
    );
    if let Err(error) = state.agent.save_checkpoint(&checkpoint) {
        log::warn!("could not save agent error checkpoint: {error}");
    }
}

fn snapshot(instance: &Instance) -> InstanceSnapshot {
    InstanceSnapshot {
        id: instance.id().clone(),
        pid: instance.pid(),
        state: instance.state(),
        session_name: instance.session_name().map(str::to_string),
        started_at: instance.started_at(),
        exit: instance.exit_status(),
    }
}
