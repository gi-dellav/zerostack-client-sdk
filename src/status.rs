//! Run-state observation through zerostack's `--status-socket` protocol.
//!
//! Protocol reference: `docs/STATUS_SIGNALS.md` in the zerostack repository.
//! The sender opens a fresh connection per message, writes one ASCII line and
//! closes; it blocks on `connect`/`write`, so the listener must be bound
//! *before* the child starts and its accept loop must never stall.

use std::fmt;

/// One status line emitted by zerostack.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Signal {
    /// A turn began.
    Start,
    /// A turn ended.
    Stop,
    /// A worktree merge conflict is prompting the user.
    GitConflict,
    /// The permission prompt is on screen; a human decision is pending.
    BlockedPermission,
    /// The wait reported by a `blocked:*` message ended.
    StateWorking,
    /// `blocked:<reason>` for a reason this version does not know.
    Blocked(String),
    /// `state:<state>` for a state this version does not know.
    State(String),
    /// Anything else: ignored by consumers, kept for diagnostics.
    Unknown(String),
}

impl Signal {
    /// Parse one line (trailing newline tolerated).
    pub fn parse(line: &str) -> Self {
        let line = line.trim_end_matches(['\r', '\n']).trim();
        match line {
            "start" => Signal::Start,
            "stop" => Signal::Stop,
            "git-conflict" => Signal::GitConflict,
            "blocked:permission" => Signal::BlockedPermission,
            "state:working" => Signal::StateWorking,
            other => match other.split_once(':') {
                Some(("blocked", reason)) => Signal::Blocked(reason.to_string()),
                Some(("state", state)) => Signal::State(state.to_string()),
                _ => Signal::Unknown(other.to_string()),
            },
        }
    }

    /// The exact wire form, without the newline.
    pub fn as_wire(&self) -> String {
        match self {
            Signal::Start => "start".into(),
            Signal::Stop => "stop".into(),
            Signal::GitConflict => "git-conflict".into(),
            Signal::BlockedPermission => "blocked:permission".into(),
            Signal::StateWorking => "state:working".into(),
            Signal::Blocked(reason) => format!("blocked:{reason}"),
            Signal::State(state) => format!("state:{state}"),
            Signal::Unknown(other) => other.clone(),
        }
    }
}

impl fmt::Display for Signal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.as_wire())
    }
}

/// What an instance is doing, as far as its status signals say.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstanceState {
    /// Spawned, no signal yet.
    Starting,
    /// Between `stop` and the next `start`.
    Idle,
    /// A turn is running.
    Working,
    /// Waiting for a human permission decision.
    WaitingPermission,
    /// The process is gone (set by [`crate::Instance`], never by a signal).
    Exited,
}

impl fmt::Display for InstanceState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            InstanceState::Starting => "starting",
            InstanceState::Idle => "idle",
            InstanceState::Working => "working",
            InstanceState::WaitingPermission => "waiting-permission",
            InstanceState::Exited => "exited",
        };
        f.write_str(s)
    }
}

/// Pure state transition: what `signal` means for `current`.
///
/// `git-conflict` is an attention event with no matching release signal, so it
/// leaves the run state alone. `state:working` after `stop` keeps the box
/// working: the doc calls that harmless and prefers showing `working` to
/// showing nothing.
pub fn apply(current: InstanceState, signal: &Signal) -> InstanceState {
    match signal {
        Signal::Start => InstanceState::Working,
        Signal::Stop => InstanceState::Idle,
        Signal::BlockedPermission => InstanceState::WaitingPermission,
        Signal::Blocked(_) => InstanceState::WaitingPermission,
        Signal::StateWorking => InstanceState::Working,
        Signal::State(_) => current,
        Signal::GitConflict | Signal::Unknown(_) => current,
    }
}

#[cfg(unix)]
pub use unix::StatusListener;

