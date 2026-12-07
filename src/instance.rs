//! One managed `zerostack` process: spawn, observe, collect output, stop.

use std::ffi::OsString;
use std::fmt;
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command as StdCommand, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime};

use crate::binary::Preflight;
use crate::command::Command;
use crate::error::{Error, Result};
use crate::status::{InstanceState, Signal, StatusListener};
use crate::sync::{lock as lock_mutex, wait_timeout};

static NEXT_ID: AtomicU64 = AtomicU64::new(0);

/// SDK-side identifier for one instance.
///
/// Not a zerostack session id: it is assigned before the process starts and is
/// also a safe filename component. Deserialized ids are validated, so an id
/// read from untrusted JSON cannot escape the capture directory.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize)]
#[serde(transparent)]
pub struct InstanceId(String);

impl<'de> serde::Deserialize<'de> for InstanceId {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let raw = <String as serde::Deserialize>::deserialize(deserializer)?;
        if !crate::path::is_safe_component(&raw) {
            return Err(serde::de::Error::custom(format!(
                "invalid InstanceId {raw:?}: must be a single filename component"
            )));
        }
        Ok(Self(raw))
    }
}

impl InstanceId {
    /// Mint an id. Callers only need this to pre-assign one through
    /// [`SpawnOptions::id`].
    pub fn new() -> Self {
        let nanos = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        Self(format!(
            "zs-{nanos:x}-{:x}-{:x}",
            std::process::id(),
            NEXT_ID.fetch_add(1, Ordering::Relaxed)
        ))
    }

    /// Borrow the id as a string.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Default for InstanceId {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Display for InstanceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<InstanceId> for String {
    fn from(id: InstanceId) -> Self {
        id.0
    }
}

/// Which stream an [`OutputEvent`] came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum Stream {
    /// The child's stdout.
    Stdout,
    /// The child's stderr.
    Stderr,
}

impl fmt::Display for Stream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Stream::Stdout => f.write_str("stdout"),
            Stream::Stderr => f.write_str("stderr"),
        }
    }
}

/// One live output chunk, before the capture buffer's byte cap is applied.
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[non_exhaustive]
pub struct OutputEvent {
    /// Stream the chunk came from.
    pub stream: Stream,
    /// Decoded chunk text. Chunk boundaries are arbitrary: may split a line.
    pub text: String,
}

/// Callback invoked for every live output chunk.
///
/// The callback runs on the reader thread; keep it fast and non-blocking.
#[derive(Clone)]
pub struct OutputObserver(Arc<dyn Fn(OutputEvent) + Send + Sync>);

impl OutputObserver {
    /// Build an observer from a closure.
    pub fn new<F>(observer: F) -> Self
    where
        F: Fn(OutputEvent) + Send + Sync + 'static,
    {
        Self(Arc::new(observer))
    }

    pub(crate) fn call(&self, event: &OutputEvent) {
        (self.0)(event.clone());
    }
}

impl fmt::Debug for OutputObserver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("OutputObserver")
    }
}

/// Fan-out for live output: one optional callback plus any subscribers.
#[derive(Debug, Default)]
struct OutputBus {
    observer: Option<OutputObserver>,
    subscribers: Mutex<Vec<SyncSender<OutputEvent>>>,
    closed: AtomicBool,
    capacity: usize,
}

impl OutputBus {
    fn new(observer: Option<OutputObserver>, capacity: usize) -> Arc<Self> {
        Arc::new(Self {
            observer,
            subscribers: Mutex::new(Vec::new()),
            closed: AtomicBool::new(false),
            capacity: capacity.max(1),
        })
    }

    fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
    }

    fn subscribe(&self) -> Receiver<OutputEvent> {
        let (tx, rx) = mpsc::sync_channel(self.capacity);
        lock_mutex(&self.subscribers).push(tx);
        rx
    }

    fn publish(&self, event: OutputEvent) {
        if self.closed.load(Ordering::Relaxed) {
            return;
        }
        if let Some(observer) = &self.observer {
            observer.call(&event);
        }
        let mut subscribers = lock_mutex(&self.subscribers);
        subscribers.retain(|tx| match tx.try_send(event.clone()) {
            Ok(()) | Err(TrySendError::Full(_)) => true,
            Err(TrySendError::Disconnected(_)) => false,
        });
    }
}

/// Where the child's stdout/stderr go.
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum Capture {
    /// Drained by reader threads into memory, capped at
    /// [`SpawnOptions::max_output_bytes`]. Default.
    Piped,
    /// Written to `<dir>/<instance-id>.stdout` and `.stderr` so a long run
    /// cannot grow the SDK's heap.
    ///
    /// New files are owner-only (0600 on Unix) and are never overwritten: an
    /// existing path makes spawn fail with [`crate::error::Error::Io`]. Missing
    /// directories are created with mode 0700 on Unix.
    Files {
        /// Directory for the capture files; created on spawn.
        dir: PathBuf,
    },
    /// Streams through the pipe readers while also writing the same bytes to
    /// `<dir>/<instance-id>.stdout` and `.stderr`.
    ///
    /// Live output events and the in-memory capture cap work exactly as with
    /// [`Capture::Piped`]. Files follow the same create-new and permission
    /// rules as [`Capture::Files`].
    Tee {
        /// Directory for the capture files; created on spawn.
        dir: PathBuf,
    },
}

