//! Shared setup for the examples.
//!
//! The examples are small stages of "Shipshape", a fictional release
//! assistant. Each one runs in a sandbox under `target/zerostack-examples/`,
//! so it never touches the repository or the user's real session data.

#![allow(dead_code)]

use std::path::{Path, PathBuf};

use zerostack_client_sdk::error::Result;
use zerostack_client_sdk::{Command, PermissionMode};

/// Sandbox directory for one example, created on demand.
pub fn workspace(example: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("target")
        .join("zerostack-examples")
        .join(example);
    std::fs::create_dir_all(&dir).expect("create example workspace");
    dir
}

/// A zerostack command rooted in `workspace`, with an isolated data directory.
///
/// Resolution follows the SDK: `ZS_BIN`, then `zerostack` on `PATH`.
pub fn command(workspace: &Path, permission: PermissionMode) -> Result<Command> {
    Ok(Command::discover()?
        .cwd(workspace)
        .data_dir(workspace.join("data"))
        .permission(permission))
}

/// Write a demo file, creating parent directories.
pub fn write_file(root: &Path, relative: &str, contents: &str) {
    let path = root.join(relative);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("create demo directory");
    }
    std::fs::write(&path, contents).expect("write demo file");
}

/// Short introductory banner.
pub fn banner(example: &str, purpose: &str) {
    println!("Shipshape :: {example}");
    println!("{purpose}");
    println!("Artifacts: target/zerostack-examples/{example} (set ZS_BIN to pick a binary)\n");
}

/// A short-lived status socket path.
///
/// Unix socket paths are limited to roughly 100 bytes, so keep this out of a
/// deep workspace path. The pid keeps concurrent example runs apart; a stale
/// socket from a crashed run is safely replaced by `StatusListener::bind`.
pub fn socket_path(example: &str) -> PathBuf {
    let base = if Path::new("/tmp").is_dir() {
        PathBuf::from("/tmp")
    } else {
        std::env::temp_dir()
    };
    base.join(format!(
        "zerostack-example-{example}-{}.sock",
        std::process::id()
    ))
}

/// Print a titled section separator.
pub fn section(title: &str) {
    println!("\n--- {title} ---");
}

/// Print one aligned label/value pair.
pub fn fact(label: &str, value: impl std::fmt::Display) {
    println!("{label:<14} {value}");
}

/// Trim `text` to a readable preview.
pub fn preview(text: &str, max_chars: usize) -> String {
    let trimmed = text.trim();
    let mut chars = trimmed.chars();
    let preview: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{preview}...")
    } else {
        preview
    }
}
