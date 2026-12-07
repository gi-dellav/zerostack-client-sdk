//! Async management of many instances at once.

use std::time::{Duration, Instant};

use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use super::{AsyncAgent, AsyncInstance, AsyncSessionStore};
use crate::agent::{AgentCheckpointStatus, AgentExecution, AgentOutput, exit_error};
use crate::command::Command;
use crate::error::{Error, Result};
use crate::fleet::{FleetOptions, InstanceSnapshot};
use crate::instance::{InstanceId, Output, SpawnOptions};
use crate::run::PrintOutput;
use crate::run::SessionOutput;
use crate::sessions::SessionRecord;
use crate::status::{InstanceState, Signal};

const EVENT_QUEUE: usize = 1024;

/// A set of zerostack instances plus their merged status-signal stream,
/// served by Tokio tasks.
#[derive(Debug)]
pub struct AsyncFleet {
    opts: FleetOptions,
    entries: Vec<AsyncEntry>,
    events_tx: mpsc::Sender<(InstanceId, Signal)>,
    events_rx: mpsc::Receiver<(InstanceId, Signal)>,
    session_store: Option<AsyncSessionStore>,
}

#[derive(Debug)]
struct AsyncEntry {
    instance: AsyncInstance,
    sessions: AsyncSessionStore,
    #[allow(dead_code)]
    forwarder: Option<JoinHandle<()>>,
    agent_run: Option<AgentFleetRun>,
}

#[derive(Debug)]
struct AgentFleetRun {
    agent: AsyncAgent,
    attempt: u32,
    running_checkpoint_id: Option<String>,
    previous: Option<SessionRecord>,
    prompt: String,
}

impl AsyncFleet {
    /// An empty fleet.
    pub fn new(opts: FleetOptions) -> Self {
        let (events_tx, events_rx) = mpsc::channel(EVENT_QUEUE);
        Self {
            opts,
            entries: Vec::new(),
            events_tx,
            events_rx,
            session_store: None,
        }
    }

    /// Use a custom session store for every spawned instance.
    pub fn with_session_store(mut self, store: crate::sessions::SessionStore) -> Self {
        self.session_store = Some(AsyncSessionStore::from_store(store));
        self
    }

    /// Fleet-wide settings in use.
    pub fn options(&self) -> &FleetOptions {
        &self.opts
    }

    /// Spawn `command` as a new instance.
    ///
    /// Waits asynchronously while `max_parallel` instances are already alive.
    pub async fn spawn(&mut self, command: &Command) -> Result<InstanceId> {
        self.spawn_with_state(command, None, None).await
    }

    async fn spawn_with_state(
        &mut self,
        command: &Command,
        agent_run: Option<AgentFleetRun>,
        sessions_hint: Option<AsyncSessionStore>,
    ) -> Result<InstanceId> {
        self.make_room().await?;
        let id = InstanceId::new();
        // An explicit fleet store applies to every instance; otherwise an
        // agent run keeps its own configured store before falling back to the
        // command's child environment.
        let sessions = self
            .session_store
            .clone()
            .or(sessions_hint)
            .or_else(|| agent_run.as_ref().map(|run| run.agent.sessions()))
            .unwrap_or_else(|| AsyncSessionStore::for_command(command));
        let mut opts = SpawnOptions {
            capture: self.opts.capture.clone(),
            termination_grace: self.opts.termination_grace,
            preflight: self.opts.preflight,
            session_name: Some(id.to_string()),
            ..SpawnOptions::default()
        };
        opts = opts.id(id.clone());
        if let Some(dir) = &self.opts.status_dir {
            opts = opts.status_socket(dir.join(format!("{id}.sock")));
        }

        let instance = AsyncInstance::spawn(command, opts).await?;
        let forwarder = match instance.status_listener() {
            Some(listener) => {
                let mut rx = listener.subscribe();
                let tx = self.events_tx.clone();
                let id = instance.id().clone();
                Some(tokio::spawn(async move {
                    while let Some(signal) = rx.recv().await {
                        match tx.try_send((id.clone(), signal)) {
                            Ok(()) | Err(mpsc::error::TrySendError::Full(_)) => {}
                            Err(mpsc::error::TrySendError::Closed(_)) => break,
                        }
                    }
                }))
            }
            None => None,
        };

        self.entries.push(AsyncEntry {
            instance,
            sessions,
            forwarder,
            agent_run,
        });
        Ok(id)
    }