#[cfg(unix)]
mod unix {
    use std::io::{BufRead, BufReader};
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt};
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
    use std::sync::{Arc, Condvar, Mutex};
    use std::thread::{self, JoinHandle};
    use std::time::{Duration, Instant};

    use super::{InstanceState, Signal, apply};
    use crate::{Error, Result};

    /// Per-subscriber queue bound. `dispatch` never blocks: a slow subscriber
    /// loses signals instead of stalling the accept loop.
    const SUBSCRIBER_QUEUE: usize = 1024;

    /// A bound `--status-socket` endpoint.
    ///
    /// Bind it, pass [`StatusListener::path`] to
    /// [`crate::Command::status_socket`], then spawn. [`StatusListener::state`]
    /// is the latest run state; [`StatusListener::subscribe`] streams signals.
    ///
    /// Dropping the listener unlinks the socket and stops the accept loop.
    #[derive(Debug)]
    pub struct StatusListener {
        path: PathBuf,
        /// `(dev, ino)` of the socket this listener bound, so `Drop` never
        /// unlinks a replacement another listener bound at the same path.
        identity: (u64, u64),
        inner: Arc<Inner>,
        thread: Option<JoinHandle<()>>,
    }

    #[derive(Debug)]
    struct Inner {
        state: Mutex<InstanceState>,
        changed: Condvar,
        subs: Mutex<Vec<SyncSender<Signal>>>,
        unknown: AtomicU64,
        stop: AtomicBool,
    }

    impl StatusListener {
        /// Bind `path`, replacing only a stale socket left by a crashed peer.
        ///
        /// A regular file, symlink, directory, or a live socket at `path` is
        /// refused. Missing parent directories are created with mode 0700; an
        /// existing parent is left untouched (it may be a shared directory
        /// such as `/tmp`). The socket file itself is restricted to the owner,
        /// since connecting to it exposes the agent's activity timeline.
        pub fn bind(path: impl Into<PathBuf>) -> Result<Self> {
            let path = path.into();
            if let Some(parent) = path.parent()
                && !parent.as_os_str().is_empty()
                && !parent.exists()
            {
                let mut builder = std::fs::DirBuilder::new();
                builder.recursive(true);
                builder.mode(0o700);
                builder.create(parent)?;
            }
            // Replace only a stale socket. Never follow symlinks or unlink a
            // regular file, and never steal a socket another listener owns.
            match std::fs::symlink_metadata(&path) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(Error::Io(e)),
                Ok(metadata) => {
                    if !metadata.file_type().is_socket() {
                        return Err(Error::InvalidArgs(format!(
                            "status socket path {} exists and is not a socket",
                            path.display()
                        )));
                    }
                    match UnixStream::connect(&path) {
                        Ok(_) => {
                            return Err(Error::InvalidArgs(format!(
                                "status socket {} is already in use",
                                path.display()
                            )));
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => {
                            // A crashed listener leaves the inode behind; every
                            // later signal would be dropped with ECONNREFUSED.
                            match std::fs::remove_file(&path) {
                                Ok(()) => {}
                                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                                Err(e) => return Err(Error::Io(e)),
                            }
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                        Err(e) => return Err(Error::Io(e)),
                    }
                }
            }

            let listener = UnixListener::bind(&path)?;
            let (identity, mut perms) = match std::fs::metadata(&path) {
                Ok(metadata) => ((metadata.dev(), metadata.ino()), metadata.permissions()),
                Err(e) => {
                    let _ = std::fs::remove_file(&path);
                    return Err(Error::Io(e));
                }
            };
            perms.set_mode(0o600);
            if let Err(e) = std::fs::set_permissions(&path, perms) {
                let _ = std::fs::remove_file(&path);
                return Err(Error::Io(e));
            }
            let inner = Arc::new(Inner {
                state: Mutex::new(InstanceState::Starting),
                changed: Condvar::new(),
                subs: Mutex::new(Vec::new()),
                unknown: AtomicU64::new(0),
                stop: AtomicBool::new(false),
            });

            let thread_inner = Arc::clone(&inner);
            let thread = match thread::Builder::new()
                .name(format!("zerostack-status:{}", path.display()))
                .spawn(move || accept_loop(listener, thread_inner))
            {
                Ok(thread) => thread,
                Err(e) => {
                    let _ = std::fs::remove_file(&path);
                    return Err(Error::Io(e));
                }
            };

            Ok(Self {
                path,
                identity,
                inner,
                thread: Some(thread),
            })
        }

        /// The socket path to hand to zerostack.
        pub fn path(&self) -> &Path {
            &self.path
        }

        /// Latest run state.
        pub fn state(&self) -> InstanceState {
            *self.inner.state.lock().unwrap()
        }

        /// Wait until the state becomes `target`, or `timeout` elapses.
        ///
        /// A listener only ever reports signal-driven states; `Exited` is set
        /// by [`crate::Instance`] and must be awaited through that type.
        pub fn wait_for_state(
            &self,
            target: InstanceState,
            timeout: Option<Duration>,
        ) -> Result<InstanceState> {
            let deadline = timeout.map(|t| Instant::now() + t);
            let mut state = self.inner.state.lock().unwrap();
            loop {
                if *state == target {
                    return Ok(*state);
                }
                match deadline {
                    Some(deadline) => {
                        let now = Instant::now();
                        if now >= deadline {
                            return Err(Error::Timeout(timeout.unwrap_or_default()));
                        }
                        let (guard, _) = self
                            .inner
                            .changed
                            .wait_timeout(state, deadline - now)
                            .unwrap();
                        state = guard;
                    }
                    None => {
                        state = self.inner.changed.wait(state).unwrap();
                    }
                }
            }
        }

        /// Lines that were not part of this protocol version.
        pub fn unknown_count(&self) -> u64 {
            self.inner.unknown.load(Ordering::Relaxed)
        }

        /// A fresh stream of signals. Senders are dropped when the listener
        /// drops.
        ///
        /// Queues are bounded: a subscriber that falls behind loses signals
        /// rather than blocking the child's status sender.
        pub fn subscribe(&self) -> Receiver<Signal> {
            let (tx, rx) = mpsc::sync_channel(SUBSCRIBER_QUEUE);
            self.inner.subs.lock().unwrap().push(tx);
            rx
        }
    }

    impl Drop for StatusListener {
        fn drop(&mut self) {
            self.inner.stop.store(true, Ordering::SeqCst);
            if let Some(handle) = self.thread.take() {
                let _ = handle.join();
            }
            // Only unlink the socket this listener bound: the path may have
            // been replaced (e.g. after an external unlink and rebind).
            let same_socket = std::fs::symlink_metadata(&self.path)
                .map(|metadata| (metadata.dev(), metadata.ino()) == self.identity)
                .unwrap_or(false);
            if same_socket {
                let _ = std::fs::remove_file(&self.path);
            }
        }
    }

    fn accept_loop(listener: UnixListener, inner: Arc<Inner>) {
        let fd = listener.as_raw_fd();
        loop {
            if inner.stop.load(Ordering::SeqCst) {
                break;
            }
            let mut pollfd = libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            };
            let ready = unsafe { libc::poll(&mut pollfd, 1, 100) };
            if ready < 0 {
                if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                break;
            }
            if ready == 0 {
                continue;
            }
            let Ok((stream, _)) = listener.accept() else {
                break;
            };
            if inner.stop.load(Ordering::SeqCst) {
                break;
            }
            // A client that connects but never sends must not pin the accept
            // loop (and therefore `Drop`) forever. The protocol sender writes
            // its line immediately, so a short bound is safe.
            let _ = stream.set_read_timeout(Some(Duration::from_secs(1)));
            let mut line = String::new();
            if BufReader::new(stream).read_line(&mut line).is_err() {
                continue;
            }
            let line = line.trim_end_matches(['\r', '\n']);
            if line.is_empty() {
                continue;
            }
            dispatch(&inner, Signal::parse(line));
        }
    }

    fn dispatch(inner: &Inner, signal: Signal) {
        {
            let mut state = inner.state.lock().unwrap();
            let next = apply(*state, &signal);
            if next != *state {
                *state = next;
                inner.changed.notify_all();
            }
        }
        if matches!(signal, Signal::Unknown(_)) {
            inner.unknown.fetch_add(1, Ordering::Relaxed);
        }
        let mut subs = inner.subs.lock().unwrap();
        subs.retain(|tx| match tx.try_send(signal.clone()) {
            Ok(()) | Err(TrySendError::Full(_)) => true,
            Err(TrySendError::Disconnected(_)) => false,
        });
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn inner() -> Arc<Inner> {
            Arc::new(Inner {
                state: Mutex::new(InstanceState::Starting),
                changed: Condvar::new(),
                subs: Mutex::new(Vec::new()),
                unknown: AtomicU64::new(0),
                stop: AtomicBool::new(false),
            })
        }

        #[test]
        fn full_subscriber_queues_do_not_block_dispatch() {
            let inner = inner();
            let (tx, rx) = mpsc::sync_channel(1);
            tx.try_send(Signal::Start).unwrap();
            inner.subs.lock().unwrap().push(tx);

            dispatch(&inner, Signal::Stop);

            assert_eq!(*inner.state.lock().unwrap(), InstanceState::Idle);
            assert_eq!(inner.subs.lock().unwrap().len(), 1);
            assert_eq!(rx.recv().unwrap(), Signal::Start);
        }
    }
}

