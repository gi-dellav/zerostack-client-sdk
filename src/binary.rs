//! Locating the `zerostack` executable and probing what it can do.

use std::collections::BTreeSet;
use std::ffi::OsString;
#[cfg(unix)]
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command as StdCommand, Stdio};
use std::sync::{Arc, OnceLock};

use crate::command::Command;
use crate::error::{Error, Result};

/// Environment variable that overrides executable discovery.
pub const ENV_BIN: &str = "ZS_BIN";

/// Oldest `zerostack` release this SDK is built against.
pub const MIN_ZEROSTACK_VERSION: &str = "1.8.0";

/// The upstream zerostack installation script.
pub const INSTALL_SCRIPT_URL: &str =
    "https://raw.githubusercontent.com/gi-dellav/zerostack/main/install.sh";

/// How much of the automatic spawn preflight to run.
///
/// The default is [`Preflight::Full`]. Relaxing it is useful for forks,
/// wrappers, and builds whose version string is not parseable, but it gives up
/// the SDK's guarantee that a command only starts when the binary supports it.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, Default, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum Preflight {
    /// Validate the command, enforce the binary's minimum version, and check
    /// every known feature-gated flag. The default.
    #[default]
    Full,
    /// Validate the command and enforce the minimum version, but do not check
    /// feature-gated flags.
    VersionOnly,
    /// Only validate the command locally; never probe the binary.
    ///
    /// This is not recommended: an unsupported flag or an old binary fails when
    /// the child parses its arguments instead of before spawn.
    Off,
}

/// What a `zerostack` build advertises in `--help`.
///
/// Feature-gated flags are simply absent from `--help` when the build lacks
/// them, so flag presence is the probe. Entries are the long flags verbatim,
/// e.g. `--status-socket`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[non_exhaustive]
pub struct Capabilities {
    /// Version string as printed by `--version` (`1.8.7`), when readable.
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
    pub fn require(&self, flag: &str, feature: &str) -> Result<()> {
        if self.has(flag) {
            return Ok(());
        }
        Err(Error::Unsupported {
            feature: feature.to_string(),
            hint: format!(
                "rebuild zerostack with `cargo install zerostack --features {feature}` \
                 (missing CLI flag {flag})"
            ),
        })
    }

    /// Fail unless this build is at least [`MIN_ZEROSTACK_VERSION`].
    pub fn ensure_min_version(&self) -> Result<()> {
        self.ensure_min_version_at_least(MIN_ZEROSTACK_VERSION)
    }

    /// Fail unless this build is at least `minimum`.
    pub fn ensure_min_version_at_least(&self, minimum: &str) -> Result<()> {
        let Some(found) = self.version.as_deref() else {
            return Err(Error::Unsupported {
                feature: "zerostack-version".into(),
                hint: format!(
                    "could not determine the zerostack version; \
                     this SDK requires zerostack >= {minimum}"
                ),
            });
        };
        if version_at_least(found, minimum) {
            return Ok(());
        }
        Err(Error::Unsupported {
            feature: "zerostack-version".into(),
            hint: format!("this SDK requires zerostack >= {minimum}, found {found}"),
        })
    }
}

fn default_min_version() -> Option<String> {
    Some(MIN_ZEROSTACK_VERSION.to_string())
}

/// A resolved `zerostack` executable, plus cached `--help`/`--version` probes.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Binary {
    path: PathBuf,
    #[serde(skip)]
    caps: Arc<OnceLock<Capabilities>>,
    #[serde(skip)]
    version: Arc<OnceLock<String>>,
    /// Minimum version enforced by preflight; `None` disables the check.
    #[serde(default = "default_min_version")]
    min_version: Option<String>,
}