/// How the child's stdin should be connected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum StdinMode {
    /// `/dev/null` (or `NUL`).
    Null,
    /// The SDK process's stdin.
    Inherit,
    /// A writable pipe exposed through [`Instance::stdin`].
    Piped,
}

/// A callback that can adjust the `std::process::Command` immediately before spawn.
///
/// This is the escape hatch for platform-specific setup such as `pre_exec`,
/// resource limits, or extra stdio configuration. The SDK has already applied
/// its argv, environment and capture settings when the hook runs; changing
/// stdout/stderr here can break output capture.
#[derive(Clone)]
pub struct SpawnHook(Arc<dyn Fn(&mut StdCommand) + Send + Sync>);

impl SpawnHook {
    /// Build a hook from a closure.
    pub fn new<F>(hook: F) -> Self
    where
        F: Fn(&mut StdCommand) + Send + Sync + 'static,
    {
        Self(Arc::new(hook))
    }

    pub(crate) fn call(&self, command: &mut StdCommand) {
        (self.0)(command);
    }
}

impl fmt::Debug for SpawnHook {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SpawnHook")
    }
}

/// A callback that can adjust the Tokio command immediately before spawn.
///
/// The async counterpart of [`SpawnHook`]; use it for `pre_exec` or other
/// platform hooks. Changing stdio here can break output capture.
#[cfg(feature = "async")]
#[derive(Clone)]
pub struct AsyncSpawnHook(Arc<dyn Fn(&mut tokio::process::Command) + Send + Sync>);

#[cfg(feature = "async")]
impl AsyncSpawnHook {
    /// Build a hook from a closure.
    pub fn new<F>(hook: F) -> Self
    where
        F: Fn(&mut tokio::process::Command) + Send + Sync + 'static,
    {
        Self(Arc::new(hook))
    }

    pub(crate) fn call(&self, command: &mut tokio::process::Command) {
        (self.0)(command);
    }
}

#[cfg(feature = "async")]
impl fmt::Debug for AsyncSpawnHook {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("AsyncSpawnHook")
    }
}

/// Per-instance spawn settings.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[non_exhaustive]
pub struct SpawnOptions {
    /// Output capture strategy.
    pub capture: Capture,
    /// Bind a [`StatusListener`] at this path and pass `--status-socket`.
    pub status_socket: Option<PathBuf>,
    /// Pass `--name <value>` so the run's session file can be found later.
    pub session_name: Option<String>,
    /// Per-stream byte cap when capturing in memory.
    pub max_output_bytes: usize,
    /// How long [`Instance::terminate`] waits after `SIGTERM` before `SIGKILL`.
    pub termination_grace: Duration,
    /// How long [`Instance::output`] waits for the reader threads to see EOF
    /// after the process exits. A descendant that escaped the process group can
    /// keep a pipe open, so this bounds the wait; the output is then marked
    /// [`Output::truncated`].
    pub output_drain_timeout: Duration,
    /// Pre-assigned id (default: minted at spawn). Lets a manager know the id
    /// before the process starts, e.g. to derive socket and session names.
    pub id: Option<InstanceId>,
    /// How much binary probing to run before spawning.
    ///
    /// [`Preflight::Off`] is not recommended: unsupported flags and old
    /// binaries then fail after spawn instead of before it.
    pub preflight: Preflight,
    /// Called for every stdout/stderr chunk while `Capture::Piped` or
    /// `Capture::Tee` is active.
    ///
    /// Live events are not produced for `Capture::Files`: the child writes
    /// directly to the capture files, so there is no reader thread to observe.
    #[serde(skip)]
    pub output_observer: Option<OutputObserver>,
    /// Override the child's stdin connection.
    ///
    /// `None` keeps the command's own policy (`/dev/null` by default,
    /// [`Command::inherit_stdin`](crate::Command::inherit_stdin) when set).
    pub stdin: Option<StdinMode>,
    /// Live-output subscriber queue bound. A slow subscriber drops chunks
    /// instead of stalling the reader.
    pub output_buffer: usize,
    /// Extra environment variables applied after the command's environment.
    #[serde(skip)]
    pub envs: Vec<(OsString, OsString)>,
    /// Environment variables removed from the inherited environment.
    #[serde(skip)]
    pub env_remove: Vec<OsString>,
    /// Adjust the `std::process::Command` immediately before spawn.
    #[serde(skip)]
    pub spawn_hook: Option<SpawnHook>,
    /// Adjust the Tokio command immediately before spawn.
    #[cfg(feature = "async")]
    #[serde(skip)]
    pub async_spawn_hook: Option<AsyncSpawnHook>,
}

impl Default for SpawnOptions {
    fn default() -> Self {
        Self {
            capture: Capture::Piped,
            status_socket: None,
            session_name: None,
            max_output_bytes: 1 << 20,
            termination_grace: Duration::from_secs(5),
            output_drain_timeout: Duration::from_secs(2),
            id: None,
            preflight: Preflight::Full,
            output_observer: None,
            stdin: None,
            output_buffer: 1024,
            envs: Vec::new(),
            env_remove: Vec::new(),
            spawn_hook: None,
            #[cfg(feature = "async")]
            async_spawn_hook: None,
        }
    }
}

