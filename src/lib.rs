//! Rust SDK for managing `zerostack` instances (CLI processes).
//!
//! Three layers, each usable on its own:
//!
//! * [`Binary`] + [`Command`] — find the executable, probe its
//!   [`Capabilities`],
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
//! use zerostack_client_sdk::{Command, PermissionMode};
//!
//! # fn main() -> zerostack_client_sdk::Result<()> {
//! let cmd = Command::new()?.permission(PermissionMode::ReadOnly);
//! let out = cmd.run("list the files in this repo")?;
//! println!("{}", out.text);
//! # Ok(())
//! # }
//! ```
//!
//! Headless modes deny every permission prompt (`-p`/`--loop` have no one to
//! ask), so pick a [`PermissionMode`] explicitly instead of relying on prompts.
//!
//! The SDK requires zerostack >= [`MIN_ZEROSTACK_VERSION`](crate::binary::MIN_ZEROSTACK_VERSION). Spawning preflights
//! validity, the minimum version, and every feature-gated flag in the command.
//!
//! Enable the optional `async` feature for a native-Tokio API: `AsyncInstance`,
//! `AsyncStatusListener`, `AsyncRun`, `AsyncFleet`, `AsyncConversation`,
//! `AsyncSessionStore`, `AsyncAgent`, and `AsyncLoop`.
//!
//! [`Command::new`] resolves an installed binary with [`Binary::discover`] and
//! falls back to [`Binary::install`] when none is found, so it can download and
//! run the upstream installer. Use [`Command::discover`] or
//! [`Command::from_binary`] when installation must not happen implicitly.
//!
//! [`Binary::install`] runs zerostack's upstream install script (Linux and
//! macOS) and returns a [`Binary`] pointing at the installed executable.
//!
//! The SDK's data types derive `Serialize`/`Deserialize`; session files are
//! read with serde throughout.
//!
//! # Extension points
//!
//! * [`Command`] exposes raw argument builders, custom mode/permission flags,
//!   flag removal, and [`Command::require_feature`] for forward compatibility.
//! * [`Preflight`] controls automatic spawn checks. Relaxing it is supported
//!   for forks and wrappers, but [`Preflight::Off`] is not recommended.
//! * [`SpawnOptions`] can pipe stdin, tee output to files, add per-spawn
//!   environment variables, and run a [`SpawnHook`] immediately before spawn.
//! * [`SessionSource`] and [`CheckpointStore`] make session and checkpoint
//!   persistence pluggable.
//! * [`Command`] is also the configured entry point: [`Command::run`],
//!   [`Command::agent`], and [`Command::conversation`] use the base command,
//!   while [`RunOptions`] carries reusable defaults and custom stores.
//! * [`Loop`] supports fallible checks, adaptive prompts, attempt hooks, and
//!   backoff. The async API mirrors these through [`AsyncLoop`].
//!
//! The crate builds on every platform `std` supports. Status sockets,
//! process-group shutdown, and the upstream installer return
//! [`Error::Unsupported`] at runtime on non-Unix targets.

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
    Agent, AgentCheckpoint, AgentCheckpointStatus, AgentCheckpoints, AgentOutput, CheckpointStore,
    Usage,
};
pub use binary::{Binary, Capabilities, Preflight};
pub use command::{ArgKind, ArgView, Command, Mode, PermissionMode};
pub use conversation::Conversation;
pub use error::{Error, Result};
pub use fleet::{Fleet, FleetOptions};
pub use instance::{
    Capture, Instance, InstanceId, Output, OutputEvent, OutputObserver, SpawnHook, SpawnOptions,
    StdinMode, Stream,
};
pub use r#loop::{Loop, LoopAttempt, LoopFailure, LoopOptions, LoopOutcome};
pub use run::{PrintOutput, Run, RunOptions, SessionOutput};
pub use sessions::{SessionRecord, SessionSource, SessionStore};
pub use system_prompt::SystemPrompt;

#[cfg(feature = "async")]
pub use asynchronous::{
    AsyncAgent, AsyncConversation, AsyncFleet, AsyncInstance, AsyncLoop, AsyncRun,
    AsyncSessionStore, AsyncStatusListener,
};
#[cfg(feature = "async")]
pub use instance::AsyncSpawnHook;
