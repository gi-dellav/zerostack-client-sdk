//! Managing many instances at once.

use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime};

/// Bound for the merged Fleet event queue; slow consumers lose events rather
/// than growing memory without limit.
const EVENT_QUEUE: usize = 1024;

use crate::status::Signal;
use crate::{
    Capture, Command, Error, ExitStatus, Instance, InstanceId, InstanceState, Output, Result,
    SessionRecord, SessionStore, SpawnOptions,
};

/// Fleet-wide defaults.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct FleetOptions {
    /// Output capture for every instance.
    pub capture: Capture,
    /// Directory for per-instance status sockets. `None` disables status
    /// signals (instances then only ever report `Starting`/`Exited`).
    pub status_dir: Option<PathBuf>,
    /// Upper bound on concurrently live instances; [`Fleet::spawn`] blocks
    /// while the fleet is full. `usize::MAX` means unlimited.
    pub max_parallel: usize,
    /// `SIGTERM` → `SIGKILL` grace per instance.
    pub termination_grace: Duration,
}

impl Default for FleetOptions {
    fn default() -> Self {
        Self {
            capture: Capture::Piped,
            status_dir: Some(
                std::env::temp_dir().join(format!("zerostack-sdk-{}", std::process::id())),
            ),
            max_parallel: usize::MAX,
            termination_grace: Duration::from_secs(5),
        }
    }
}

/// A point-in-time view of one managed instance.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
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
        }
    }

    /// Fleet-wide settings in use.
    pub fn options(&self) -> &FleetOptions {
        &self.opts
    }

    /// Spawn `command` as a new instance.
    ///
    /// Blocks while `max_parallel` instances are already alive.
    pub fn spawn(&mut self, command: &Command) -> Result<InstanceId> {
        self.make_room()?;
        let id = InstanceId::new();
        let sessions = SessionStore::for_command(command);
        let mut opts = SpawnOptions {
            capture: self.opts.capture.clone(),
            termination_grace: self.opts.termination_grace,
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
        });
        Ok(id)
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
