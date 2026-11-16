//! One asynchronously managed `zerostack` process.

use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;

use super::AsyncStatusListener;
use crate::command::Command;
use crate::error::{Error, Result};
#[cfg(unix)]
use crate::instance::kill_group;
use crate::instance::{Capture, InstanceId};
use crate::instance::{
    ExitStatus, Output, OutputEvent, OutputObserver, SpawnOptions, Stream, absolute_socket_path,
    decode_utf8,
};
use crate::status::{InstanceState, Signal};
use crate::sync::lock as lock_mutex;

/// A running (or finished) zerostack process driven by Tokio.
///
/// The SDK owns the child: dropping the instance kills its process group and
/// aborts the output reader tasks. Descendants that daemonize into a new
/// session can escape.
#[derive(Debug)]
pub struct AsyncInstance {
    id: InstanceId,
    pid: u32,
    child: Option<tokio::process::Child>,
    stdin: Option<tokio::process::ChildStdin>,
    stdout: AsyncSink,
    stderr: AsyncSink,
    status: Option<AsyncStatusListener>,
    exit: Option<ExitStatus>,
    started_at: SystemTime,
    ended_at: Option<SystemTime>,
    session_name: Option<String>,
    grace: Duration,
    drain_timeout: Duration,
    events: Arc<AsyncOutputBus>,
}

