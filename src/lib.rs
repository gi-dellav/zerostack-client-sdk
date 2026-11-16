//! Rust SDK for managing `zerostack` CLI processes.
//!
//! # Features
//!
//! * [`Binary`] discovery, installation, capability probing, and preflight checks.
//! * [`Command`] typed argument building with [`PermissionMode`] and feature-gated
//!   flag validation.
//! * [`Instance`] spawning, live output streaming, capture, status observation,
//!   and clean shutdown.
//! * Higher-level helpers: [`Run`](run::Run), [`Fleet`](fleet::Fleet),
//!   [`Conversation`](conversation::Conversation), [`Agent`](agent::Agent), and
//!   [`Loop`](crate::loop::Loop).
//! * Session and checkpoint persistence through
//!   [`SessionStore`](sessions::SessionStore) and pluggable
//!   [`CheckpointStore`](agent::CheckpointStore).
//! * An optional native-Tokio API behind the `async` feature.
//!
//! # Example
//!
//! ```no_run
//! use zerostack_client_sdk::{Command, PermissionMode};
//!
//! # fn main() -> zerostack_client_sdk::error::Result<()> {
//! let cmd = Command::new(false)?.permission(PermissionMode::ReadOnly);
//! let out = cmd.run("list the files in this repo")?;
//! println!("{}", out.text);
//! # Ok(())
//! # }
//! ```
//!
//! The SDK never drives the interactive TUI (it needs a terminal) and never
//! sets `--pure-stdout`: with `-p` alone, stdout carries just the response.
//! Headless modes deny every permission prompt, so pick a [`PermissionMode`]
//! explicitly instead of relying on prompts.
//!
//! The SDK requires zerostack >=
//! [`MIN_ZEROSTACK_VERSION`](crate::binary::MIN_ZEROSTACK_VERSION). Spawning
//! preflights validity, the minimum version, and every feature-gated flag in the
//! command. [`Command::new`] takes an `autoinstall` flag: with `true`, it
//! resolves an installed binary with [`Binary::discover`] and falls back to
//! [`Binary::install`]; with `false`, it only discovers and returns
//! [`Error::BinaryNotFound`](crate::error::Error::BinaryNotFound) when nothing
//! is installed. [`Command::discover`] and [`Command::from_binary`] are the
//! explicit forms.
//!
//! # Extension points
//!
//! * [`Command`] exposes raw argument builders, custom mode/permission flags,
//!   flag removal, and [`Command::require_feature`].
//! * [`Preflight`](binary::Preflight), [`SpawnOptions`](instance::SpawnOptions),
//!   [`SessionSource`](sessions::SessionSource), and
//!   [`CheckpointStore`](agent::CheckpointStore) are configurable.
//! * [`Loop`](crate::loop::Loop) supports fallible checks, adaptive prompts,
//!   attempt hooks, and backoff; the async API mirrors it through
//!   [`AsyncLoop`](asynchronous::AsyncLoop).
//!
//! # Platform support
//!
//! The crate builds on every platform `std` supports. Status sockets,
//! process-group shutdown, and the upstream installer return
//! [`Error::Unsupported`](error::Error::Unsupported) at runtime on non-Unix
//! targets.

pub mod error;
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

pub use binary::Binary;
pub use command::{Command, PermissionMode};
pub use instance::Instance;

#[cfg(all(doctest, feature = "async"))]
#[doc = include_str!("../README.md")]
pub struct ReadmeDoctests;