#[cfg(not(unix))]
pub use fallback::StatusListener;

#[cfg(not(unix))]
mod fallback {
    use std::path::{Path, PathBuf};
    use std::sync::mpsc::{self, Receiver};
    use std::time::Duration;

    use super::{InstanceState, Signal};
    use crate::{Error, Result};

    /// Non-Unix stand-in: zerostack's status protocol is a Unix socket, so the
    /// listener can never be bound here.
    #[derive(Debug)]
    pub struct StatusListener {
        path: PathBuf,
    }

    impl StatusListener {
        /// Always fails: no Unix domain sockets on this platform.
        pub fn bind(path: impl Into<PathBuf>) -> Result<Self> {
            let _ = path.into();
            Err(Error::Unsupported {
                feature: "status signals",
                hint: "the --status-socket protocol requires Unix domain sockets".into(),
            })
        }

        /// The path this listener would have used.
        pub fn path(&self) -> &Path {
            &self.path
        }

        /// Always [`InstanceState::Starting`].
        pub fn state(&self) -> InstanceState {
            InstanceState::Starting
        }

        /// Wait for a signal-driven state (never succeeds on this platform).
        pub fn wait_for_state(
            &self,
            target: InstanceState,
            timeout: Option<Duration>,
        ) -> Result<InstanceState> {
            if target == InstanceState::Starting {
                return Ok(InstanceState::Starting);
            }
            let _ = timeout;
            Err(Error::Unsupported {
                feature: "status signals",
                hint: "the --status-socket protocol requires Unix domain sockets".into(),
            })
        }