impl AsyncInstance {
    /// Spawn `command`, applying `opts` asynchronously.
    ///
    /// Preflights the command through the binary's async capability probe,
    /// then starts it as the leader of a fresh process group on Unix.
    pub async fn spawn(command: &Command, mut opts: SpawnOptions) -> Result<Self> {
        let id = opts.id.clone().unwrap_or_default();
        if !crate::path::is_safe_component(id.as_str()) {
            return Err(Error::InvalidArgs(format!(
                "instance id {:?} is not a safe filename component",
                id.as_str()
            )));
        }
        let events = AsyncOutputBus::new(opts.output_observer.take(), opts.output_buffer);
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
                let path = absolute_socket_path(path);
                let listener = AsyncStatusListener::bind(&path).await?;
                command = command.status_socket(&path);
                Some(listener)
            }
            None => {
                if let Some(path) = command.status_socket_value().map(PathBuf::from) {
                    command = command.status_socket(absolute_socket_path(&path));
                }
                None
            }
        };

        command.check_binary_with_async(opts.preflight).await?;

        let mut std_command = command.std_command()?;
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            std_command.process_group(0);
        }
        if let Some(mode) = opts.stdin {
            std_command.stdin(match mode {
                crate::instance::StdinMode::Null => Stdio::null(),
                crate::instance::StdinMode::Inherit => Stdio::inherit(),
                crate::instance::StdinMode::Piped => Stdio::piped(),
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
                crate::instance::create_capture_dir(dir)?;
                let out_path = dir.join(format!("{id}.stdout"));
                let err_path = dir.join(format!("{id}.stderr"));
                let out_file = create_capture_file(&out_path).await?;
                let err_file = match create_capture_file(&err_path).await {
                    Ok(file) => file,
                    Err(e) => {
                        let _ = tokio::fs::remove_file(&out_path).await;
                        return Err(Error::Io(e));
                    }
                };
                std_command.stdout(Stdio::from(out_file.into_std().await));
                std_command.stderr(Stdio::from(err_file.into_std().await));
                capture_files = Some((out_path, err_path));
            }
            Capture::Tee { dir } => {
                crate::instance::create_capture_dir(dir)?;
                let out_path = dir.join(format!("{id}.stdout"));
                let err_path = dir.join(format!("{id}.stderr"));
                let out_file = create_capture_file(&out_path).await?;
                let err_file = match create_capture_file(&err_path).await {
                    Ok(file) => file,
                    Err(e) => {
                        let _ = tokio::fs::remove_file(&out_path).await;
                        return Err(Error::Io(e));
                    }
                };
                tee_files = Some((out_file, err_file));
            }
        }

        if let Some(hook) = &opts.spawn_hook {
            hook.call(&mut std_command);
        }

        let mut command = tokio::process::Command::from(std_command);
        if let Some(hook) = &opts.async_spawn_hook {
            hook.call(&mut command);
        }
        command.kill_on_drop(true);
        let mut child = command.spawn().map_err(Error::Spawn)?;
        let pid = child
            .id()
            .ok_or_else(|| Error::Protocol("spawned zerostack process has no process id".into()))?;
        let stdin = if opts.stdin == Some(crate::instance::StdinMode::Piped) {
            child.stdin.take()
        } else {
            None
        };

        let (stdout, stderr) = match capture_files {
            Some((out_path, err_path)) => (
                AsyncSink::file(out_path, cap),
                AsyncSink::file(err_path, cap),
            ),
            None => {
                let (stdout_tee, stderr_tee) = match tee_files {
                    Some((out_file, err_file)) => (Some(out_file), Some(err_file)),
                    None => (None, None),
                };
                (
                    AsyncSink::pipe(
                        child.stdout.take(),
                        cap,
                        Stream::Stdout,
                        Arc::clone(&events),
                        stdout_tee,
                    ),
                    AsyncSink::pipe(
                        child.stderr.take(),
                        cap,
                        Stream::Stderr,
                        Arc::clone(&events),
                        stderr_tee,
                    ),
                )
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

    /// A writable handle to the child's stdin, when [`crate::instance::StdinMode::Piped`]
    /// was requested and the pipe has not been taken.
    pub fn stdin(&mut self) -> Option<&mut tokio::process::ChildStdin> {
        self.stdin.as_mut()
    }

    /// Take the child's stdin handle, transferring ownership to the caller.
    pub fn take_stdin(&mut self) -> Option<tokio::process::ChildStdin> {
        self.stdin.take()
    }

    /// Write bytes to the child's stdin.
    ///
    /// Returns [`Error::InvalidArgs`] when stdin was not piped or has already
    /// been taken.
    pub async fn write_stdin(&mut self, data: impl AsRef<[u8]>) -> Result<()> {
        let stdin = self
            .stdin
            .as_mut()
            .ok_or_else(|| Error::InvalidArgs("stdin is not piped; use StdinMode::Piped".into()))?;
        stdin.write_all(data.as_ref()).await?;
        stdin.flush().await?;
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
    pub fn status_listener(&self) -> Option<&AsyncStatusListener> {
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
    /// Output produced before this call is not replayed. Subscribers are lossy
    /// under backpressure: a full queue drops chunks rather than stalling the
    /// child's reader task.
    pub fn subscribe_output(&self) -> mpsc::Receiver<OutputEvent> {
        self.events.subscribe()
    }

    /// A fresh stream of status signals, when a status socket was bound.
    pub fn subscribe_status(&self) -> Option<mpsc::Receiver<Signal>> {
        self.status.as_ref().map(AsyncStatusListener::subscribe)
    }

    /// Unrecognised status-signal lines seen so far.
    pub fn unknown_signal_count(&self) -> u64 {
        self.status
            .as_ref()
            .map(AsyncStatusListener::unknown_count)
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
    pub async fn wait_for_state(
        &mut self,
        target: InstanceState,
        timeout: Option<Duration>,
    ) -> Result<InstanceState> {
        let deadline = timeout.map(|timeout| Instant::now() + timeout);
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
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// Wait up to `timeout` for the child to exit.
    ///
    /// On timeout the process group is killed and [`Error::Timeout`] returned.
    pub async fn wait(&mut self, timeout: Option<Duration>) -> Result<ExitStatus> {
        if let Some(status) = self.exit {
            return Ok(status);
        }
        let Some(child) = self.child.as_mut() else {
            self.try_reap()?;
            return self
                .exit
                .ok_or_else(|| Error::Protocol("child disappeared without an exit status".into()));
        };

        let mut timed_out = false;
        let status = match timeout {
            Some(timeout) => match tokio::time::timeout(timeout, child.wait()).await {
                Ok(result) => result?,
                Err(_) => {
                    timed_out = true;
                    #[cfg(unix)]
                    kill_group(self.pid, libc::SIGKILL);
                    let _ = child.start_kill();
                    child.wait().await?
                }
            },
            None => child.wait().await?,
        };

        // The direct child is gone. Its process group may still contain tool
        // or MCP descendants; kill them while the pgid is guaranteed valid.
        self.signal_kill_group();
        let exit = ExitStatus::from_std(status);
        self.exit = Some(exit);
        self.ended_at = Some(SystemTime::now());
        self.child = None;
        if timed_out {
            Err(Error::Timeout(timeout.unwrap_or_default()))
        } else {
            Ok(exit)
        }
    }

    /// [`AsyncInstance::wait`] followed by [`AsyncInstance::output`].
    pub async fn wait_output(&mut self, timeout: Option<Duration>) -> Result<(ExitStatus, Output)> {
        let status = self.wait(timeout).await?;
        Ok((status, self.output().await))
    }

    /// Collected output, waiting at most `output_drain_timeout` for the reader
    /// tasks to observe EOF.
    pub async fn output(&mut self) -> Output {
        let deadline = tokio::time::Instant::now() + self.drain_timeout;
        let (stdout, out_truncated) = self.stdout.read_until(deadline).await;
        let (stderr, err_truncated) = self.stderr.read_until(deadline).await;
        Output {
            stdout,
            stderr,
            truncated: out_truncated || err_truncated,
        }
    }

    /// Ask the child's process group to stop (`SIGTERM`), then kill it after
    /// the grace period.
    pub async fn terminate(&mut self) -> Result<()> {
        if self.exit.is_some() {
            return Ok(());
        }
        #[cfg(unix)]
        {
            kill_group(self.pid, libc::SIGTERM);
        }
        let deadline = Instant::now() + self.grace;
        loop {
            self.try_reap()?;
            if self.exit.is_some() {
                return Ok(());
            }
            let now = Instant::now();
            if now >= deadline {
                return self.kill().await;
            }
            tokio::time::sleep((deadline - now).min(Duration::from_millis(10))).await;
        }
    }

    /// Kill (`SIGKILL`) the child's process group and reap the child.
    pub async fn kill(&mut self) -> Result<()> {
        if self.child.is_none() {
            self.try_reap()?;
            return Ok(());
        }
        #[cfg(unix)]
        let group_killed = kill_group(self.pid, libc::SIGKILL);
        #[cfg(not(unix))]
        let group_killed = false;

        let Some(child) = self.child.as_mut() else {
            return Ok(());
        };
        if !group_killed {
            let _ = child.start_kill();
        }
        let status = child.wait().await?;
        self.exit = Some(ExitStatus::from_std(status));
        self.ended_at = Some(SystemTime::now());
        self.child = None;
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
        self.signal_kill_group();
        self.exit = Some(ExitStatus::from_std(status));
        self.ended_at = Some(SystemTime::now());
        self.child = None;
        Ok(())
    }

    fn signal_kill_group(&self) {
        #[cfg(unix)]
        {
            kill_group(self.pid, libc::SIGKILL);
        }
    }
}

impl Drop for AsyncInstance {
    fn drop(&mut self) {
        if self.exit.is_none() {
            #[cfg(unix)]
            {
                kill_group(self.pid, libc::SIGKILL);
            }
            if let Some(child) = self.child.as_mut() {
                let _ = child.start_kill();
            }
        }
        self.events.close();
        self.stdout.abort();
        self.stderr.abort();
    }
}

#[derive(Debug)]
struct AsyncOutputBus {
    observer: Option<OutputObserver>,
    subscribers: Mutex<Vec<mpsc::Sender<OutputEvent>>>,
    closed: AtomicBool,
    capacity: usize,
}

impl AsyncOutputBus {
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

    fn subscribe(&self) -> mpsc::Receiver<OutputEvent> {
        let (tx, rx) = mpsc::channel(self.capacity);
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
            Ok(()) | Err(mpsc::error::TrySendError::Full(_)) => true,
            Err(mpsc::error::TrySendError::Closed(_)) => false,
        });
    }
}

#[derive(Debug)]
struct AsyncSink {
    pipe: Option<AsyncPipe>,
    file: Option<PathBuf>,
    cap: usize,
}

impl AsyncSink {
    fn pipe<R>(
        reader: Option<R>,
        cap: usize,
        stream: Stream,
        events: Arc<AsyncOutputBus>,
        tee: Option<tokio::fs::File>,
    ) -> Self
    where
        R: AsyncRead + Unpin + Send + 'static,
    {
        Self {
            pipe: reader.map(|reader| AsyncPipe::spawn(reader, cap, stream, events, tee)),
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

    fn abort(&mut self) {
        if let Some(pipe) = self.pipe.as_mut() {
            pipe.abort();
        }
    }

    async fn read_until(&self, deadline: tokio::time::Instant) -> (String, bool) {
        if let Some(pipe) = self.pipe.as_ref() {
            return pipe.read_until(deadline).await;
        }
        let Some(path) = self.file.clone() else {
            return (String::new(), false);
        };
        read_capped_async(&path, self.cap).await
    }
}

async fn create_capture_file(path: &Path) -> std::io::Result<tokio::fs::File> {
    let mut options = tokio::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        options.mode(0o600);
    }
    options.open(path).await
}

async fn read_capped_async(path: &Path, cap: usize) -> (String, bool) {
    let mut file = match tokio::fs::File::open(path).await {
        Ok(file) => file,
        Err(_) => return (String::new(), false),
    };
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    let mut truncated = false;
    loop {
        match file.read(&mut chunk).await {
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

#[derive(Debug, Default)]
struct AsyncPipeState {
    buf: Vec<u8>,
    truncated: bool,
    done: bool,
}

struct AsyncPipe {
    state: Arc<Mutex<AsyncPipeState>>,
    done: watch::Receiver<bool>,
    task: Option<JoinHandle<()>>,
}

impl fmt::Debug for AsyncPipe {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AsyncPipe").finish_non_exhaustive()
    }
}

impl AsyncPipe {
    fn spawn<R>(
        mut reader: R,
        cap: usize,
        stream: Stream,
        events: Arc<AsyncOutputBus>,
        mut tee: Option<tokio::fs::File>,
    ) -> Self
    where
        R: AsyncRead + Unpin + Send + 'static,
    {
        let state = Arc::new(Mutex::new(AsyncPipeState::default()));
        let thread_state = Arc::clone(&state);
        let (done_tx, done) = watch::channel(false);
        let task = tokio::spawn(async move {
            let mut pending = Vec::new();
            let mut chunk = [0u8; 8192];
            let mut failed = false;
            loop {
                match reader.read(&mut chunk).await {
                    Ok(0) => break,
                    Ok(n) => {
                        if let Some(file) = tee.as_mut()
                            && file.write_all(&chunk[..n]).await.is_err()
                        {
                            failed = true;
                        }
                        pending.extend_from_slice(&chunk[..n]);
                        if let Some(text) = decode_utf8(&mut pending, false) {
                            events.publish(OutputEvent { stream, text });
                        }
                        let mut state = lock_mutex(&thread_state);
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
            {
                let mut state = lock_mutex(&thread_state);
                state.done = true;
                if failed {
                    state.truncated = true;
                }
            }
            let _ = done_tx.send(true);
        });
        Self {
            state,
            done,
            task: Some(task),
        }
    }

    fn abort(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }

    async fn read_until(&self, deadline: tokio::time::Instant) -> (String, bool) {
        let mut done = self.done.clone();
        loop {
            if *done.borrow() {
                return self.snapshot();
            }
            let now = tokio::time::Instant::now();
            if now >= deadline {
                return self.snapshot();
            }
            if tokio::time::timeout(deadline - now, done.changed())
                .await
                .is_err()
            {
                return self.snapshot();
            }
        }
    }

    fn snapshot(&self) -> (String, bool) {
        let state = lock_mutex(&self.state);
        (
            String::from_utf8_lossy(&state.buf).into_owned(),
            state.truncated || !state.done,
        )
    }
}

impl Drop for AsyncPipe {
    fn drop(&mut self) {
        self.abort();
    }
}