impl SpawnOptions {
    /// Default options capturing stdout/stderr in memory.
    pub fn new() -> Self {
        Self::default()
    }

    /// Pass `--name <name>` to the child.
    pub fn session_name(mut self, name: impl Into<String>) -> Self {
        self.session_name = Some(name.into());
        self
    }

    /// Bind a status listener at `path`.
    pub fn status_socket(mut self, path: impl Into<PathBuf>) -> Self {
        self.status_socket = Some(path.into());
        self
    }

    /// Pre-assign the instance id.
    pub fn id(mut self, id: InstanceId) -> Self {
        self.id = Some(id);
        self
    }

    /// Choose how much binary probing to run before spawning.
    ///
    /// [`Preflight::Off`] is available for forks and wrappers but is not
    /// recommended; the default is [`Preflight::Full`].
    pub fn preflight(mut self, preflight: Preflight) -> Self {
        self.preflight = preflight;
        self
    }

    /// Set how long output readers may wait for EOF after exit.
    pub fn output_drain_timeout(mut self, timeout: Duration) -> Self {
        self.output_drain_timeout = timeout;
        self
    }

    /// Capture to files under `dir`.
    pub fn files_in(mut self, dir: impl Into<PathBuf>) -> Self {
        self.capture = Capture::Files { dir: dir.into() };
        self
    }

    /// Stream output and write copies to files under `dir`.
    pub fn tee_to(mut self, dir: impl Into<PathBuf>) -> Self {
        self.capture = Capture::Tee { dir: dir.into() };
        self
    }

    /// Set the output capture strategy.
    pub fn capture(mut self, capture: Capture) -> Self {
        self.capture = capture;
        self
    }

    /// Set the per-stream in-memory capture cap.
    pub fn max_output_bytes(mut self, bytes: usize) -> Self {
        self.max_output_bytes = bytes;
        self
    }

    /// Set the `SIGTERM` → `SIGKILL` grace period.
    pub fn termination_grace(mut self, grace: Duration) -> Self {
        self.termination_grace = grace;
        self
    }

    /// Override the child's stdin connection.
    pub fn stdin(mut self, mode: StdinMode) -> Self {
        self.stdin = Some(mode);
        self
    }

    /// Set the live-output subscriber queue bound.
    pub fn output_buffer(mut self, events: usize) -> Self {
        self.output_buffer = events.max(1);
        self
    }

    /// Add one child environment variable, overriding the command's value.
    pub fn env(mut self, key: impl Into<OsString>, value: impl Into<OsString>) -> Self {
        self.envs.push((key.into(), value.into()));
        self
    }

    /// Remove one variable from the child environment.
    pub fn env_remove(mut self, key: impl Into<OsString>) -> Self {
        self.env_remove.push(key.into());
        self
    }

    /// Adjust the `std::process::Command` immediately before spawn.
    pub fn spawn_hook(mut self, hook: SpawnHook) -> Self {
        self.spawn_hook = Some(hook);
        self
    }

    /// Adjust the Tokio command immediately before spawn.
    #[cfg(feature = "async")]
    pub fn async_spawn_hook(mut self, hook: AsyncSpawnHook) -> Self {
        self.async_spawn_hook = Some(hook);
        self
    }

    /// Observe live output chunks.
    pub fn output_observer(mut self, observer: OutputObserver) -> Self {
        self.output_observer = Some(observer);
        self
    }
}

/// How a process ended.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize,
)]
#[non_exhaustive]
pub struct ExitStatus {
    /// Exit code, or `None` when it was killed by a signal.
    pub code: Option<i32>,
    /// Whether the process exited successfully.
    pub success: bool,
    /// Signal that terminated the process, when applicable.
    pub signal: Option<i32>,
}

impl ExitStatus {
    pub(crate) fn from_std(status: std::process::ExitStatus) -> Self {
        #[cfg(unix)]
        let signal = {
            use std::os::unix::process::ExitStatusExt;
            status.signal()
        };
        #[cfg(not(unix))]
        let signal = None;
        Self {
            code: status.code(),
            success: status.success(),
            signal,
        }
    }
}

/// Captured stdout/stderr of a finished (or still running) instance.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[non_exhaustive]
pub struct Output {
    /// Collected stdout.
    pub stdout: String,
    /// Collected stderr.
    pub stderr: String,
    /// At least one stream hit the byte cap or the output drain timed out
    /// because a descendant kept a pipe open.
    pub truncated: bool,
}

impl Output {
    /// stdout with trailing whitespace removed: for `-p`, this is the response.
    pub fn text(&self) -> &str {
        self.stdout.trim_end()
    }
}

/// A running (or finished) zerostack process.
///
/// The SDK owns the child: dropping the instance kills its process group and
/// reaps the direct child, so a panicking caller does not leave a stray agent
/// behind. Descendants that daemonize into a new session can escape.
#[derive(Debug)]
pub struct Instance {
    id: InstanceId,
    pid: u32,
    child: Option<Child>,
    stdin: Option<ChildStdin>,
    stdout: Sink,
    stderr: Sink,
    status: Option<StatusListener>,
    exit: Option<ExitStatus>,
    started_at: SystemTime,
    ended_at: Option<SystemTime>,
    session_name: Option<String>,
    grace: Duration,
    drain_timeout: Duration,
    events: Arc<OutputBus>,
}