    /// Spawn one [`AsyncAgent`] attempt as a fleet instance.
    pub async fn spawn_agent(&mut self, agent: &AsyncAgent, prompt: &str) -> Result<InstanceId> {
        agent.ensure_sessions()?;
        let previous = agent.resolve_prior_session().await?;
        let (attempt, parent_id) = agent.next_checkpoint_position().await?;
        let running_checkpoint_id = if agent.checkpoints_enabled() {
            let checkpoint = agent.make_checkpoint(
                AgentCheckpointStatus::Running,
                attempt,
                parent_id,
                previous.as_ref(),
                prompt,
                None,
                None,
                None,
            );
            let id = checkpoint.id.clone();
            agent.save_checkpoint_async(checkpoint).await?;
            Some(id)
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
        match self.spawn_with_state(&command, Some(state), None).await {
            Ok(id) => Ok(id),
            Err(error) => {
                if agent.checkpoints_enabled() {
                    let checkpoint = agent.make_checkpoint(
                        AgentCheckpointStatus::Error,
                        attempt,
                        running_checkpoint_id,
                        previous.as_ref(),
                        prompt,
                        None,
                        Some(error.to_string()),
                        None,
                    );
                    agent.save_checkpoint_async(checkpoint).await?;
                }
                Err(error)
            }
        }
    }

    /// Wait for an agent spawned with [`AsyncFleet::spawn_agent`] and write its
    /// final checkpoint.
    pub async fn wait_agent(&mut self, id: &InstanceId) -> Result<AgentOutput> {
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
            .wait(Some(state.agent.options().timeout))
            .await;
        let status = match wait {
            Ok(status) => status,
            Err(error) => {
                save_agent_error_checkpoint(&state, error.to_string()).await;
                return Err(error);
            }
        };
        let session = {
            let entry = &self.entries[position];
            match &state.previous {
                Some(previous) => {
                    entry
                        .sessions
                        .wait_for_id(&previous.id, state.agent.options().session_timeout)
                        .await
                }
                None => {
                    entry
                        .sessions
                        .wait_for_name(id.as_str(), state.agent.options().session_timeout)
                        .await
                }
            }
        };
        let session = match session {
            Ok(session) => session,
            Err(error) => {
                save_agent_error_checkpoint(&state, error.to_string()).await;
                return Err(error);
            }
        };
        let output = self.entries[position].instance.output().await;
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
                    AgentCheckpointStatus::Error
                } else {
                    AgentCheckpointStatus::Succeeded
                },
                state.attempt,
                state.running_checkpoint_id.clone(),
                agent_output.session.as_ref().or(state.previous.as_ref()),
                &state.prompt,
                Some(&agent_output),
                failure.clone(),
                None,
            );
            state.agent.save_checkpoint_async(checkpoint).await?;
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
    /// [`AsyncFleet::spawn_agent`] + [`AsyncFleet::wait_agent`] to keep its
    /// snapshot.
    pub async fn run_agent(&mut self, agent: &AsyncAgent, prompt: &str) -> Result<AgentOutput> {
        let id = self.spawn_agent(agent, prompt).await?;
        let output = self.wait_agent(&id).await;
        let _ = self.remove(&id);
        output
    }

