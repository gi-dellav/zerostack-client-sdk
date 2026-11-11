//! Rust SDK for managing `zerostack` instances (CLI processes).
//!
//! Three layers, each usable on its own:
//!
//! * [`Binary`] + [`Command`] — find the executable, probe its [`Capabilities`],
//!   build a typed command line, and preflight feature-gated flags.
//! * [`Instance`] — spawn, observe run state through `--status-socket`, stream
//!   live output, capture output, stop cleanly. [`Run`] wraps the common
//!   one-shot `-p` case, [`Fleet`] manages many instances at once, and
//!   [`Conversation`] keeps a multi-turn session across runs.
//! * [`Agent`] — a named, checkpointed wrapper around a command. It records
//!   per-attempt JSON checkpoints, exposes per-turn usage, resumes sessions,
//!   and drives save→run→check retry loops through [`Loop`].
//! * [`SessionStore`] — read the session files those runs leave on disk,
//!   including typed tool calls/results and token/cost totals.
//!
//! The SDK never drives the interactive TUI (it needs a terminal) and never
//! sets `--pure-stdout`: with `-p` alone, stdout carries just the response.
//!
//! ```no_run
//! use zerostack_client_sdk::{Binary, Command, PermissionMode, Run};
//!
//! # fn main() -> zerostack_client_sdk::Result<()> {
//! let binary = Binary::discover()?;
//! let cmd = Command::new(&binary).permission(PermissionMode::ReadOnly);
//! let out = Run::print(&cmd, "list the files in this repo")?;
//! println!("{}", out.text);
//! # Ok(())
//! # }
//! ```
//!
//! Headless modes deny every permission prompt (`-p`/`--loop` have no one to
//! ask), so pick a [`PermissionMode`] explicitly instead of relying on prompts.
//!
//! The SDK requires zerostack >= [`MIN_ZEROSTACK_VERSION`]. Spawning preflights
//! validity, the minimum version, and every feature-gated flag in the command.
//!
//! Enable the optional `async` feature for a native-Tokio API: `AsyncInstance`,
//! `AsyncStatusListener`, `AsyncRun`, `AsyncFleet`, `AsyncConversation`,
//! `AsyncSessionStore`, `AsyncAgent`, and `AsyncLoop`.
//!
//! [`Binary::install`] runs zerostack's upstream install script (Linux and
//! macOS) and returns a [`Binary`] pointing at the installed executable.
//!
//! The SDK's data types derive `Serialize`/`Deserialize`; session files are
//! read with serde throughout.
//!
//! Supported platforms are Linux, macOS, FreeBSD, OpenBSD, NetBSD, and
//! DragonFly BSD. Everything else is rejected at compile time.

#[cfg(not(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly",
)))]
compile_error!(
    "zerostack-client-sdk supports Linux, macOS, FreeBSD, OpenBSD, NetBSD, and DragonFly BSD only"
);

mod error;
mod path;
mod session_lock;
mod sync;

#[cfg(feature = "async")]
pub mod asynchronous;

#[cfg(unix)]
mod socket;

pub mod agent;
pub mod binary;
pub mod command;
pub mod conversation;
pub mod fleet;
pub mod instance;
pub mod r#loop;
pub mod run;
pub mod sessions;
pub mod status;
pub mod system_prompt;

pub use agent::{
    AGENT_CHECKPOINT_VERSION, Agent, AgentCheckpoint, AgentCheckpointStatus, AgentCheckpoints,
    AgentOutput, Usage,
};
pub use binary::{Binary, Capabilities, ENV_BIN, INSTALL_SCRIPT_URL, MIN_ZEROSTACK_VERSION};
pub use command::{Command, Mode, PermissionMode, provider_api_key_env};
pub use conversation::Conversation;
pub use error::{Error, Result};
pub use fleet::{Fleet, FleetOptions, InstanceSnapshot};
pub use instance::{
    Capture, ExitStatus, Instance, InstanceId, Output, OutputEvent, OutputObserver, SpawnOptions,
    Stream,
};
pub use r#loop::{Loop, LoopAttempt, LoopFailure, LoopOptions, LoopOutcome};
pub use run::{
    DEFAULT_SESSION_TIMEOUT, DEFAULT_TIMEOUT, PrintOutput, Run, RunOptions, SessionOutput,
};
pub use sessions::{
    CompactionRecord, MessageRole, PermissionAllowEntry, PromptRef, PromptSource,
    SessionMessageRecord, SessionRecord, SessionStore, ToolRecord,
};
pub use status::{InstanceState, Signal, StatusListener, apply};
pub use system_prompt::SystemPrompt;

#[cfg(feature = "async")]
pub use asynchronous::{
    AsyncAgent, AsyncConversation, AsyncFleet, AsyncInstance, AsyncLoop, AsyncRun,
    AsyncSessionStore, AsyncStatusListener,
};