impl Instance {
    /// Spawn `command`, applying `opts` (status socket, session name, capture).
    ///
    /// The command is preflighted first (validity, minimum zerostack version,
    /// feature-gated flags), so an impossible argv never starts a process. On
    /// Unix the child becomes the leader of a fresh process group; shutdown and
    /// reaping target that whole group.
    pub fn spawn(command: &Command, mut opts: SpawnOptions) -> Result<Self> {
        let id = opts.id.clone().unwrap_or_default();
        if !crate::path::is_safe_component(id.as_str()) {
            return Err(Error::InvalidArgs(format!(
                "instance id {:?} is not a safe filename component",
                id.as_str()
            )));
        }
        let events = OutputBus::new(opts.output_observer.take(), opts.output_buffer);
        let mut command = command.clone();

        #[cfg(not(unix))]
        if opts.status_socket.is_some() || command.has_flag("--status-socket") {
            return Err(Error::Unsupported {
                feature: "status signals".into(),
                hint: "the --status-socket protocol requires Unix domain sockets".into(),
            });
        }

        let session_name = match &opts.session_name {
            Some(name) => {
                command = command.name(name.as_str());
                Some(name.clone())
            }
            None => command
                .name_value()
                .map(|name| name.to_string_lossy().into_owned()),
        };

        let status = match &opts.status_socket {
            Some(path) => {
                // The child may run in a different working directory; pass an
                // absolute path so it connects to the socket bound here.
                let path = absolute_socket_path(path);
                let listener = StatusListener::bind(&path)?;
                command = command.status_socket(&path);
                Some(listener)
            }
            None => {
                // A relative path already on the command is relative to *this*
                // process, not to the child's cwd.
                if let Some(path) = command.status_socket_value().map(PathBuf::from) {
                    command = command.status_socket(absolute_socket_path(&path));
                }
                None
            }
        };

        // Preflight: validity, minimum version, and feature-gated flags
        // (including the status socket added above). A `Binary` retained by
        // `Command::from_binary` reuses its probe cache.
        command.check_binary_with(opts.preflight)?;

        let mut std_command = command.std_command()?;
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            std_command.process_group(0);
        }
        if let Some(mode) = opts.stdin {
            std_command.stdin(match mode {
                StdinMode::Null => Stdio::null(),
                StdinMode::Inherit => Stdio::inherit(),
                StdinMode::Piped => Stdio::piped(),
            });
        }
        for key in &opts.env_remove {
            std_command.env_remove(key);
        }
        for (key, value) in &opts.envs {
            std_command.env(key, value);
        }
        let cap = opts.max_output_bytes;

        std_command.stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut capture_files = None;
        let mut tee_files = None;
        match &opts.capture {
            Capture::Piped => {}
            Capture::Files { dir } => {
                create_capture_dir(dir)?;
                let out_path = dir.join(format!("{id}.stdout"));
                let err_path = dir.join(format!("{id}.stderr"));
                let out_file = create_capture_file(&out_path)?;
                let err_file = match create_capture_file(&err_path) {
                    Ok(file) => file,
                    Err(e) => {
                        let _ = std::fs::remove_file(&out_path);
                        return Err(Error::Io(e));
                    }
                };
                std_command.stdout(Stdio::from(out_file));
                std_command.stderr(Stdio::from(err_file));
                capture_files = Some((out_path, err_path));
            }
            Capture::Tee { dir } => {
                create_capture_dir(dir)?;
                let out_path = dir.join(format!("{id}.stdout"));
                let err_path = dir.join(format!("{id}.stderr"));
                let out_file = create_capture_file(&out_path)?;
                let err_file = match create_capture_file(&err_path) {
                    Ok(file) => file,
                    Err(e) => {
                        let _ = std::fs::remove_file(&out_path);
                        return Err(Error::Io(e));
                    }
                };
                tee_files = Some((out_file, err_file));
            }
        }

        if let Some(hook) = &opts.spawn_hook {
            hook.call(&mut std_command);
        }

        let mut child = std_command.spawn().map_err(Error::Spawn)?;
        let pid = child.id();
        let stdin = if opts.stdin == Some(StdinMode::Piped) {
            child.stdin.take()
        } else {
            None
        };

        let (stdout, stderr) = match capture_files {
            Some((out_path, err_path)) => (Sink::file(out_path, cap), Sink::file(err_path, cap)),
            None => {
                let (stdout_tee, stderr_tee) = match tee_files {
                    Some((out_file, err_file)) => (Some(out_file), Some(err_file)),
                    None => (None, None),
                };
                let stdout = match Sink::pipe(
                    child.stdout.take(),
                    cap,
                    Stream::Stdout,
                    Arc::clone(&events),
                    stdout_tee,
                ) {
                    Ok(sink) => sink,
                    Err(e) => {
                        kill_spawned_child(&mut child, pid);
                        return Err(Error::Io(e));
                    }
                };
                let stderr = match Sink::pipe(
                    child.stderr.take(),
                    cap,
                    Stream::Stderr,
                    Arc::clone(&events),
                    stderr_tee,
                ) {
                    Ok(sink) => sink,
                    Err(e) => {
                        kill_spawned_child(&mut child, pid);
                        return Err(Error::Io(e));
                    }
                };
                (stdout, stderr)
            }
        };