impl Binary {
    /// An explicit path. The file is not touched until the binary is used.
    pub fn at(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            caps: Arc::new(OnceLock::new()),
            version: Arc::new(OnceLock::new()),
            min_version: default_min_version(),
        }
    }

    /// Override the minimum version enforced by preflight.
    pub fn with_min_version(mut self, version: impl Into<String>) -> Self {
        self.min_version = Some(version.into());
        self
    }

    /// Disable the minimum-version check.
    ///
    /// Not recommended for normal upstream binaries; intended for forks and
    /// wrappers that cannot report a parseable version.
    pub fn without_version_check(mut self) -> Self {
        self.min_version = None;
        self
    }

    /// The minimum version enforced by preflight, if any.
    pub fn min_version(&self) -> Option<&str> {
        self.min_version.as_deref()
    }

    /// Build a binary with pre-probed capabilities, skipping `--help`/`--version`.
    ///
    /// The cached version is taken from `capabilities.version`.
    pub fn from_capabilities(path: impl Into<PathBuf>, capabilities: Capabilities) -> Self {
        let caps = Arc::new(OnceLock::new());
        let version = Arc::new(OnceLock::new());
        if let Some(value) = &capabilities.version {
            let _ = version.set(value.clone());
        }
        let _ = caps.set(capabilities);
        Self {
            path: path.into(),
            caps,
            version,
            min_version: default_min_version(),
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
        Self::discover_with(ENV_BIN, std::env::split_paths(&path))
    }

    /// Discover an installed binary, installing it when none is found.
    ///
    /// This first calls [`Binary::discover`]. If that returns
    /// [`Error::BinaryNotFound`], it runs [`Binary::install`], which executes
    /// the upstream install script and therefore needs network access, `curl`,
    /// and `bash`. Other discovery errors are returned unchanged.
    ///
    /// This is what [`Command::new`](crate::command::Command::new) uses when
    /// its `autoinstall` argument is `true`. When automatic installation is not
    /// appropriate, pass `false` or use [`Binary::discover`] or [`Binary::at`]
    /// with [`Command::from_binary`](crate::command::Command::from_binary)
    /// instead.
    pub fn discover_or_install() -> Result<Self> {
        match Self::discover() {
            Ok(binary) => Ok(binary),
            Err(Error::BinaryNotFound) => Self::install(),
            Err(error) => Err(error),
        }
    }

    /// Build a command line for this binary.
    ///
    /// The binary, and its cached capability probe, is retained by the
    /// returned [`Command`].
    pub fn command(&self) -> Command {
        Command::from_binary(self)
    }

    /// Resolve `env_var` (when set), else the first executable in `search_paths`.
    ///
    /// Unlike [`Binary::discover`], this never consults `PATH` unless the caller
    /// passes it. `env_var` is ignored when empty.
    pub fn discover_with<P, I>(env_var: &str, search_paths: I) -> Result<Self>
    where
        I: IntoIterator<Item = P>,
        P: Into<PathBuf>,
    {
        if let Some(raw) = std::env::var_os(env_var)
            && !raw.is_empty()
        {
            return Ok(Self::at(PathBuf::from(raw)));
        }
        for dir in search_paths {
            let candidate = dir.into().join(EXE_NAME);
            if is_executable(&candidate) {
                return Ok(Self::at(candidate));
            }
        }
        Err(Error::BinaryNotFound)
    }

    /// Install zerostack with the upstream install script.
    ///
    /// The binary is installed to `$HOME/.local/bin/zerostack` on Unix. The
    /// script downloads the latest GitHub release, so this requires network
    /// access, `curl`, and `bash`. Use [`Binary::install_to`] for a custom
    /// directory.
    ///
    /// This executes code fetched from [`INSTALL_SCRIPT_URL`]; only call it
    /// when you trust that release channel.
    pub fn install() -> Result<Self> {
        Self::install_to(default_install_dir()?)
    }

    /// Install zerostack into `dir` with the upstream install script.
    ///
    /// The returned [`Binary`] points at `<dir>/zerostack`; `dir` is not added
    /// to `PATH`.
    pub fn install_to(dir: impl Into<PathBuf>) -> Result<Self> {
        Self::install_with_script(INSTALL_SCRIPT_URL, &dir.into())
    }

    /// Async form of [`Binary::install`].
    #[cfg(feature = "async")]
    pub async fn install_async() -> Result<Self> {
        Self::install_to_async(default_install_dir()?).await
    }

    /// Async form of [`Binary::install_to`].
    #[cfg(feature = "async")]
    pub async fn install_to_async(dir: impl Into<PathBuf>) -> Result<Self> {
        let dir = dir.into();
        tokio::task::spawn_blocking(move || Self::install_with_script(INSTALL_SCRIPT_URL, &dir))
            .await
            .map_err(|e| Error::Install(format!("installer task failed: {e}")))?
    }

    /// Install from an explicit installer script URL into `dir`.
    ///
    /// The script is downloaded with `curl` and run with `bash`, so this still
    /// executes remote code. Use a pinned, trusted URL when reproducibility
    /// matters.
    pub fn install_from_script(script_url: &str, dir: impl Into<PathBuf>) -> Result<Self> {
        Self::install_with_script(script_url, &dir.into())
    }

    /// Async form of [`Binary::install_from_script`].
    #[cfg(feature = "async")]
    pub async fn install_from_script_async(
        script_url: impl Into<String>,
        dir: impl Into<PathBuf>,
    ) -> Result<Self> {
        let script_url = script_url.into();
        let dir = dir.into();
        tokio::task::spawn_blocking(move || Self::install_with_script(&script_url, &dir))
            .await
            .map_err(|e| Error::Install(format!("installer task failed: {e}")))?
    }

    /// Run the installer script at `script_url`, installing into `dir`.
    pub(crate) fn install_with_script(script_url: &str, dir: &Path) -> Result<Self> {
        #[cfg(not(unix))]
        {
            let _ = (script_url, dir);
            Err(Error::Unsupported {
                feature: "zerostack installer".into(),
                hint: "the upstream install script supports Linux and macOS only".into(),
            })
        }
        #[cfg(unix)]
        {
            let downloaded = StdCommand::new("curl")
                .args(["-fsSL", "--max-time", "300", script_url])
                .stdin(Stdio::null())
                .output()
                .map_err(Error::Spawn)?;
            if !downloaded.status.success() {
                return Err(Error::Install(format!(
                    "could not download {script_url} (status {}): {}",
                    downloaded.status,
                    tail(&String::from_utf8_lossy(&downloaded.stderr))
                )));
            }

            let mut installer = StdCommand::new("bash")
                .arg("-s")
                .arg("--")
                .arg("--dir")
                .arg(dir)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .map_err(Error::Spawn)?;
            let Some(mut stdin) = installer.stdin.take() else {
                let _ = installer.kill();
                let _ = installer.wait();
                return Err(Error::Install("installer stdin was not piped".into()));
            };
            if let Err(e) = stdin.write_all(&downloaded.stdout) {
                let _ = installer.kill();
                let _ = installer.wait();
                return Err(Error::Io(e));
            }
            drop(stdin);

            let output = installer.wait_with_output()?;
            if !output.status.success() {
                return Err(Error::Install(format!(
                    "installer exited with status {}: {}",
                    output.status,
                    tail(&String::from_utf8_lossy(&output.stderr))
                )));
            }
            for line in String::from_utf8_lossy(&output.stdout).lines() {
                log::debug!("{line}");
            }
            let path = dir.join(EXE_NAME);
            if !path.is_file() {
                return Err(Error::Install(format!(
                    "installer finished but {} does not exist",
                    path.display()
                )));
            }
            Ok(Self::at(path))
        }
    }

    /// Path to the executable.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// `zerostack --version`, parsed down to the bare version string.
    ///
    /// The first successful probe is cached for the lifetime of this `Binary`
    /// (including clones, which share the cache).
    pub fn version(&self) -> Result<String> {
        if let Some(version) = self.version.get() {
            return Ok(version.clone());
        }
        let out = self.run_help_flag("--version")?;
        let version = parse_version(&out)
            .ok_or_else(|| Error::Protocol(format!("unparsable `--version` output: {out:?}")))?;
        let _ = self.version.set(version.clone());
        Ok(version)
    }

    /// Probe (and cache) `--help` / `--version`.
    pub fn capabilities(&self) -> Result<&Capabilities> {
        if let Some(caps) = self.caps.get() {
            return Ok(caps);
        }
        let help = self.run_help_flag("--help")?;
        let mut caps = Capabilities::parse_help(&help);
        caps.version = self.version().ok();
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

    /// Async form of [`Binary::version`].
    #[cfg(feature = "async")]
    pub async fn version_async(&self) -> Result<String> {
        if let Some(version) = self.version.get() {
            return Ok(version.clone());
        }
        let out = self.run_help_flag_async("--version").await?;
        let version = parse_version(&out)
            .ok_or_else(|| Error::Protocol(format!("unparsable `--version` output: {out:?}")))?;
        let _ = self.version.set(version.clone());
        Ok(version)
    }

    /// Async form of [`Binary::capabilities`].
    #[cfg(feature = "async")]
    pub async fn capabilities_async(&self) -> Result<&Capabilities> {
        if let Some(caps) = self.caps.get() {
            return Ok(caps);
        }
        let help = self.run_help_flag_async("--help").await?;
        let mut caps = Capabilities::parse_help(&help);
        caps.version = self.version_async().await.ok();
        Ok(self.caps.get_or_init(|| caps))
    }

    #[cfg(feature = "async")]
    async fn run_help_flag_async(&self, flag: &str) -> Result<String> {
        let out = tokio::process::Command::new(&self.path)
            .arg(flag)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .await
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
    ///
    /// Only the option spec before the description column is scanned: prose
    /// that mentions another flag (for example "see --provider") must not be
    /// mistaken for a supported flag.
    fn parse_help(help: &str) -> Self {
        let mut flags = BTreeSet::new();
        for line in help.lines() {
            let trimmed = line.trim_start();
            if !trimmed.starts_with('-') {
                continue;
            }
            let spec = match (trimmed.find("  "), trimmed.find('\t')) {
                (Some(spaces), Some(tab)) => &trimmed[..spaces.min(tab)],
                (Some(index), None) | (None, Some(index)) => &trimmed[..index],
                (None, None) => trimmed,
            };
            for token in spec.split([',', ' ', '\t']) {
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

fn default_install_dir() -> Result<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .or_else(dirs::home_dir)
        .map(|home| home.join(".local/bin"))
        .ok_or_else(|| {
            Error::Install(
                "could not determine HOME for the default ~/.local/bin install directory".into(),
            )
        })
}

fn parse_version(out: &str) -> Option<String> {
    out.split_whitespace().last().map(|v| v.to_string())
}

fn parse_version_tuple(version: &str) -> Option<(u64, u64, u64)> {
    let version = version.trim().trim_start_matches('v');
    let core = version.split(['-', '+']).next()?;
    let mut parts = core.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next().unwrap_or("0").parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

fn version_at_least(found: &str, minimum: &str) -> bool {
    let Some(found) = parse_version_tuple(found) else {
        return false;
    };
    let Some(minimum) = parse_version_tuple(minimum) else {
        return false;
    };
    found >= minimum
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
        assert_eq!(parse_version("   \n\t"), None);
    }

    #[test]
    fn parses_help_without_collecting_flags_mentioned_in_prose() {
        let help = "\
Minimal coding agent

Options:
  -m, --model <MODEL>  Model name; see --provider for defaults
  -v, --verbose\tExplain what happened; implies --trace
      --sandbox-network[=<SANDBOX_NETWORK>]
          Allow sandboxed bash commands to use the network
";
        let caps = Capabilities::parse_help(help);
        assert!(caps.has("--model"));
        assert!(caps.has("--verbose"));
        assert!(caps.has("--sandbox-network"));
        for prose_only in ["--provider", "--trace"] {
            assert!(
                !caps.has(prose_only),
                "a flag merely mentioned in the description is not supported: {:?}",
                caps.flags
            );
        }
    }

    #[test]
    fn capability_accessors_mirror_the_flag_set() {
        let caps = Capabilities::parse_help(
            "\
Options:
      --acp
      --loop
      --status-socket <PATH>
      --worktree <NAME>
      --custom-mcp <NAME=COMMAND ...>
      --advisor
      --no-hooks
",
        );
        assert!(caps.acp());
        assert!(caps.loop_mode());
        assert!(caps.status_signals());
        assert!(caps.git_worktree());
        assert!(caps.mcp());
        assert!(caps.advisor());
        assert!(caps.hooks());

        let empty = Capabilities::default();
        assert!(!empty.acp());
        assert!(!empty.loop_mode());
        assert!(!empty.hooks());
    }

    #[test]
    fn version_parsing_handles_prefixes_and_extra_components() {
        assert_eq!(parse_version_tuple("v1.8.0"), Some((1, 8, 0)));
        assert_eq!(parse_version_tuple("1.8.0-rc1"), Some((1, 8, 0)));
        assert_eq!(parse_version_tuple("1.8.0+build.7"), Some((1, 8, 0)));
        assert_eq!(parse_version_tuple("1.8"), Some((1, 8, 0)));
        assert_eq!(parse_version_tuple("1.8.0.1"), None);
        assert_eq!(parse_version_tuple("1.8.x"), None);
        assert_eq!(parse_version_tuple("garbage"), None);
    }

    #[test]
    fn custom_minimum_versions_are_enforced() {
        let caps = Capabilities {
            version: Some("1.9.0".into()),
            ..Capabilities::default()
        };
        caps.ensure_min_version_at_least("1.9").unwrap();
        let err = caps.ensure_min_version_at_least("1.10.0").unwrap_err();
        assert!(err.to_string().contains("1.10.0"), "{err}");
    }

    #[test]
    fn require_names_the_feature() {
        let caps = Capabilities::default();
        let err = caps.require("--acp", "acp").unwrap_err();
        assert!(err.to_string().contains("--features acp"), "{err}");
    }

    #[test]
    fn versions_are_compared_numerically() {
        assert!(version_at_least("1.8.0", "1.8.0"));
        assert!(version_at_least("1.8.0+stub", "1.8.0"));
        assert!(version_at_least("1.8.5", "1.8.0"));
        assert!(version_at_least("1.10.0", "1.8.0"));
        assert!(version_at_least("2.0.0", "1.8.0"));
        assert!(!version_at_least("1.7.9", "1.8.0"));
        assert!(!version_at_least("0.0.0-stub", "1.8.0"));
        assert!(!version_at_least("garbage", "1.8.0"));
    }

    #[test]
    fn serde_roundtrips_binary_without_caches() {
        let binary = Binary::at("/usr/bin/zerostack");
        let json = serde_json::to_string(&binary).unwrap();
        let back: Binary = serde_json::from_str(&json).unwrap();
        assert_eq!(back.path(), binary.path());
        assert!(back.caps.get().is_none());
        assert!(back.version.get().is_none());
    }

    #[test]
    fn minimum_version_is_enforced() {
        let ok = Capabilities {
            version: Some("1.8.0".into()),
            ..Capabilities::default()
        };
        ok.ensure_min_version().unwrap();

        let old = Capabilities {
            version: Some("1.7.9".into()),
            ..Capabilities::default()
        };
        let err = old.ensure_min_version().unwrap_err();
        assert!(err.to_string().contains("1.8.0"), "{err}");

        let unknown = Capabilities::default();
        assert!(unknown.ensure_min_version().is_err());
    }

    #[cfg(unix)]
    #[test]
    fn install_script_installs_the_binary() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("install.sh");
        std::fs::write(
            &script,
            r#"#!/usr/bin/env bash
set -euo pipefail
dir=""
while [[ $# -gt 0 ]]; do
  case "$1" in
    --dir) dir="$2"; shift 2 ;;
    *) shift ;;
  esac
done
mkdir -p "$dir"
printf '#!/bin/sh\necho "zerostack 1.8.5"\n' > "$dir/zerostack"
chmod +x "$dir/zerostack"
"#,
        )
        .unwrap();
        let target = dir.path().join("bin");

        let binary =
            Binary::install_with_script(&format!("file://{}", script.display()), &target).unwrap();
        assert_eq!(binary.path(), target.join("zerostack"));
        assert_eq!(binary.version().unwrap(), "1.8.5");
    }

    #[cfg(unix)]
    #[test]
    fn install_script_failures_are_reported() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("install.sh");
        std::fs::write(&script, "#!/usr/bin/env bash\necho nope >&2\nexit 7\n").unwrap();

        let err = Binary::install_with_script(
            &format!("file://{}", script.display()),
            &dir.path().join("bin"),
        )
        .unwrap_err();
        assert!(matches!(err, Error::Install(_)), "{err}");
        assert!(err.to_string().contains('7'), "{err}");
        assert!(err.to_string().contains("nope"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn install_script_must_create_the_binary() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("install.sh");
        std::fs::write(&script, "#!/usr/bin/env bash\nexit 0\n").unwrap();

        let err = Binary::install_with_script(
            &format!("file://{}", script.display()),
            &dir.path().join("bin"),
        )
        .unwrap_err();
        assert!(matches!(err, Error::Install(_)), "{err}");
    }
}
