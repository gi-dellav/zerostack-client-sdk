//! One managed `zerostack` process: spawn, observe, collect output, stop.

use std::fmt;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime};

use crate::status::{InstanceState, Signal, StatusListener};
use crate::{Binary, Command, Error, Mode, Result};

static NEXT_ID: AtomicU64 = AtomicU64::new(0);

/// SDK-side identifier for one instance.
///
/// Not a zerostack session id: it is assigned before the process starts and is
/// also a safe filename component.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct InstanceId(String);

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
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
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
#[derive(Debug, Clone, PartialEq, Eq)]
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

    fn call(&self, event: &OutputEvent) {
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
}

impl OutputBus {
    fn new(observer: Option<OutputObserver>) -> Arc<Self> {
        Arc::new(Self {
            observer,
            subscribers: Mutex::new(Vec::new()),
        })
    }

    fn subscribe(&self) -> Receiver<OutputEvent> {
        let (tx, rx) = mpsc::sync_channel(1024);
        self.subscribers.lock().unwrap().push(tx);
        rx
    }

    fn publish(&self, event: OutputEvent) {
        if let Some(observer) = &self.observer {
            observer.call(&event);
        }
        let mut subscribers = self.subscribers.lock().unwrap();
        subscribers.retain(|tx| match tx.try_send(event.clone()) {
            Ok(()) | Err(TrySendError::Full(_)) => true,
            Err(TrySendError::Disconnected(_)) => false,
        });
    }
}

/// Where the child's stdout/stderr go.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Capture {
    /// Drained by reader threads into memory, capped at
    /// [`SpawnOptions::max_output_bytes`]. Default.
    Piped,
    /// Written to `<dir>/<instance-id>.stdout` and `.stderr` so a long run
    /// cannot grow the SDK's heap.
    Files {
        /// Directory for the capture files; created on spawn.
        dir: PathBuf,
    },
}

/// Per-instance spawn settings.
#[derive(Debug, Clone)]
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
    /// Pre-assigned id (default: minted at spawn). Lets a manager know the id
    /// before the process starts, e.g. to derive socket and session names.
    pub id: Option<InstanceId>,
    /// Called for every stdout/stderr chunk while `Capture::Piped` is active.
    ///
    /// Live events are not produced for `Capture::Files`: the child writes
    /// directly to the capture files, so there is no reader thread to observe.
    pub output_observer: Option<OutputObserver>,
}