        Ok(Self {
            id,
            pid,
            child: Some(child),
            stdin,
            stdout,
            stderr,
            status,
            exit: None,
            started_at: SystemTime::now(),
            ended_at: None,
            session_name,
            grace: opts.termination_grace,
            drain_timeout: opts.output_drain_timeout,
            events,
        })
    }

    /// A writable handle to the child's stdin, when [`StdinMode::Piped`] was
    /// requested and the pipe has not been taken.
    pub fn stdin(&mut self) -> Option<&mut ChildStdin> {
        self.stdin.as_mut()
    }

    /// Take the child's stdin handle, transferring ownership to the caller.
    pub fn take_stdin(&mut self) -> Option<ChildStdin> {
        self.stdin.take()
    }

    /// Write bytes to the child's stdin.
    ///
    /// Returns [`Error::InvalidArgs`] when stdin was not piped or has already
    /// been taken.
    pub fn write_stdin(&mut self, data: impl AsRef<[u8]>) -> Result<()> {
        let stdin = self
            .stdin
            .as_mut()
            .ok_or_else(|| Error::InvalidArgs("stdin is not piped; use StdinMode::Piped".into()))?;
        stdin.write_all(data.as_ref())?;
        stdin.flush()?;
        Ok(())
    }

    /// Close the child's stdin pipe without taking the handle.
    pub fn close_stdin(&mut self) {
        self.stdin.take();
    }

    /// SDK-side id.
    pub fn id(&self) -> &InstanceId {
        &self.id
    }

    /// OS process id.
    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// Value passed as `--name`, if any.
    pub fn session_name(&self) -> Option<&str> {
        self.session_name.as_deref()
    }

    /// When the process was spawned.
    pub fn started_at(&self) -> SystemTime {
        self.started_at
    }

    /// The status listener bound for this instance, if one was requested.
    pub fn status_listener(&self) -> Option<&StatusListener> {
        self.status.as_ref()
    }

    /// Exit status, once the process has been reaped.
    pub fn exit_status(&self) -> Option<ExitStatus> {
        self.exit
    }

    /// When the process was reaped, if it has exited.
    pub fn ended_at(&self) -> Option<SystemTime> {
        self.ended_at
    }

    /// Wall-clock duration, once the process has exited.
    pub fn duration(&self) -> Option<Duration> {
        self.ended_at?.duration_since(self.started_at).ok()
    }

    /// A fresh stream of live output chunks (piped capture only).
    ///
    /// Output produced before this call is not replayed; use an
    /// [`OutputObserver`] in [`SpawnOptions`] to observe from the first byte.
    /// Subscribers are lossy under backpressure: a full queue drops chunks
    /// rather than stalling the child's reader thread.
    pub fn subscribe_output(&self) -> Receiver<OutputEvent> {
        self.events.subscribe()
    }

    /// A fresh stream of status signals, when a status socket was bound.
    ///
    /// Like [`Instance::subscribe_output`], only signals produced after the
    /// subscription are delivered.
    pub fn subscribe_status(&self) -> Option<Receiver<Signal>> {
        self.status.as_ref().map(StatusListener::subscribe)
    }

    /// Unrecognised status-signal lines seen so far.
    pub fn unknown_signal_count(&self) -> u64 {
        self.status
            .as_ref()
            .map(StatusListener::unknown_count)
            .unwrap_or(0)
    }

    /// Latest run state, as last reported by a signal (or `Exited`).
    pub fn state(&self) -> InstanceState {
        if self.exit.is_some() {
            return InstanceState::Exited;
        }
        match &self.status {
            Some(listener) => listener.state(),
            None => InstanceState::Starting,
        }
    }

    /// Reap the child if it has exited, then report the state.
    pub fn poll(&mut self) -> Result<InstanceState> {
        self.try_reap()?;
        Ok(self.state())
    }

    /// Wait until the run state becomes `target`, the process exits, or
    /// `timeout` elapses.
    ///
    /// Returns the observed state. `Exited` is returned even when it is not
    /// the requested target, so callers can distinguish "gone" from "still
    /// waiting". A timeout only applies while the process is still alive.
    pub fn wait_for_state(
        &mut self,
        target: InstanceState,
        timeout: Option<Duration>,
    ) -> Result<InstanceState> {
        let deadline = timeout.map(|t| Instant::now() + t);
        loop {
            self.try_reap()?;
            let state = self.state();
            if state == target || state == InstanceState::Exited {
                return Ok(state);
            }
            if let Some(deadline) = deadline
                && Instant::now() >= deadline
            {
                return Err(Error::Timeout(timeout.unwrap_or_default()));
            }
            thread::sleep(Duration::from_millis(5));
        }
    }

    /// Wait up to `timeout` for the child to exit.
    ///
    /// On timeout the child is killed and [`Error::Timeout`] returned: an
    /// agent left running is worse than a reported failure.
    pub fn wait(&mut self, timeout: Option<Duration>) -> Result<ExitStatus> {
        let deadline = timeout.map(|t| Instant::now() + t);
        loop {
            self.try_reap()?;
            if let Some(status) = self.exit {
                return Ok(status);
            }
            if let Some(deadline) = deadline
                && Instant::now() >= deadline
            {
                let _ = self.kill();
                return Err(Error::Timeout(timeout.unwrap_or_default()));
            }
            thread::sleep(Duration::from_millis(5));
        }
    }

    /// [`Instance::wait`] followed by [`Instance::output`].
    pub fn wait_output(&mut self, timeout: Option<Duration>) -> Result<(ExitStatus, Output)> {
        let status = self.wait(timeout)?;
        Ok((status, self.output()))
    }

    /// Collected output, waiting at most `output_drain_timeout` for the reader
    /// threads to observe EOF.
    ///
    /// Output is complete after the child and its process group are gone. If a
    /// descendant that escaped the process group keeps a pipe open, the return
    /// is partial and [`Output::truncated`] is set.
    pub fn output(&mut self) -> Output {
        let deadline = Instant::now() + self.drain_timeout;
        let (stdout, out_truncated) = self.stdout.read_until(deadline);
        let (stderr, err_truncated) = self.stderr.read_until(deadline);
        Output {
            stdout,
            stderr,
            truncated: out_truncated || err_truncated,
        }
    }

    /// Ask the child's process group to stop (`SIGTERM`), then kill it after
    /// the grace period.
    pub fn terminate(&mut self) -> Result<()> {
        if self.exit.is_some() {
            return Ok(());
        }
        self.signal_term();
        let deadline = Instant::now() + self.grace;
        while Instant::now() < deadline {
            self.try_reap()?;
            if self.exit.is_some() {
                return Ok(());
            }
            thread::sleep(Duration::from_millis(10));
        }
        self.kill()
    }

    /// Kill (`SIGKILL`) the child's process group and reap the child.
    pub fn kill(&mut self) -> Result<()> {
        let Some(mut child) = self.child.take() else {
            self.try_reap()?;
            return Ok(());
        };
        #[cfg(unix)]
        let group_killed = self.signal_kill_group();
        #[cfg(not(unix))]
        let group_killed = false;
        if !group_killed {
            let _ = child.kill();
        }
        let status = child.wait()?;
        self.exit = Some(ExitStatus::from_std(status));
        self.ended_at = Some(SystemTime::now());
        Ok(())
    }

    fn try_reap(&mut self) -> Result<()> {
        if self.exit.is_some() {
            return Ok(());
        }
        let Some(child) = self.child.as_mut() else {
            return Ok(());
        };
        let Some(status) = child.try_wait()? else {
            return Ok(());
        };
        // The direct child is gone. Its process group may still contain tool
        // or MCP descendants; kill them while the pgid is guaranteed valid.
        #[cfg(unix)]
        self.signal_kill_group();
        self.exit = Some(ExitStatus::from_std(status));
        self.ended_at = Some(SystemTime::now());
        self.child = None;
        Ok(())
    }

    #[cfg(unix)]
    fn signal_term(&self) {
        // SIGTERM is what makes a graceful agent shutdown possible; std only
        // exposes SIGKILL via `Child::kill`. The negative pid targets the
        // process group created at spawn time.
        unsafe {
            libc::kill(-(self.pid as libc::pid_t), libc::SIGTERM);
        }
    }

    #[cfg(not(unix))]
    fn signal_term(&self) {
        // No SIGTERM on this platform: `terminate` falls through to `kill`.
    }

    #[cfg(unix)]
    fn signal_kill_group(&self) -> bool {
        unsafe { libc::kill(-(self.pid as libc::pid_t), libc::SIGKILL) == 0 }
    }
}