        /// Lines this listener did not recognise (always 0).
        pub fn unknown_count(&self) -> u64 {
            0
        }

        /// A stream that never yields.
        pub fn subscribe(&self) -> Receiver<Signal> {
            mpsc::channel().1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_known_and_future_signals() {
        assert_eq!(Signal::parse("start"), Signal::Start);
        assert_eq!(Signal::parse("stop\n"), Signal::Stop);
        assert_eq!(Signal::parse("git-conflict"), Signal::GitConflict);
        assert_eq!(
            Signal::parse("blocked:permission"),
            Signal::BlockedPermission
        );
        assert_eq!(Signal::parse("state:working"), Signal::StateWorking);
        assert_eq!(
            Signal::parse("blocked:chain"),
            Signal::Blocked("chain".into())
        );
        assert_eq!(Signal::parse("state:idle"), Signal::State("idle".into()));
        assert_eq!(
            Signal::parse("nonsense"),
            Signal::Unknown("nonsense".into())
        );
    }

    #[test]
    fn wire_roundtrip() {
        for s in [
            Signal::Start,
            Signal::Stop,
            Signal::GitConflict,
            Signal::BlockedPermission,
            Signal::StateWorking,
            Signal::Blocked("chain".into()),
            Signal::State("idle".into()),
        ] {
            assert_eq!(Signal::parse(&s.as_wire()), s);
        }
    }

    #[test]
    fn documented_ordering_drives_the_state_machine() {
        let mut state = InstanceState::Starting;
        for (signal, expected) in [
            (Signal::Start, InstanceState::Working),
            (Signal::BlockedPermission, InstanceState::WaitingPermission),
            (Signal::StateWorking, InstanceState::Working),
            (Signal::Stop, InstanceState::Idle),
        ] {
            state = apply(state, &signal);
            assert_eq!(state, expected, "after {signal}");
        }
    }

    #[test]
    fn working_after_stop_keeps_the_box_working() {
        let state = apply(InstanceState::Idle, &Signal::StateWorking);
        assert_eq!(state, InstanceState::Working);
        // ... and `stop` still wins as the run boundary.
        assert_eq!(apply(state, &Signal::Stop), InstanceState::Idle);
    }

    #[test]
    fn git_conflict_is_not_a_run_state() {
        assert_eq!(
            apply(InstanceState::Working, &Signal::GitConflict),
            InstanceState::Working
        );
        assert_eq!(
            apply(InstanceState::Starting, &Signal::Unknown("x".into())),
            InstanceState::Starting
        );
    }
}