    /// Run one raw attempt through the fleet for an [`crate::asynchronous::AsyncLoop`].
    pub(crate) async fn run_agent_attempt(
        &mut self,
        agent: &AsyncAgent,
        prompt: &str,
        previous: Option<&SessionRecord>,
    ) -> Result<AgentExecution> {
        let command = agent.command_for_attempt(prompt, previous);
        let id = self
            .spawn_with_state(&command, None, Some(agent.sessions()))
            .await?;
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
            .wait(Some(agent.options().timeout))
            .await;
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
                Some(previous) => {
                    entry
                        .sessions
                        .wait_for_id(&previous.id, agent.options().session_timeout)
                        .await
                }
                None => {
                    entry
                        .sessions
                        .wait_for_name(id.as_str(), agent.options().session_timeout)
                        .await
                }
            }
        };
        let session = match session {
            Ok(session) => session,
            Err(error) => {
                let _ = self.remove(&id);
                return Err(error);
            }
        };
        let output = self.entries[position].instance.output().await;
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
    pub fn events(&mut self) -> &mut mpsc::Receiver<(InstanceId, Signal)> {
        &mut self.events_rx
    }

    /// Next merged status event, or `None` when `timeout` elapses.
    pub async fn next_event(&mut self, timeout: Duration) -> Result<Option<(InstanceId, Signal)>> {
        match tokio::time::timeout(timeout, self.events_rx.recv()).await {
            Ok(Some(event)) => Ok(Some(event)),
            Ok(None) | Err(_) => Ok(None),
        }
    }

    /// The session file for `id`, once the run has written it.
    pub async fn session(&self, id: &InstanceId) -> Result<Option<SessionRecord>> {
        let Some(entry) = self.entries.iter().find(|entry| entry.instance.id() == id) else {
            return Ok(None);
        };
        if let Some(previous) = entry
            .agent_run
            .as_ref()
            .and_then(|run| run.previous.as_ref())
        {
            return match entry.sessions.load(&previous.id).await {
                Ok(session) => Ok(Some(session)),
                Err(Error::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(error) => Err(error),
            };
        }
        entry.sessions.find_by_name(id.as_str()).await
    }

    /// Wait up to `timeout` for `id`'s session file to appear.
    pub async fn wait_for_session(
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
            return entry.sessions.wait_for_id(&previous.id, timeout).await;
        }
        entry.sessions.wait_for_name(id.as_str(), timeout).await
    }

    /// Collected output for a tracked instance.
    pub async fn output(&mut self, id: &InstanceId) -> Option<Output> {
        let entry = self
            .entries
            .iter_mut()
            .find(|entry| entry.instance.id() == id)?;
        Some(entry.instance.output().await)
    }

    /// Live instance handle.
    pub fn get(&self, id: &InstanceId) -> Option<&AsyncInstance> {
        self.entries
            .iter()
            .find(|entry| entry.instance.id() == id)
            .map(|entry| &entry.instance)
    }

    /// Live instance handle, mutably.
    pub fn get_mut(&mut self, id: &InstanceId) -> Option<&mut AsyncInstance> {
        self.entries
            .iter_mut()
            .find(|entry| entry.instance.id() == id)
            .map(|entry| &mut entry.instance)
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
    pub fn remove(&mut self, id: &InstanceId) -> Option<AsyncInstance> {
        let position = self
            .entries
            .iter()
            .position(|entry| entry.instance.id() == id)?;
        Some(self.entries.remove(position).instance)
    }

    /// Drop every exited instance and return its final snapshot.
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
    pub async fn wait_all(&mut self, timeout: Option<Duration>) -> Result<Vec<InstanceSnapshot>> {
        let deadline = timeout.map(|timeout| Instant::now() + timeout);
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
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// Terminate every live instance (`SIGTERM`, then `SIGKILL` after the
    /// grace period). Keeps the snapshots available afterwards.
    pub async fn kill_all(&mut self) -> Result<()> {
        let mut first_error = None;
        for entry in &mut self.entries {
            if let Err(e) = entry.instance.terminate().await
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

    async fn make_room(&mut self) -> Result<()> {
        if self.opts.max_parallel == 0 {
            return Err(Error::InvalidArgs(
                "FleetOptions::max_parallel must be at least 1".into(),
            ));
        }
        while self.live()? >= self.opts.max_parallel {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        Ok(())
    }
}

impl Drop for AsyncFleet {
    fn drop(&mut self) {
        // Async Drop cannot await terminate(); dropping each instance signals
        // its process group and Tokio's kill_on_drop handles the direct child.
        self.entries.clear();
    }
}

async fn save_agent_error_checkpoint(state: &AgentFleetRun, error: String) {
    if !state.agent.checkpoints_enabled() {
        return;
    }
    let checkpoint = state.agent.make_checkpoint(
        AgentCheckpointStatus::Error,
        state.attempt,
        state.running_checkpoint_id.clone(),
        state.previous.as_ref(),
        &state.prompt,
        None,
        Some(error),
        None,
    );
    if let Err(error) = state.agent.save_checkpoint_async(checkpoint).await {
        log::warn!("could not save agent error checkpoint: {error}");
    }
}

fn snapshot(instance: &AsyncInstance) -> InstanceSnapshot {
    InstanceSnapshot {
        id: instance.id().clone(),
        pid: instance.pid(),
        state: instance.state(),
        session_name: instance.session_name().map(str::to_string),
        started_at: instance.started_at(),
        exit: instance.exit_status(),
    }
}