impl Drop for Instance {
    fn drop(&mut self) {
        if self.exit.is_none() || self.child.is_some() {
            let _ = self.kill();
        }
        // Detached readers must not call a user observer after the instance is
        // gone.
        self.events.close();
        let deadline = Instant::now() + self.drain_timeout;
        let _ = self.stdout.read_until(deadline);
        let _ = self.stderr.read_until(deadline);
    }
}

#[cfg(unix)]
pub(crate) fn kill_group(pid: u32, signal: i32) -> bool {
    unsafe { libc::kill(-(pid as libc::pid_t), signal) == 0 }
}

#[cfg(not(unix))]
#[allow(dead_code)]
pub(crate) fn kill_group(_pid: u32, _signal: i32) -> bool {
    false
}

pub(crate) fn create_capture_dir(dir: &Path) -> Result<()> {
    if dir.exists() {
        return Ok(());
    }
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(dir)?;
    Ok(())
}

fn create_capture_file(path: &Path) -> std::io::Result<File> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

pub(crate) fn absolute_socket_path(path: &Path) -> PathBuf {
    if path.is_relative() {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    } else {
        path.to_path_buf()
    }
}

fn kill_spawned_child(child: &mut Child, pid: u32) {
    #[cfg(unix)]
    if kill_group(pid, libc::SIGKILL) {
        let _ = child.wait();
        return;
    }
    #[cfg(not(unix))]
    let _ = pid;
    let _ = child.kill();
    let _ = child.wait();
}

#[derive(Debug)]
struct Sink {
    pipe: Option<Pipe>,
    file: Option<PathBuf>,
    cap: usize,
}

