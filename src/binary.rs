//! Locating the `zerostack` executable and probing what it can do.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command as StdCommand, Stdio};
use std::sync::OnceLock;

use crate::{Error, Result};

/// Environment variable that overrides executable discovery.
pub const ENV_BIN: &str = "ZS_BIN";

/// What a `zerostack` build advertises in `--help`.
///
/// Feature-gated flags are simply absent from `--help` when the build lacks
/// them, so flag presence is the probe. Entries are the long flags verbatim,
/// e.g. `--status-socket`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Capabilities {
    /// Version string as printed by `--version` (`1.8.5`), when readable.
    pub version: Option<String>,
    /// Every long flag the binary accepted in `--help`.
    pub flags: BTreeSet<String>,
}

impl Capabilities {
    /// Whether the build knows `flag` (pass it with the leading `--`).
    pub fn has(&self, flag: &str) -> bool {
        self.flags.contains(flag)
    }

    /// ACP server mode (`--acp`).
    pub fn acp(&self) -> bool {
        self.has("--acp")
    }

    /// Headless loop mode (`--loop`).
    pub fn loop_mode(&self) -> bool {
        self.has("--loop")
    }

    /// Run-state reporting over a Unix socket (`--status-socket`).
    pub fn status_signals(&self) -> bool {
        self.has("--status-socket")
    }

    /// Git worktree integration (`--worktree`).
    pub fn git_worktree(&self) -> bool {
        self.has("--worktree")
    }

    /// MCP servers (`--custom-mcp`).
    pub fn mcp(&self) -> bool {
        self.has("--custom-mcp")
    }

    /// Advisor model (`--advisor`).
    pub fn advisor(&self) -> bool {
        self.has("--advisor")
    }

    /// Lifecycle hooks (`--no-hooks`).
    pub fn hooks(&self) -> bool {
        self.has("--no-hooks")
    }

    /// Fail unless the build supports `flag`, naming the Cargo feature to rebuild with.
    pub fn require(&self, flag: &str, feature: &'static str) -> Result<()> {
        if self.has(flag) {
            return Ok(());
        }
        Err(Error::Unsupported {
            feature,
            hint: format!(
                "rebuild zerostack with `cargo install zerostack --features {feature}` \
                 (missing CLI flag {flag})"
            ),
        })
    }
}

/// A resolved `zerostack` executable, plus its cached `--help` probe.
#[derive(Debug)]
pub struct Binary {
    path: PathBuf,
    caps: OnceLock<Capabilities>,
}

impl Binary {
    /// An explicit path. The file is not touched until the binary is used.
    pub fn at(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            caps: OnceLock::new(),
        }
    }

    /// Resolve `ZS_BIN`, else the first `zerostack` executable on `PATH`.
    pub fn discover() -> Result<Self> {
        if let Some(raw) = std::env::var_os(ENV_BIN)
            && !raw.is_empty()
        {
            return Ok(Self::at(PathBuf::from(raw)));
        }
        let path = std::env::var_os("PATH").unwrap_or_default();
        for dir in std::env::split_paths(&path) {
            let candidate = dir.join(EXE_NAME);
            if is_executable(&candidate) {
                return Ok(Self::at(candidate));
            }
        }
        Err(Error::BinaryNotFound)
    }

    /// Path to the executable.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// `zerostack --version`, parsed down to the bare version string.
    pub fn version(&self) -> Result<String> {
        let out = self.run_help_flag("--version")?;
        parse_version(&out)
            .ok_or_else(|| Error::Protocol(format!("unparsable `--version` output: {out:?}")))
    }

    /// Probe (and cache) `--help` / `--version`.
    pub fn capabilities(&self) -> Result<&Capabilities> {
        if let Some(caps) = self.caps.get() {
            return Ok(caps);
        }
        let help = self.run_help_flag("--help")?;
        let mut caps = Capabilities::parse_help(&help);
        caps.version = parse_version(&self.run_help_flag("--version").unwrap_or_default());
        Ok(self.caps.get_or_init(|| caps))
    }

    fn run_help_flag(&self, flag: &str) -> Result<String> {
        let out = StdCommand::new(&self.path)
            .arg(flag)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .map_err(|e| {
                if e.kind() == std::io::ErrorKind::NotFound {
                    Error::BinaryNotFound
                } else {
                    Error::Spawn(e)
                }
            })?;
        if !out.status.success() {
            return Err(Error::Exit {
                code: out.status.code(),
                stderr_tail: tail(&String::from_utf8_lossy(&out.stderr)),
            });
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }
}

