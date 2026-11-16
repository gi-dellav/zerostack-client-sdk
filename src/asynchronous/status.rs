//! Async run-state observation through zerostack's `--status-socket` protocol.

#[cfg(unix)]
pub use unix::AsyncStatusListener;

#[cfg(not(unix))]
pub use fallback::AsyncStatusListener;

#[cfg(unix)]
mod unix {
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use tokio::io::{AsyncBufReadExt, BufReader};
    use tokio::net::UnixListener;
    use tokio::sync::{mpsc, watch};
    use tokio::task::JoinHandle;

    use crate::status::{InstanceState, Signal, apply};
    use crate::sync::lock;
    use crate::error::{Error, Result};

    const SUBSCRIBER_QUEUE: usize = 1024;

    /// An asynchronously served `--status-socket` endpoint.
    ///
    /// Bind it, pass [`AsyncStatusListener::path`] to
    /// [`crate::Command::status_socket`], then spawn an
    /// [`crate::asynchronous::AsyncInstance`]. [`AsyncStatusListener::state`] is the latest
    /// run state; [`AsyncStatusListener::subscribe`] streams signals.
    ///
    /// Dropping the listener unlinks the socket and aborts the accept task.
    #[derive(Debug)]
    pub struct AsyncStatusListener {
        path: PathBuf,
        identity: (u64, u64),
        inner: Arc<Inner>,
        task: Option<JoinHandle<()>>,
    }

    #[derive(Debug)]
    struct Inner {
        state: watch::Sender<InstanceState>,
        subs: Mutex<Vec<mpsc::Sender<Signal>>>,
        unknown: AtomicU64,
        stop: AtomicBool,
    }

    impl AsyncStatusListener {
        /// Bind `path`, replacing only a stale socket left by a crashed peer.
        ///
        /// A regular file, symlink, directory, or live socket at `path` is
        /// refused. Missing parent directories are created with mode 0700; an
        /// existing parent is left untouched. The socket itself is restricted
        /// to the owner.
        pub async fn bind(path: impl Into<PathBuf>) -> Result<Self> {
            let path = path.into();
            let (listener, identity) = crate::socket::bind_listener(&path)?;
            if let Err(e) = listener.set_nonblocking(true) {
                crate::socket::unlink_if_owned(&path, identity);
                return Err(Error::Io(e));
            }
            let listener = match UnixListener::from_std(listener) {
                Ok(listener) => listener,
                Err(e) => {
                    crate::socket::unlink_if_owned(&path, identity);
                    return Err(Error::Io(e));
                }
            };
            let (state, _) = watch::channel(InstanceState::Starting);
            let inner = Arc::new(Inner {
                state,
                subs: Mutex::new(Vec::new()),
                unknown: AtomicU64::new(0),
                stop: AtomicBool::new(false),
            });
            let task_inner = Arc::clone(&inner);
            let task = match tokio::runtime::Handle::try_current() {
                Ok(handle) => Some(handle.spawn(accept_loop(listener, task_inner))),
                Err(e) => {
                    crate::socket::unlink_if_owned(&path, identity);
                    return Err(Error::Io(std::io::Error::other(e)));
                }
            };
            Ok(Self {
                path,
                identity,
                inner,
                task,
            })
        }

        /// The socket path to hand to zerostack.
        pub fn path(&self) -> &Path {
            &self.path
        }

        /// Latest run state.
        pub fn state(&self) -> InstanceState {
            *self.inner.state.borrow()
        }

        /// Wait until the state becomes `target`, or `timeout` elapses.
        ///
        /// A listener only ever reports signal-driven states; `Exited` is set
        /// by [`crate::asynchronous::AsyncInstance`] and must be awaited through that type.
        pub async fn wait_for_state(
            &self,
            target: InstanceState,
            timeout: Option<Duration>,
        ) -> Result<InstanceState> {
            let mut state = self.inner.state.subscribe();
            let wait = async {
                loop {
                    let current = *state.borrow_and_update();
                    if current == target {
                        return Ok(current);
                    }
                    if state.changed().await.is_err() {
                        return Err(Error::Protocol("status listener stopped".into()));
                    }
                }
            };
            match timeout {
                Some(timeout) => tokio::time::timeout(timeout, wait)
                    .await
                    .map_err(|_| Error::Timeout(timeout))?,
                None => wait.await,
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
        pub fn subscribe(&self) -> mpsc::Receiver<Signal> {
            let (tx, rx) = mpsc::channel(SUBSCRIBER_QUEUE);
            lock(&self.inner.subs).push(tx);
            rx
        }
    }

    impl Drop for AsyncStatusListener {
        fn drop(&mut self) {
            self.inner.stop.store(true, Ordering::SeqCst);
            if let Some(task) = self.task.take() {
                task.abort();
            }
            crate::socket::unlink_if_owned(&self.path, self.identity);
        }
    }

    async fn accept_loop(listener: UnixListener, inner: Arc<Inner>) {
        loop {
            if inner.stop.load(Ordering::SeqCst) {
                break;
            }
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            if inner.stop.load(Ordering::SeqCst) {
                break;
            }
            let connection_inner = Arc::clone(&inner);
            tokio::spawn(async move {
                let mut reader = BufReader::new(stream);
                let mut line = String::new();
                match tokio::time::timeout(Duration::from_secs(1), reader.read_line(&mut line))
                    .await
                {
                    Ok(Ok(_)) => {}
                    _ => return,
                }
                if connection_inner.stop.load(Ordering::SeqCst) {
                    return;
                }
                let line = line.trim_end_matches(['\r', '\n']);
                if line.is_empty() {
                    return;
                }
                dispatch(&connection_inner, Signal::parse(line));
            });
        }
    }

    fn dispatch(inner: &Inner, signal: Signal) {
        let current = *inner.state.borrow();
        let next = apply(current, &signal);
        if next != current {
            inner.state.send_replace(next);
        }
        if matches!(signal, Signal::Unknown(_)) {
            inner.unknown.fetch_add(1, Ordering::Relaxed);
        }
        let mut subs = lock(&inner.subs);
        subs.retain(|tx| match tx.try_send(signal.clone()) {
            Ok(()) | Err(mpsc::error::TrySendError::Full(_)) => true,
            Err(mpsc::error::TrySendError::Closed(_)) => false,
        });
    }
}

#[cfg(not(unix))]
mod fallback {
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    use tokio::sync::mpsc;

    use crate::status::{InstanceState, Signal};
    use crate::error::{Error, Result};

    /// Non-Unix stand-in: the status protocol requires Unix domain sockets.
    #[derive(Debug)]
    pub struct AsyncStatusListener {
        path: PathBuf,
    }

    impl AsyncStatusListener {
        /// Always fails: no Unix domain sockets on this platform.
        pub async fn bind(path: impl Into<PathBuf>) -> Result<Self> {
            let _ = path.into();
            Err(Error::Unsupported {
                feature: "status signals".into(),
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
        pub async fn wait_for_state(
            &self,
            target: InstanceState,
            timeout: Option<Duration>,
        ) -> Result<InstanceState> {
            if target == InstanceState::Starting {
                return Ok(InstanceState::Starting);
            }
            let _ = timeout;
            Err(Error::Unsupported {
                feature: "status signals".into(),
                hint: "the --status-socket protocol requires Unix domain sockets".into(),
            })
        }

        /// Lines this listener did not recognise (always 0).
        pub fn unknown_count(&self) -> u64 {
            0
        }

        /// A stream that never yields.
        pub fn subscribe(&self) -> mpsc::Receiver<Signal> {
            mpsc::channel(1).1
        }
    }
}