impl Sink {
    fn pipe<R>(
        reader: Option<R>,
        cap: usize,
        stream: Stream,
        events: Arc<OutputBus>,
        tee: Option<File>,
    ) -> std::io::Result<Self>
    where
        R: Read + Send + 'static,
    {
        Ok(Self {
            pipe: match reader {
                Some(reader) => Some(Pipe::spawn(reader, cap, stream, events, tee)?),
                None => None,
            },
            file: None,
            cap,
        })
    }

    fn file(path: PathBuf, cap: usize) -> Self {
        Self {
            pipe: None,
            file: Some(path),
            cap,
        }
    }

    fn read_until(&mut self, deadline: Instant) -> (String, bool) {
        if let Some(pipe) = self.pipe.as_ref() {
            return pipe.read_until(deadline);
        }
        let Some(path) = self.file.clone() else {
            return (String::new(), false);
        };
        read_capped(&path, self.cap)
    }
}

fn read_capped(path: &Path, cap: usize) -> (String, bool) {
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(_) => return (String::new(), false),
    };
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    let mut truncated = false;
    loop {
        match file.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                let room = cap.saturating_sub(buf.len());
                let take = room.min(n);
                buf.extend_from_slice(&chunk[..take]);
                if take < n {
                    truncated = true;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    (String::from_utf8_lossy(&buf).into_owned(), truncated)
}

pub(crate) fn decode_utf8(pending: &mut Vec<u8>, flush: bool) -> Option<String> {
    let mut text = String::new();
    loop {
        match std::str::from_utf8(pending) {
            Ok(valid) => {
                text.push_str(valid);
                pending.clear();
                break;
            }
            Err(error) => {
                let valid = error.valid_up_to();
                if valid > 0 {
                    text.push_str(std::str::from_utf8(&pending[..valid]).unwrap_or_default());
                    pending.drain(..valid);
                }
                match error.error_len() {
                    Some(len) => {
                        text.push_str(&String::from_utf8_lossy(&pending[..len]));
                        pending.drain(..len);
                    }
                    None => {
                        if flush {
                            text.push_str(&String::from_utf8_lossy(pending));
                            pending.clear();
                        }
                        break;
                    }
                }
            }
        }
    }
    (!text.is_empty()).then_some(text)
}

#[derive(Debug, Default)]
struct PipeState {
    buf: Vec<u8>,
    truncated: bool,
    done: bool,
}

struct Pipe {
    state: Arc<(Mutex<PipeState>, Condvar)>,
    /// Detached on drop: a reader blocked on a pipe held open by an escaped
    /// descendant must not pin `output()` or `Drop`.
    _thread: Option<JoinHandle<()>>,
}

impl fmt::Debug for Pipe {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Pipe").finish_non_exhaustive()
    }
}