impl Capabilities {
    /// Extract long flags from clap's `--help` rendering.
    fn parse_help(help: &str) -> Self {
        let mut flags = BTreeSet::new();
        for line in help.lines() {
            let trimmed = line.trim_start();
            if !trimmed.starts_with('-') {
                continue;
            }
            for token in trimmed.split([',', ' ', '\t']) {
                let token = token.trim();
                let Some(rest) = token.strip_prefix("--") else {
                    continue;
                };
                let name = rest
                    .split(['=', '[', ' ', '\t'])
                    .next()
                    .unwrap_or_default()
                    .trim();
                if !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
                    flags.insert(format!("--{name}"));
                }
            }
        }
        Self {
            version: None,
            flags,
        }
    }
}

#[cfg(windows)]
const EXE_NAME: &str = "zerostack.exe";
#[cfg(not(windows))]
const EXE_NAME: &str = "zerostack";

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    match std::fs::metadata(path) {
        Ok(meta) => meta.is_file() && meta.permissions().mode() & 0o111 != 0,
        Err(_) => false,
    }
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}

fn parse_version(out: &str) -> Option<String> {
    out.split_whitespace().last().map(|v| v.to_string())
}

fn tail(s: &str) -> String {
    const MAX: usize = 2000;
    let trimmed = s.trim_end();
    if trimmed.len() <= MAX {
        return trimmed.to_string();
    }
    let start = trimmed.len() - MAX;
    let start = trimmed
        .char_indices()
        .map(|(i, _)| i)
        .find(|i| *i >= start)
        .unwrap_or(trimmed.len());
    trimmed[start..].to_string()
}

impl From<&Binary> for OsString {
    fn from(b: &Binary) -> Self {
        b.path().as_os_str().to_os_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_flags_from_help() {
        let help = "\
Minimal coding agent

Usage: zerostack [OPTIONS] [MESSAGE]...

Arguments:
  [MESSAGE]...  Prompt message(s)

Options:
  -p, --print
          Print response and exit
      --sandbox-network[=<SANDBOX_NETWORK>]
          Allow sandboxed bash commands to use the network
      --custom-mcp <NAME=COMMAND ...>
          Add a stdio MCP server
  -h, --help
          Print help
";
        let caps = Capabilities::parse_help(help);
        assert!(caps.has("--print"));
        assert!(caps.has("--sandbox-network"));
        assert!(caps.has("--custom-mcp"));
        assert!(caps.has("--help"));
        assert!(!caps.has("--acp"));
        assert!(!caps.has("--loop"));
        // No value/placeholder junk made it into the set.
        assert!(
            caps.flags
                .iter()
                .all(|f| !f.contains('=') && !f.contains('<'))
        );
    }

    #[test]
    fn parses_version_tail() {
        assert_eq!(parse_version("zerostack 1.8.5\n").as_deref(), Some("1.8.5"));
        assert_eq!(
            parse_version("zerostack 1.8.5-dev+abc").as_deref(),
            Some("1.8.5-dev+abc")
        );
        assert_eq!(parse_version(""), None);
    }

    #[test]
    fn require_names_the_feature() {
        let caps = Capabilities::default();
        let err = caps.require("--acp", "acp").unwrap_err();
        assert!(err.to_string().contains("--features acp"), "{err}");
    }
}