impl Default for SpawnOptions {
    fn default() -> Self {
        Self {
            capture: Capture::Piped,
            status_socket: None,
            session_name: None,
            max_output_bytes: 1 << 20,
            termination_grace: Duration::from_secs(5),
            id: None,
            output_observer: None,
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

    /// Capture to files under `dir`.
    pub fn files_in(mut self, dir: impl Into<PathBuf>) -> Self {
        self.capture = Capture::Files { dir: dir.into() };
        self
    }

    /// Observe live output chunks.
    pub fn output_observer(mut self, observer: OutputObserver) -> Self {
        self.output_observer = Some(observer);
        self
    }
}

/// How a process ended.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ExitStatus {
    /// Exit code, or `None` when it was killed by a signal.
    pub code: Option<i32>,
    /// Whether the process exited successfully.
    pub success: bool,
    /// Signal that terminated the process, when applicable.
    pub signal: Option<i32>,
}

impl ExitStatus {
    fn from_std(status: std::process::ExitStatus) -> Self {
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
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Output {
    /// Collected stdout.
    pub stdout: String,
    /// Collected stderr.
    pub stderr: String,
    /// At least one stream hit the byte cap or was cut off.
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
/// The SDK owns the child: dropping the instance kills and reaps it, so a
/// panicking caller never leaves a stray agent behind.
#[derive(Debug)]
pub struct Instance {
    id: InstanceId,
    pid: u32,
    child: Option<Child>,
    stdout: Sink,
    stderr: Sink,
    status: Option<StatusListener>,
    exit: Option<ExitStatus>,
    started_at: SystemTime,
    ended_at: Option<SystemTime>,
    session_name: Option<String>,
    grace: Duration,
    events: Arc<OutputBus>,
}

impl Instance {
    /// Spawn `command`, applying `opts` (status socket, session name, capture).
    ///
    /// The command is validated first, so an impossible argv never starts a
    /// process.
    pub fn spawn(command: &Command, mut opts: SpawnOptions) -> Result<Self> {
        let id = opts.id.clone().unwrap_or_default();
        let events = OutputBus::new(opts.output_observer.take());
        let mut command = command.clone();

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
                let listener = StatusListener::bind(path)?;
                command = command.status_socket(path);
                Some(listener)
            }
            None => None,
        };

        if command.mode_flag() == Mode::Loop {
            // `--loop` is behind a non-default Cargo feature; fail with the
            // rebuild hint instead of an opaque clap error.
            Binary::at(command.program())
                .capabilities()?
                .require("--loop", "loop")?;
        }

        let mut std_command = command.std_command()?;
        let cap = opts.max_output_bytes;

        std_command.stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut capture_files = None;
        match &opts.capture {
            Capture::Piped => {}
            Capture::Files { dir } => {
                std::fs::create_dir_all(dir)?;
                let out_path = dir.join(format!("{id}.stdout"));
                let err_path = dir.join(format!("{id}.stderr"));
                std_command.stdout(Stdio::from(File::create(&out_path)?));
                std_command.stderr(Stdio::from(File::create(&err_path)?));
                capture_files = Some((out_path, err_path));
            }
        }

        let mut child = std_command.spawn().map_err(Error::Spawn)?;
        let pid = child.id();

        let (stdout, stderr) = match capture_files {
            Some((out_path, err_path)) => (Sink::file(out_path, cap), Sink::file(err_path, cap)),
            None => (
                Sink::pipe(
                    child.stdout.take(),
                    cap,
                    Stream::Stdout,
                    Arc::clone(&events),
                ),
                Sink::pipe(
                    child.stderr.take(),
                    cap,
                    Stream::Stderr,
                    Arc::clone(&events),
                ),
            ),
        };

        Ok(Self {
            id,
            pid,
            child: Some(child),
            stdout,
            stderr,
            status,
            exit: None,
            started_at: SystemTime::now(),
            ended_at: None,
            session_name,
            grace: opts.termination_grace,
            events,
        })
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

    /// Collected output. Only complete once the child has exited: the reader
    /// threads (and the pipe EOF) need the process gone.
    pub fn output(&mut self) -> Output {
        let (stdout, out_truncated) = self.stdout.read();
        let (stderr, err_truncated) = self.stderr.read();
        Output {
            stdout,
            stderr,
            truncated: out_truncated || err_truncated,
        }
    }

    /// Ask the child to stop (`SIGTERM`), then kill it after the grace period.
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

    /// Kill (`SIGKILL`) and reap the child.
    pub fn kill(&mut self) -> Result<()> {
        let Some(mut child) = self.child.take() else {
            self.try_reap()?;
            return Ok(());
        };
        let _ = child.kill();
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
        if let Some(status) = child.try_wait()? {
            self.exit = Some(ExitStatus::from_std(status));
            self.ended_at = Some(SystemTime::now());
            self.child = None;
        }
        Ok(())
    }

    #[cfg(unix)]
    fn signal_term(&self) {
        // SIGTERM is what makes a graceful agent shutdown possible; std only
        // exposes SIGKILL via `Child::kill`.
        unsafe {
            libc::kill(self.pid as libc::pid_t, libc::SIGTERM);
        }
    }

    #[cfg(not(unix))]
    fn signal_term(&self) {
        // No SIGTERM on this platform: `terminate` falls through to `kill`.
    }
}

impl Drop for Instance {
    fn drop(&mut self) {
        if self.exit.is_none() && self.child.is_some() {
            let _ = self.kill();
        }
        // Reader threads end at pipe EOF, which the kill guarantees; joining
        // here keeps them from outliving the instance.
        let _ = self.stdout.read();
        let _ = self.stderr.read();
    }
}

#[derive(Debug)]
struct Sink {
    pipe: Option<Pipe>,
    file: Option<PathBuf>,
    cap: usize,
}

impl Sink {
    fn pipe<R>(reader: Option<R>, cap: usize, stream: Stream, events: Arc<OutputBus>) -> Self
    where
        R: Read + Send + 'static,
    {
        Self {
            pipe: reader.map(|r| Pipe::spawn(r, cap, stream, events)),
            file: None,
            cap,
        }
    }

    fn file(path: PathBuf, cap: usize) -> Self {
        Self {
            pipe: None,
            file: Some(path),
            cap,
        }
    }

    fn read(&mut self) -> (String, bool) {
        if let Some(pipe) = self.pipe.as_mut() {
            return pipe.join();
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

fn decode_utf8(pending: &mut Vec<u8>, flush: bool) -> Option<String> {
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

#[derive(Debug)]
struct Pipe {
    handle: Option<JoinHandle<(String, bool)>>,
    result: Option<(String, bool)>,
}

impl Pipe {
    fn spawn<R>(mut reader: R, cap: usize, stream: Stream, events: Arc<OutputBus>) -> Self
    where
        R: Read + Send + 'static,
    {
        let handle = thread::Builder::new()
            .name("zerostack-sdk-pipe".into())
            .spawn(move || {
                let mut buf = Vec::new();
                let mut pending = Vec::new();
                let mut chunk = [0u8; 8192];
                let mut truncated = false;
                loop {
                    match reader.read(&mut chunk) {
                        Ok(0) => break,
                        Ok(n) => {
                            pending.extend_from_slice(&chunk[..n]);
                            if let Some(text) = decode_utf8(&mut pending, false) {
                                events.publish(OutputEvent { stream, text });
                            }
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
                if let Some(text) = decode_utf8(&mut pending, true) {
                    events.publish(OutputEvent { stream, text });
                }
                (String::from_utf8_lossy(&buf).into_owned(), truncated)
            })
            .ok();
        Self {
            handle,
            result: None,
        }
    }

    fn join(&mut self) -> (String, bool) {
        if let Some(result) = &self.result {
            return result.clone();
        }
        let result = match self.handle.take() {
            Some(handle) => handle.join().unwrap_or_default(),
            None => (String::new(), false),
        };
        self.result = Some(result.clone());
        result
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
    fn output_text_trims_when_default_is_empty() {
        assert_eq!(Output::default().text(), "");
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
}