impl Pipe {
    fn spawn<R>(
        mut reader: R,
        cap: usize,
        stream: Stream,
        events: Arc<OutputBus>,
        mut tee: Option<File>,
    ) -> std::io::Result<Self>
    where
        R: Read + Send + 'static,
    {
        let state = Arc::new((Mutex::new(PipeState::default()), Condvar::new()));
        let thread_state = Arc::clone(&state);
        let handle = thread::Builder::new()
            .name("zerostack-sdk-pipe".into())
            .spawn(move || {
                let (lock, changed) = &*thread_state;
                let mut pending = Vec::new();
                let mut chunk = [0u8; 8192];
                let mut failed = false;
                loop {
                    match reader.read(&mut chunk) {
                        Ok(0) => break,
                        Ok(n) => {
                            if let Some(file) = tee.as_mut()
                                && let Err(_) = file.write_all(&chunk[..n])
                            {
                                failed = true;
                            }
                            pending.extend_from_slice(&chunk[..n]);
                            if let Some(text) = decode_utf8(&mut pending, false) {
                                events.publish(OutputEvent { stream, text });
                            }
                            let mut state = lock_mutex(lock);
                            let room = cap.saturating_sub(state.buf.len());
                            let take = room.min(n);
                            state.buf.extend_from_slice(&chunk[..take]);
                            if take < n {
                                state.truncated = true;
                            }
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(_) => {
                            failed = true;
                            break;
                        }
                    }
                }
                if let Some(text) = decode_utf8(&mut pending, true) {
                    events.publish(OutputEvent { stream, text });
                }
                let mut state = lock_mutex(lock);
                state.done = true;
                if failed {
                    state.truncated = true;
                }
                changed.notify_all();
            })?;
        Ok(Self {
            state,
            _thread: Some(handle),
        })
    }

    fn read_until(&self, deadline: Instant) -> (String, bool) {
        let (lock, changed) = &*self.state;
        let mut state = lock_mutex(lock);
        while !state.done {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let (next, timeout) = wait_timeout(changed, state, deadline - now);
            state = next;
            if timeout.timed_out() && !state.done {
                break;
            }
        }
        let truncated = state.truncated || !state.done;
        (String::from_utf8_lossy(&state.buf).into_owned(), truncated)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_unique_and_filename_safe() {
        let a = InstanceId::new();
        let b = InstanceId::new();
        assert_ne!(a, b);
        assert!(
            a.as_str()
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-')
        );
    }

    #[test]
    fn serde_roundtrips_ids_and_spawn_options() {
        let id = InstanceId::new();
        assert_eq!(serde_json::to_string(&id).unwrap(), format!("\"{id}\""));
        assert_eq!(
            serde_json::from_str::<InstanceId>("\"zs-1\"")
                .unwrap()
                .as_str(),
            "zs-1"
        );

        for raw in [
            "",
            ".",
            "..",
            "../escape",
            "/etc/passwd",
            "a/b",
            "a\\b",
            "a\0b",
        ] {
            let json = serde_json::to_string(raw).unwrap();
            assert!(
                serde_json::from_str::<InstanceId>(&json).is_err(),
                "{raw:?} must be rejected"
            );
        }

        let opts = SpawnOptions::default()
            .session_name("s")
            .files_in("/tmp/out");
        let json = serde_json::to_string(&opts).unwrap();
        let back: SpawnOptions = serde_json::from_str(&json).unwrap();
        assert_eq!(back.capture, opts.capture);
        assert_eq!(back.session_name, opts.session_name);
        assert!(back.output_observer.is_none());

        let mut bad = serde_json::to_value(SpawnOptions::default()).unwrap();
        bad["id"] = serde_json::json!("../../escape");
        assert!(serde_json::from_value::<SpawnOptions>(bad).is_err());
    }

    #[test]
    fn output_text_trims_when_default_is_empty() {
        assert_eq!(Output::default().text(), "");
    }

    struct BlockingReader(mpsc::Receiver<Vec<u8>>);

    impl Read for BlockingReader {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            match self.0.recv() {
                Ok(data) => {
                    let n = data.len().min(buf.len());
                    buf[..n].copy_from_slice(&data[..n]);
                    Ok(n)
                }
                Err(_) => Ok(0),
            }
        }
    }

    #[test]
    fn pipe_reads_are_bounded_when_the_writer_never_closes() {
        let (tx, rx) = mpsc::channel();
        let events = OutputBus::new(None, 16);
        let pipe = Pipe::spawn(BlockingReader(rx), 16, Stream::Stdout, events, None).unwrap();

        let started = Instant::now();
        let (out, truncated) = pipe.read_until(Instant::now() + Duration::from_millis(50));
        assert!(started.elapsed() < Duration::from_secs(1));
        assert!(out.is_empty());
        assert!(truncated);
        drop(tx);
    }

    #[test]
    fn utf8_decoder_waits_for_a_split_code_point() {
        let mut pending = vec![0xC3];
        assert_eq!(decode_utf8(&mut pending, false), None);
        assert_eq!(pending, [0xC3]);

        pending.push(0xA9);
        assert_eq!(decode_utf8(&mut pending, false).as_deref(), Some("é"));
        assert!(pending.is_empty());
    }

    #[test]
    fn utf8_decoder_flushes_incomplete_or_invalid_tail() {
        let mut pending = vec![0xC3];
        assert_eq!(decode_utf8(&mut pending, true).as_deref(), Some("\u{FFFD}"));
        assert!(pending.is_empty());

        let mut pending = vec![0xFF, b'a'];
        assert_eq!(
            decode_utf8(&mut pending, false).as_deref(),
            Some("\u{FFFD}a")
        );
        assert!(pending.is_empty());
    }

    #[test]
    fn utf8_decoder_preserves_valid_text_around_invalid_bytes() {
        let mut pending = vec![b'a', 0xFF, b'b'];
        assert_eq!(
            decode_utf8(&mut pending, false).as_deref(),
            Some("a\u{FFFD}b")
        );
        assert!(pending.is_empty());
    }

    #[test]
    fn read_capped_with_a_zero_cap_reads_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("output.txt");
        std::fs::write(&path, "abcdef").unwrap();
        assert_eq!(read_capped(&path, 0), (String::new(), true));
    }

    #[test]
    fn utf8_decoder_returns_nothing_for_empty_input() {
        let mut pending = Vec::new();
        assert_eq!(decode_utf8(&mut pending, false), None);
        assert_eq!(decode_utf8(&mut pending, true), None);
        assert!(pending.is_empty());
    }

    #[test]
    fn read_capped_limits_and_flags_large_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("output.txt");
        std::fs::write(&path, "abcdefghij").unwrap();

        assert_eq!(
            read_capped(&path, 4),
            ("abcd".to_string(), true),
            "the cap truncates the in-memory copy"
        );
        assert_eq!(read_capped(&path, 100), ("abcdefghij".to_string(), false));
        assert_eq!(
            read_capped(&dir.path().join("missing"), 10),
            (String::new(), false)
        );
    }

    #[test]
    fn absolute_socket_paths_are_resolved_against_the_sdk_cwd() {
        let relative = absolute_socket_path(Path::new("run.sock"));
        assert!(relative.is_absolute(), "{}", relative.display());
        assert!(relative.ends_with("run.sock"));
        assert_eq!(
            absolute_socket_path(Path::new("/tmp/run.sock")),
            PathBuf::from("/tmp/run.sock")
        );
    }

    #[test]
    fn output_text_trims_only_the_end() {
        let output = Output {
            stdout: "  answer \n\n".into(),
            ..Output::default()
        };
        assert_eq!(output.text(), "  answer");
    }
}
