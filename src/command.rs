//! Typed `zerostack` command line builder.
//!
//! Every flag the CLI accepts has a method here, so callers never hand-format
//! arguments. Argument values that must not appear in logs are tracked and
//! replaced by `***` in [`Command::redacted_argv`] / `Debug` / `Display`.

use std::ffi::{OsStr, OsString};
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::{Command as StdCommand, Stdio};

use crate::agent::Agent;
use crate::binary::{Binary, Capabilities, Preflight};
use crate::conversation::Conversation;
use crate::error::{Error, Result};
use crate::run::{PrintOutput, Run, RunOptions, SessionOutput};
use crate::sessions::{SessionRecord, SessionStore};
use crate::system_prompt::SystemPrompt;

/// How zerostack runs. Only one mode may be selected; setting a mode replaces
/// the previous one, so an impossible combination cannot be built.
///
/// The interactive TUI is modelled but rejected at [`Command::validate`] time:
/// it needs a terminal, which the SDK does not provide.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, Default, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum Mode {
    /// Terminal UI. Only usable when the SDK process itself has a TTY.
    #[default]
    Interactive,
    /// `-p/--print`: one prompt, print the response, exit.
    Print,
    /// `--loop`: headless iterative loop.
    Loop,
    /// `--print-config`: print the resolved configuration and exit.
    PrintConfig,
}

impl Mode {
    fn flag(self) -> Option<&'static str> {
        match self {
            Mode::Interactive => None,
            Mode::Print => Some("--print"),
            Mode::Loop => Some("--loop"),
            Mode::PrintConfig => Some("--print-config"),
        }
    }
}

/// Permission mode flags, mirroring `src/startup.rs::resolve_mode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum PermissionMode {
    /// `-R/--restrictive`: ask for every operation.
    Restrictive,
    /// `--read-only`: allow reads, deny the rest.
    ReadOnly,
    /// `--guarded`: allow reads, ask for the rest.
    Guarded,
    /// `--accept-all`: auto-accept everything inside the working directory.
    AcceptAll,
    /// `--yolo`: allow everything but destructive bash commands.
    Yolo,
    /// `--dangerously-skip-permissions`: no checks at all.
    DangerouslySkipPermissions,
}

impl PermissionMode {
    fn flag(self) -> &'static str {
        match self {
            PermissionMode::Restrictive => "--restrictive",
            PermissionMode::ReadOnly => "--read-only",
            PermissionMode::Guarded => "--guarded",
            PermissionMode::AcceptAll => "--accept-all",
            PermissionMode::Yolo => "--yolo",
            PermissionMode::DangerouslySkipPermissions => "--dangerously-skip-permissions",
        }
    }
}

/// How one command-line argument is passed to the child.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ArgKind {
    /// A standalone flag token, such as `--verbose`.
    Flag,
    /// The value of a long flag, rendered as `--flag=value`.
    Value,
    /// A positional argument, such as the prompt.
    Positional,
}

/// A read-only view of one command-line argument.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ArgView<'a> {
    text: &'a OsStr,
    secret: bool,
    kind: ArgKind,
    name: Option<&'a OsStr>,
}

impl<'a> ArgView<'a> {
    /// The argument text (the value for [`ArgKind::Value`]).
    pub fn text(&self) -> &'a OsStr {
        self.text
    }

    /// Whether the value must be redacted in renderings.
    pub fn is_secret(&self) -> bool {
        self.secret
    }

    /// Argument kind.
    pub fn kind(&self) -> ArgKind {
        self.kind
    }

    /// The long flag a [`ArgKind::Value`] belongs to, if known.
    pub fn flag(&self) -> Option<&'a OsStr> {
        self.name
    }
}

#[derive(Debug, Clone, serde::Deserialize)]
struct Arg {
    text: OsString,
    secret: bool,
    kind: ArgKind,
    /// Long flag this argument is the value of, when built by [`Command::value`].
    #[serde(default)]
    name: Option<OsString>,
}

impl serde::Serialize for Arg {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;

        let mut state = serializer.serialize_struct("Arg", 4)?;
        let text: &OsStr = if self.secret {
            OsStr::new("***")
        } else {
            self.text.as_os_str()
        };
        state.serialize_field("text", text)?;
        state.serialize_field("secret", &self.secret)?;
        state.serialize_field("kind", &self.kind)?;
        state.serialize_field("name", &self.name)?;
        state.end()
    }
}

/// A `zerostack` command line: program, arguments, environment and stdio policy.
///
/// Serialization redacts secret argument values (`***`) and omits the child
/// environment, so a serialized command never carries credentials. A
/// deserialized command therefore starts with an empty environment.
///
/// Builders consume and return `Self`, so they chain:
///
/// ```no_run
/// # use zerostack_client_sdk::command::{Command, Mode};
/// # use zerostack_client_sdk::error::Result;
/// # use zerostack_client_sdk::PermissionMode;
/// # fn main() -> Result<()> {
/// let cmd = Command::new(false)?
///     .mode(Mode::Print)
///     .permission(PermissionMode::AcceptAll)
///     .message("summarise the repo");
/// let argv = cmd.argv()?;
/// # let _ = argv;
/// # Ok(())
/// # }
/// ```
#[derive(Clone, serde::Serialize, serde::Deserialize)]
#[serde(try_from = "CommandRepr")]
pub struct Command {
    program: PathBuf,
    #[serde(skip)]
    binary: Option<Binary>,
    args: Vec<Arg>,
    cwd: Option<PathBuf>,
    #[serde(default, skip_serializing)]
    envs: Vec<(OsString, OsString)>,
    env_clear: bool,
    inherit_stdin: bool,
    mode: Mode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    custom_mode: Option<OsString>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    required_features: Vec<(String, String)>,
    tools: Vec<String>,
    tools_value: Option<usize>,
    no_tools: bool,
    permission_index: Option<usize>,
    name_index: Option<usize>,
    session_index: Option<usize>,
    status_socket_index: Option<usize>,
    wt_force: bool,
    has_worktree: bool,
}

#[derive(serde::Deserialize)]
struct CommandRepr {
    program: PathBuf,
    #[serde(default)]
    args: Vec<Arg>,
    #[serde(default)]
    cwd: Option<PathBuf>,
    #[serde(default)]
    env_clear: bool,
    #[serde(default)]
    inherit_stdin: bool,
    #[serde(default)]
    mode: Mode,
    #[serde(default)]
    custom_mode: Option<OsString>,
    #[serde(default)]
    required_features: Vec<(String, String)>,
    #[serde(default)]
    tools: Vec<String>,
    #[serde(default)]
    tools_value: Option<usize>,
    #[serde(default)]
    no_tools: bool,
    #[serde(default)]
    permission_index: Option<usize>,
    #[serde(default)]
    name_index: Option<usize>,
    #[serde(default)]
    session_index: Option<usize>,
    #[serde(default)]
    status_socket_index: Option<usize>,
    #[serde(default)]
    wt_force: bool,
    #[serde(default)]
    has_worktree: bool,
}

impl TryFrom<CommandRepr> for Command {
    type Error = String;

    fn try_from(repr: CommandRepr) -> std::result::Result<Self, Self::Error> {
        let mut indexes = Vec::new();
        if let Some(index) = repr.permission_index {
            let arg = indexed_arg("permission_index", index, &repr.args)?;
            if arg.kind != ArgKind::Flag || !arg.text.to_string_lossy().starts_with('-') {
                return Err(format!("permission_index {index} does not point to a flag"));
            }
            indexes.push(("permission_index", index));
        }
        for (field, index, flag) in [
            ("name_index", repr.name_index, "--name"),
            ("session_index", repr.session_index, "--session"),
            (
                "status_socket_index",
                repr.status_socket_index,
                "--status-socket",
            ),
        ] {
            if let Some(index) = index {
                require_value_arg(field, index, &repr.args, flag)?;
                indexes.push((field, index));
            }
        }
        if let Some(index) = repr.tools_value {
            let arg = require_value_arg("tools_value", index, &repr.args, "--tools")?;
            if arg.text != OsString::from(repr.tools.join(",")) {
                return Err(format!(
                    "tools_value {index} does not match the serialized tools list"
                ));
            }
            indexes.push(("tools_value", index));
        }
        for (position, (field, index)) in indexes.iter().enumerate() {
            if let Some((other, _)) = indexes[position + 1..]
                .iter()
                .copied()
                .find(|(_, other_index)| other_index == index)
            {
                return Err(format!(
                    "{field} and {other} both point to argument {index}"
                ));
            }
        }

        Ok(Self {
            program: repr.program,
            binary: None,
            args: repr.args,
            cwd: repr.cwd,
            envs: Vec::new(),
            env_clear: repr.env_clear,
            inherit_stdin: repr.inherit_stdin,
            mode: repr.mode,
            custom_mode: repr.custom_mode,
            required_features: repr.required_features,
            tools: repr.tools,
            tools_value: repr.tools_value,
            no_tools: repr.no_tools,
            permission_index: repr.permission_index,
            name_index: repr.name_index,
            session_index: repr.session_index,
            status_socket_index: repr.status_socket_index,
            wt_force: repr.wt_force,
            has_worktree: repr.has_worktree,
        })
    }
}

fn indexed_arg<'a>(
    field: &str,
    index: usize,
    args: &'a [Arg],
) -> std::result::Result<&'a Arg, String> {
    args.get(index).ok_or_else(|| {
        format!(
            "{field} {index} is out of bounds for {} arguments",
            args.len()
        )
    })
}

fn require_value_arg<'a>(
    field: &str,
    index: usize,
    args: &'a [Arg],
    flag: &str,
) -> std::result::Result<&'a Arg, String> {
    let arg = indexed_arg(field, index, args)?;
    if arg.kind != ArgKind::Value || arg.name.as_deref() != Some(OsStr::new(flag)) {
        return Err(format!(
            "{field} {index} does not point to the {flag}=value argument"
        ));
    }
    Ok(arg)
}

fn adjust_index(index: &mut Option<usize>, removed: usize) {
    match *index {
        Some(value) if value > removed => *index = Some(value - 1),
        Some(value) if value == removed => *index = None,
        _ => {}
    }
}

fn normalized_flag(flag: &OsStr) -> OsString {
    let mut normalized = OsString::from("--");
    let text = flag.to_string_lossy();
    normalized.push(text.strip_prefix("--").unwrap_or(&text));
    normalized
}

impl Command {
    /// Discover zerostack and start a command line.
    ///
    /// When `autoinstall` is true, this calls [`Binary::discover_or_install`],
    /// so a missing `zerostack` executable triggers the upstream install
    /// script. Installation downloads code over the network and executes it
    /// with `bash`; pass `false` (or use [`Command::discover`] or
    /// [`Command::from_binary`]) when that is not appropriate.
    pub fn new(autoinstall: bool) -> Result<Self> {
        let binary = if autoinstall {
            Binary::discover_or_install()?
        } else {
            Binary::discover()?
        };
        Ok(binary.command())
    }

    /// Resolve an installed zerostack binary and start a command line.
    ///
    /// This is equivalent to [`Command::new`] with `autoinstall = false`; it
    /// never installs anything.
    pub fn discover() -> Result<Self> {
        Self::new(false)
    }

    /// Start a command line for `binary`.
    ///
    /// The binary (and its cached capability probe) is retained, so automatic
    /// preflight before spawning does not re-probe on every run.
    pub fn from_binary(binary: &Binary) -> Self {
        Self {
            binary: Some(binary.clone()),
            ..Self::from_program(binary.path())
        }
    }

    /// Same as [`Command::from_binary`], for a bare executable path.
    ///
    /// No [`Binary`] is retained, so spawning probes the executable afresh.
    pub fn from_program(program: impl Into<PathBuf>) -> Self {
        Self {
            program: program.into(),
            binary: None,
            args: Vec::new(),
            cwd: None,
            envs: Vec::new(),
            env_clear: false,
            inherit_stdin: false,
            mode: Mode::default(),
            custom_mode: None,
            required_features: Vec::new(),
            tools: Vec::new(),
            tools_value: None,
            no_tools: false,
            permission_index: None,
            name_index: None,
            session_index: None,
            status_socket_index: None,
            wt_force: false,
            has_worktree: false,
        }
    }

    /// Executable path.
    pub fn program(&self) -> &Path {
        &self.program
    }

    /// The binary retained by [`Command::from_binary`], if any.
    ///
    /// A command built with [`Command::from_program`] has no binary until it is
    /// probed at spawn time.
    pub fn binary(&self) -> Option<&Binary> {
        self.binary.as_ref()
    }

    /// The session store resolved from this command's child environment.
    ///
    /// A custom store supplied through [`RunOptions::session_store`] takes
    /// precedence for runs; this accessor only mirrors zerostack's on-disk
    /// lookup.
    pub fn session_store(&self) -> SessionStore {
        SessionStore::for_command(self)
    }

    /// Current mode.
    pub fn mode_flag(&self) -> Mode {
        self.mode
    }

    /// Custom mode flag set by [`Command::custom_mode`], if any.
    pub fn custom_mode_value(&self) -> Option<&OsStr> {
        self.custom_mode.as_deref()
    }

    // --- generic escape hatches -------------------------------------------

    /// Append one raw flag token, exactly as written.
    ///
    /// An escape hatch for flags this builder does not model yet. Prefer a
    /// typed method so validation and feature preflight can see the flag. Pair
    /// with [`Command::require_feature`] when the flag is feature-gated.
    pub fn arg(self, arg: impl Into<OsString>) -> Self {
        self.raw_flag(arg)
    }

    /// Append one raw flag token, exactly as written.
    pub fn raw_flag(mut self, flag: impl Into<OsString>) -> Self {
        self.args.push(Arg {
            text: flag.into(),
            secret: false,
            kind: ArgKind::Flag,
            name: None,
        });
        self
    }

    /// Append a raw `--flag=value` argument.
    ///
    /// Prefer this over two [`Command::raw_flag`] calls: the flag/value link is
    /// visible to [`Command::has_flag`] and to redaction.
    pub fn raw_value(self, flag: impl AsRef<OsStr>, value: impl Into<OsString>) -> Self {
        self.raw_typed_value(flag.as_ref(), value.into(), false)
    }

    /// Append a raw `--flag=value` argument whose value must never be logged.
    pub fn raw_secret_value(self, flag: impl AsRef<OsStr>, value: impl Into<OsString>) -> Self {
        self.raw_typed_value(flag.as_ref(), value.into(), true)
    }

    fn raw_typed_value(mut self, flag: &OsStr, value: OsString, secret: bool) -> Self {
        self.args.push(Arg {
            text: value,
            secret,
            kind: ArgKind::Value,
            name: Some(normalized_flag(flag)),
        });
        self
    }

    /// Append one raw positional argument.
    pub fn raw_positional(mut self, value: impl Into<OsString>) -> Self {
        self.args.push(Arg {
            text: value.into(),
            secret: false,
            kind: ArgKind::Positional,
            name: None,
        });
        self
    }

    /// Append one raw argument whose value must never be logged.
    ///
    /// Like [`Command::arg`], but the token is replaced by `***` in
    /// [`Command::redacted_argv`], `Debug`, and `Display`. It still reaches the
    /// child process unchanged, so prefer an environment variable
    /// ([`Command::api_key_env`]) when the value is a credential.
    pub fn secret_arg(mut self, arg: impl Into<OsString>) -> Self {
        self.args.push(Arg {
            text: arg.into(),
            secret: true,
            kind: ArgKind::Value,
            name: None,
        });
        self
    }

    /// Remove every raw or typed argument for `flag`.
    ///
    /// Accepts a long flag such as `--model`. Both `--flag=value` arguments and
    /// paired flag tokens are removed. Unknown flags are ignored.
    pub fn remove_flag(mut self, flag: &str) -> Self {
        let mut index = 0;
        while index < self.args.len() {
            let matches = match self.args[index].kind {
                ArgKind::Flag => {
                    let text = self.args[index].text.to_string_lossy();
                    text == flag
                        || text
                            .strip_prefix(flag)
                            .is_some_and(|rest| rest.starts_with('='))
                }
                ArgKind::Value => self.args[index]
                    .name
                    .as_deref()
                    .is_some_and(|name| name == OsStr::new(flag)),
                ArgKind::Positional => false,
            };
            if matches {
                self.args.remove(index);
                adjust_index(&mut self.permission_index, index);
                adjust_index(&mut self.name_index, index);
                adjust_index(&mut self.session_index, index);
                adjust_index(&mut self.status_socket_index, index);
                adjust_index(&mut self.tools_value, index);
            } else {
                index += 1;
            }
        }
        match flag {
            "--tools" => {
                self.tools.clear();
                self.tools_value = None;
            }
            "--no-tools" => self.no_tools = false,
            "--wt-force" => self.wt_force = false,
            "--worktree" | "--parallel" => {
                self.has_worktree = self.has_flag("--worktree") || self.has_flag("--parallel");
            }
            _ => {}
        }
        self
    }

    /// A read-only view of every argument in argv order, excluding the mode flag.
    pub fn args(&self) -> impl Iterator<Item = ArgView<'_>> {
        self.args.iter().map(|arg| ArgView {
            text: arg.text.as_os_str(),
            secret: arg.secret,
            kind: arg.kind,
            name: arg.name.as_deref(),
        })
    }

    /// Require `feature` in the zerostack binary when `flag` is used.
    ///
    /// This extends the built-in feature table so a raw flag added through
    /// [`Command::raw_flag`] or [`Command::raw_value`] participates in
    /// [`Command::check`] and spawn preflight.
    pub fn require_feature(mut self, flag: impl Into<String>, feature: impl Into<String>) -> Self {
        let flag = flag.into();
        let feature = feature.into();
        if !self
            .required_features
            .iter()
            .any(|(known_flag, known_feature)| known_flag == &flag && known_feature == &feature)
        {
            self.required_features.push((flag, feature));
        }
        self
    }

    /// Every extra feature requirement registered on this command.
    pub fn required_features(&self) -> &[(String, String)] {
        &self.required_features
    }

    fn flag(mut self, name: &str) -> Self {
        self.args.push(Arg {
            text: OsString::from(name),
            secret: false,
            kind: ArgKind::Flag,
            name: None,
        });
        self
    }

    fn value(self, name: &str, value: impl Into<OsString>) -> Self {
        self.typed_value(name, value, false)
    }

    fn secret_value(self, name: &str, value: impl Into<OsString>) -> Self {
        self.typed_value(name, value, true)
    }

    fn typed_value(mut self, name: &str, value: impl Into<OsString>, secret: bool) -> Self {
        self.args.push(Arg {
            text: value.into(),
            secret,
            kind: ArgKind::Value,
            name: Some(OsString::from(name)),
        });
        self
    }

    // --- run mode ---------------------------------------------------------

    /// Select the run mode.
    ///
    /// Modes are single-select: a later call replaces the earlier one. The
    /// default is [`Mode::Interactive`], which [`Command::validate`] rejects
    /// because the SDK has no terminal; always select [`Mode::Print`] or
    /// [`Mode::Loop`] before spawning.
    pub fn mode(mut self, mode: Mode) -> Self {
        self.mode = mode;
        self.custom_mode = None;
        self
    }

    /// Use a raw mode flag this SDK does not model.
    ///
    /// The flag is emitted instead of the typed mode flag. This is the escape
    /// hatch for modes added by newer zerostack releases; the SDK still
    /// preflights the command unless preflight is relaxed. The flag should
    /// include the leading `--` (one is added when missing).
    pub fn custom_mode(mut self, flag: impl AsRef<OsStr>) -> Self {
        self.custom_mode = Some(normalized_flag(flag.as_ref()));
        self
    }

    /// Run one prompt and print the response (`-p/--print`).
    ///
    /// This is the mode [`Run`] drives. Stdout carries only the
    /// response text unless [`Command::pure_stdout`] is enabled.
    pub fn print(self) -> Self {
        self.mode(Mode::Print)
    }

    /// Run the headless iteration loop (`--loop`).
    ///
    /// Pair with [`Command::loop_prompt`], [`Command::loop_max`], and
    /// [`Command::loop_run`]. Requires the `loop` Cargo feature in the
    /// zerostack binary; [`Command::check`] reports it up front.
    pub fn loop_mode(self) -> Self {
        self.mode(Mode::Loop)
    }

    /// Print the resolved configuration and exit (`--print-config`).
    ///
    /// Useful to inspect which provider, model, prompt, and flags zerostack
    /// would use without starting a model call.
    pub fn print_config(self) -> Self {
        self.mode(Mode::PrintConfig)
    }

    /// `--pure-stdout`: with `-p`, also dump tool calls/results to stdout.
    ///
    /// Off by default: `-p` alone leaves stdout holding only the response
    /// text, which is what [`Run`] parses. Enable it only when a
    /// human will read the transcript; it makes stdout unsuitable for
    /// machine parsing.
    pub fn pure_stdout(self) -> Self {
        self.flag("--pure-stdout")
    }

    /// Append a positional `[MESSAGE]...` prompt.
    ///
    /// One argument per call. zerostack joins them with single spaces, so
    /// passing a multi-word prompt as one argument round-trips unchanged.
    ///
    /// Messages are emitted after a `--` end-of-options separator when they
    /// start with `-`, so a prompt such as `-1 + 1?` is not parsed as a flag.
    pub fn message(mut self, message: impl Into<OsString>) -> Self {
        self.args.push(Arg {
            text: message.into(),
            secret: false,
            kind: ArgKind::Positional,
            name: None,
        });
        self
    }

    // --- model / provider -------------------------------------------------

    /// Select the provider (`--provider`).
    ///
    /// Names a provider known to zerostack or one defined under
    /// `[custom_providers]` in its config. Falls back to zerostack's own
    /// resolution (config, then `ZS_PROVIDER`) when not set.
    pub fn provider(self, provider: impl AsRef<OsStr>) -> Self {
        self.value("--provider", provider.as_ref().to_os_string())
    }

    /// Select the model by name (`--model`).
    ///
    /// The name is provider-specific. Falls back to zerostack's own resolution
    /// (config, then `ZS_MODEL`) when not set.
    pub fn model(self, model: impl AsRef<OsStr>) -> Self {
        self.value("--model", model.as_ref().to_os_string())
    }

    /// Use a named quick model from zerostack's config (`--quick-model`).
    ///
    /// A quick model bundles a provider, model, and optional token costs, and
    /// therefore overrides [`Command::provider`] and [`Command::model`].
    pub fn quick_model(self, model: impl AsRef<OsStr>) -> Self {
        self.value("--quick-model", model.as_ref().to_os_string())
    }

    /// `--api-key`. Redacted in every rendering of the command line.
    ///
    /// The key still appears in the process argument list, where other local
    /// users can see it. Prefer [`Command::api_key_for_provider`] or
    /// [`Command::api_key_env`] to pass it through the environment instead.
    pub fn api_key(self, key: impl AsRef<OsStr>) -> Self {
        self.secret_value("--api-key", key.as_ref().to_os_string())
    }

    /// Cap the tokens in one model response (`--max-tokens`).
    ///
    /// This is a per-response limit, not a budget for the whole run.
    pub fn max_tokens(self, tokens: u64) -> Self {
        self.value("--max-tokens", tokens.to_string())
    }

    /// Cap the number of agent turns per prompt (`--max-agent-turns`).
    ///
    /// A turn is one model response plus any tool calls it requests, so this
    /// bounds how much tool use one run can perform.
    pub fn max_agent_turns(self, turns: usize) -> Self {
        self.value("--max-agent-turns", turns.to_string())
    }

    /// Set the model sampling temperature (`--temperature`).
    ///
    /// zerostack documents the useful range as `0.0` to `2.0`; lower values
    /// are more deterministic.
    pub fn temperature(self, temperature: f64) -> Self {
        self.value("--temperature", temperature.to_string())
    }

    // --- prompts ----------------------------------------------------------

    /// Select the system prompt by ID (`--load-prompt <ID>`).
    ///
    /// A zerostack prompt is an ID, not prompt text: the ID names a `.md` file
    /// whose contents become the system prompt for the run, exactly as
    /// `/prompt <ID>` does in the interactive TUI. The file is resolved by ID
    /// through a precedence chain, highest last: the prompts compiled into the
    /// binary, the global data-dir `prompts/`, the project's `data/prompts/`,
    /// `.zerostack/prompts/`, then each [`Command::prompts_dir`] directory
    /// (also seeded from `ZS_PROMPTS_DIR`). A later directory wins for a
    /// same-named prompt, so a user file can override a shipped one.
    ///
    /// The IDs shipped with zerostack are listed by [`SystemPrompt`] (for
    /// example [`SystemPrompt::Code`], the default, [`SystemPrompt::Ask`], and
    /// [`SystemPrompt::Plan`]); use [`SystemPrompt::Generic`] for any other
    /// file, such as a project-local prompt. An ID that matches no file makes
    /// zerostack exit with `unknown prompt` and a list of the available IDs, so
    /// a typo fails before any model call.
    ///
    /// This is the typed form of [`Command::prompt_mode`]. The selected
    /// prompt's `%%mode=...` directive can also change the permission mode for
    /// the run.
    pub fn system_prompt(self, prompt: SystemPrompt) -> Self {
        self.prompt_mode(prompt.id())
    }

    /// Load a prompt by raw ID (`--load-prompt <ID>`).
    ///
    /// Prefer [`Command::system_prompt`], which spells every shipped ID as a
    /// [`SystemPrompt`] variant. This method accepts any ID, including
    /// user-defined prompt files; an unknown ID is rejected by zerostack at
    /// startup. See [`Command::system_prompt`] for how IDs are resolved to
    /// `.md` files.
    pub fn prompt_mode(self, name: impl AsRef<OsStr>) -> Self {
        self.value("--load-prompt", name.as_ref().to_os_string())
    }

    /// Run with no system prompt at all (`--no-system-prompt`).
    ///
    /// The context still picks up `AGENTS.md`; only the prompt file (the
    /// default `code.md`, any [`Command::system_prompt`] selection, and the
    /// `%%mode=...` directive it carries) is skipped. Requires zerostack
    /// 1.8.7+; [preflight](Command::check) rejects older binaries.
    ///
    /// Mutually exclusive with [`Command::system_prompt`] and
    /// [`Command::prompt_mode`]: zerostack refuses to parse the two flags
    /// together, and [`Command::validate`] rejects the combination up front.
    /// Call `remove_flag("--load-prompt")` to switch from one to the other.
    pub fn no_system_prompt(self) -> Self {
        self.flag("--no-system-prompt")
    }

    /// Add a prompts directory (`--prompts-dir <PATH>`), repeatable.
    ///
    /// Each `.md` file in the directory becomes a prompt whose ID is the file
    /// stem. These directories have the highest precedence: a later call
    /// shadows an earlier one and every built-in directory, so this is how a
    /// driver supplies project-specific prompts. Missing directories only
    /// produce a warning and are skipped.
    pub fn prompts_dir(self, dir: impl AsRef<OsStr>) -> Self {
        self.value("--prompts-dir", dir.as_ref().to_os_string())
    }

    // --- permissions / sandbox -------------------------------------------

    /// One `--restrictive`/`--read-only`/… flag.
    ///
    /// Permission modes are single-select: a later call replaces the earlier
    /// flag, so an impossible combination cannot be built.
    pub fn permission(self, mode: PermissionMode) -> Self {
        self.permission_flag(OsStr::new(mode.flag()))
    }

    /// Use a raw permission flag this SDK does not model.
    ///
    /// Permission flags are single-select: this replaces any earlier typed or
    /// raw permission flag. The flag should include the leading `--` (one is
    /// added when missing).
    pub fn custom_permission(self, flag: impl AsRef<OsStr>) -> Self {
        self.permission_flag(&normalized_flag(flag.as_ref()))
    }

    fn permission_flag(mut self, flag: &OsStr) -> Self {
        if let Some(index) = self.permission_index
            && let Some(arg) = self.args.get_mut(index)
        {
            arg.text = flag.to_os_string();
            return self;
        }
        self.args.push(Arg {
            text: flag.to_os_string(),
            secret: false,
            kind: ArgKind::Flag,
            name: None,
        });
        self.permission_index = Some(self.args.len() - 1);
        self
    }

    /// Enable the sandbox when `enabled` is true (`--sandbox`).
    ///
    /// The sandbox confines filesystem and network access according to the
    /// remaining `sandbox_*` options. Passing `false` leaves the command
    /// unchanged rather than adding a disabling flag, matching zerostack's
    /// opt-in default.
    pub fn sandbox(self, enabled: bool) -> Self {
        if enabled {
            self.flag("--sandbox")
        } else {
            self
        }
    }

    /// Choose the sandbox implementation (`--sandbox-backend`).
    ///
    /// Supported values are `bwrap` (bubblewrap) and `zerobox`. Only
    /// meaningful together with [`Command::sandbox`] or
    /// [`Command::sandbox_required`].
    pub fn sandbox_backend(self, backend: impl AsRef<OsStr>) -> Self {
        self.value("--sandbox-backend", backend.as_ref().to_os_string())
    }

    /// Require the sandbox, failing if it cannot start (`--sandbox-required`).
    ///
    /// Implies [`Command::sandbox`]. Use this instead of the plain flag when a
    /// silently unsandboxed run would be unsafe.
    pub fn sandbox_required(self) -> Self {
        self.flag("--sandbox-required")
    }

    /// Allow or deny network access inside the sandbox
    /// (`--sandbox-network[=true|false]`).
    ///
    /// The flag has no effect without [`Command::sandbox`] or
    /// [`Command::sandbox_required`]; [`Command::warnings`] reports that.
    pub fn sandbox_network(self, enabled: bool) -> Self {
        // The flag takes an optional value; the `=value` form is the only one
        // that can express `false`.
        self.flag(if enabled {
            "--sandbox-network=true"
        } else {
            "--sandbox-network=false"
        })
    }

    /// Expose an extra host path inside the sandbox
    /// (`--sandbox-expose <PATH>`), repeatable.
    pub fn sandbox_expose(self, path: impl AsRef<OsStr>) -> Self {
        self.value("--sandbox-expose", path.as_ref().to_os_string())
    }

    /// Override the shell used by the bash tool (`--shell`).
    pub fn shell(self, shell: impl AsRef<OsStr>) -> Self {
        self.value("--shell", shell.as_ref().to_os_string())
    }

    /// Choose the edit tool's matching strategy (`--edit-system`).
    ///
    /// Supported values are `similarity` (SEARCH/REPLACE blocks) and
    /// `hashedit` (content-addressed line edits).
    pub fn edit_system(self, system: impl AsRef<OsStr>) -> Self {
        self.value("--edit-system", system.as_ref().to_os_string())
    }

    // --- MCP / integrations ----------------------------------------------

    /// Add a stdio MCP server (`--custom-mcp <NAME=COMMAND ...>`), repeatable.
    ///
    /// `name` becomes the tool namespace (`mcp__<name>__<tool>`); `command` is
    /// the full command line that starts the server. CLI servers override a
    /// same-named server from config. Requires the `mcp` Cargo feature.
    pub fn custom_mcp(self, name: impl AsRef<OsStr>, command: impl AsRef<OsStr>) -> Self {
        let mut joined = name.as_ref().to_os_string();
        joined.push("=");
        joined.push(command.as_ref());
        self.value("--custom-mcp", joined)
    }

    /// Add an HTTP MCP server (`--custom-mcp-http <NAME=URL>`), repeatable.
    ///
    /// CLI servers override a same-named server from config. Requires the
    /// `mcp` Cargo feature.
    pub fn custom_mcp_http(self, name: impl AsRef<OsStr>, url: impl AsRef<OsStr>) -> Self {
        let mut joined = name.as_ref().to_os_string();
        joined.push("=");
        joined.push(url.as_ref());
        self.value("--custom-mcp-http", joined)
    }

    /// Disable the Ctrl+H lazygit shortcut (`--disable-lazygit`).
    ///
    /// Only affects the interactive TUI; harmless in headless modes.
    pub fn disable_lazygit(self) -> Self {
        self.flag("--disable-lazygit")
    }

    // --- advisor ----------------------------------------------------------

    /// Enable the advisor tool (`--advisor`).
    ///
    /// The advisor consults a second model for review or a second opinion.
    /// Requires the `advisor` Cargo feature.
    pub fn advisor(self) -> Self {
        self.flag("--advisor")
    }

    /// Select the advisor's model (`--advisor-model <MODEL>`).
    ///
    /// Only meaningful together with [`Command::advisor`].
    pub fn advisor_model(self, model: impl AsRef<OsStr>) -> Self {
        self.value("--advisor-model", model.as_ref().to_os_string())
    }

    /// Cap how many times the advisor may be consulted (`--advisor-max-uses`).
    pub fn advisor_max_uses(self, uses: usize) -> Self {
        self.value("--advisor-max-uses", uses.to_string())
    }

    /// Allow or forbid handing off from the advisor to a human
    /// (`--advisor-human-handoff[=true|false]`).
    pub fn advisor_human_handoff(self, enabled: bool) -> Self {
        self.flag(if enabled {
            "--advisor-human-handoff=true"
        } else {
            "--advisor-human-handoff=false"
        })
    }

    /// Cap the advisor conversation size in kilobytes
    /// (`--advisor-kilobytes-limit`).
    pub fn advisor_kilobytes_limit(self, kilobytes: u32) -> Self {
        self.value("--advisor-kilobytes-limit", kilobytes.to_string())
    }

    // --- hooks ------------------------------------------------------------

    /// Dry-run the `PreToolUse` hooks for one tool and exit (`--hooks-test`).
    ///
    /// Prints what the hooks would do instead of invoking the tool. Pair with
    /// [`Command::hooks_test_input`] to supply the tool input. Requires the
    /// `hooks` Cargo feature.
    pub fn hooks_test(self, tool: impl AsRef<OsStr>) -> Self {
        self.value("--hooks-test", tool.as_ref().to_os_string())
    }

    /// Supply the JSON tool input for [`Command::hooks_test`].
    pub fn hooks_test_input(self, json: impl AsRef<OsStr>) -> Self {
        self.value("--hooks-test-input", json.as_ref().to_os_string())
    }

    // --- tools ------------------------------------------------------------

    /// Allowlist tools by name (`-t/--tools a,b,c`), repeatable.
    ///
    /// Repeat calls extend the list; the flag is emitted once with everything
    /// joined. An empty list means all tools. Core names include `read`,
    /// `write`, `edit`, `bash`, `grep`, `find_files`, `list_dir`, and
    /// `todo_write`; feature-gated tools such as `task`, `advisor`, and
    /// `mcp__<server>__<tool>` are also accepted. Unknown names are reported
    /// and ignored by zerostack. Mutually exclusive with [`Command::no_tools`].
    pub fn tools<I, S>(mut self, tools: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.tools.extend(tools.into_iter().map(Into::into));
        let joined = self.tools.join(",");
        if let Some(index) = self.tools_value
            && let Some(arg) = self.args.get_mut(index)
        {
            arg.text = OsString::from(joined);
            return self;
        }
        self.args.push(Arg {
            text: OsString::from(joined),
            secret: false,
            kind: ArgKind::Value,
            name: Some(OsString::from("--tools")),
        });
        self.tools_value = Some(self.args.len() - 1);
        self
    }

    /// Disable every tool (`--no-tools`).
    ///
    /// Overrides [`Command::tools`]; combining the two fails
    /// [`Command::validate`].
    pub fn no_tools(mut self) -> Self {
        self.no_tools = true;
        self.flag("--no-tools")
    }

    // --- sessions ---------------------------------------------------------

    /// Name the session (`--name <NAME>`).
    ///
    /// The SDK uses this to correlate an instance with its on-disk session
    /// file. Names need not be unique across runs, but a unique name makes
    /// lookup unambiguous.
    ///
    /// Single-valued: a later call replaces the earlier name.
    pub fn name(mut self, name: impl AsRef<OsStr>) -> Self {
        let value = name.as_ref().to_os_string();
        if let Some(index) = self.name_index
            && let Some(arg) = self.args.get_mut(index)
        {
            arg.text = value;
            return self;
        }
        self = self.value("--name", value);
        self.name_index = Some(self.args.len() - 1);
        self
    }

    /// The `--name` value currently configured, if any.
    pub fn name_value(&self) -> Option<&OsStr> {
        self.name_index
            .and_then(|index| self.args.get(index))
            .map(|arg| arg.text.as_os_str())
    }

    /// Load an existing session by ID prefix or name (`--session`).
    ///
    /// Single-valued: a later call replaces the earlier session. Setting an
    /// explicit session also drops `--continue`, because the two select
    /// different continuation targets.
    pub fn session(mut self, id_prefix: impl AsRef<OsStr>) -> Self {
        // `--session` and `--continue` select different continuation targets,
        // so a later call replaces the earlier one in either order.
        self = self.remove_flag("--continue");
        let value = id_prefix.as_ref().to_os_string();
        if let Some(index) = self.session_index
            && let Some(arg) = self.args.get_mut(index)
        {
            arg.text = value;
            return self;
        }
        self = self.value("--session", value);
        self.session_index = Some(self.args.len() - 1);
        self
    }

    /// The `--session` value currently configured, if any.
    pub fn session_value(&self) -> Option<&OsStr> {
        self.session_index
            .and_then(|index| self.args.get(index))
            .map(|arg| arg.text.as_os_str())
    }

    /// Resume the session described by `session`.
    ///
    /// Equivalent to `command.session(&session.id)`, but makes "continue the
    /// record I just loaded" explicit at call sites.
    pub fn resume_session(self, session: &SessionRecord) -> Self {
        self.session(&session.id)
    }

    /// Continue the most recently updated session (`-c/--continue`).
    ///
    /// Mutually exclusive with [`Command::session`], which selects a different
    /// continuation target: the later of the two calls wins.
    pub fn continue_last(mut self) -> Self {
        self = self.remove_flag("--session");
        self.flag("--continue")
    }

    /// List recent sessions and exit (`-r/--resume`).
    ///
    /// This is not a continuation flag: it prints the session picker/list
    /// rather than resuming a session.
    pub fn resume(self) -> Self {
        self.flag("--resume")
    }

    /// Run without writing a session file (`--no-session`).
    ///
    /// The run is ephemeral and cannot be continued. [`Agent`]
    /// checkpoints require sessions, so the agent API rejects this flag unless
    /// [`Agent::without_checkpoints`] is used.
    pub fn no_session(self) -> Self {
        self.flag("--no-session")
    }

    // --- output / logging -------------------------------------------------

    /// Disable colored output (`--no-color`).
    ///
    /// Useful when capturing output for logs or tests.
    pub fn no_color(self) -> Self {
        self.flag("--no-color")
    }

    /// Skip context files such as `AGENTS.md` (`-n/--no-context-files`).
    ///
    /// The system prompt is still loaded; only project context discovery is
    /// disabled.
    pub fn no_context_files(self) -> Self {
        self.flag("--no-context-files")
    }

    /// Skip hooks for this run (`--no-hooks`).
    ///
    /// Requires the `hooks` Cargo feature to be present in the binary even
    /// though it disables them, because the flag itself is feature-gated.
    pub fn no_hooks(self) -> Self {
        self.flag("--no-hooks")
    }

    /// Increase log verbosity (`-v/--verbose`).
    pub fn verbose(self) -> Self {
        self.flag("--verbose")
    }

    /// Write logs to a file (`--log-file <PATH>`).
    pub fn log_file(self, path: impl AsRef<OsStr>) -> Self {
        self.value("--log-file", path.as_ref().to_os_string())
    }

    /// Set the log filter level (`--log-level <LEVEL>`).
    ///
    /// Accepts the usual tracing levels, such as `error`, `warn`, `info`,
    /// `debug`, and `trace`.
    pub fn log_level(self, level: impl AsRef<OsStr>) -> Self {
        self.value("--log-level", level.as_ref().to_os_string())
    }

    /// Emit run-state signals on a Unix socket (`--status-socket <PATH>`).
    ///
    /// External observers, including [`Instance`](crate::instance::Instance), read JSON
    /// state changes from the socket. Requires the `status-signals` Cargo
    /// feature.
    ///
    /// Single-valued: a later call replaces the earlier path, so a listener
    /// configured through [`SpawnOptions`](crate::instance::SpawnOptions) overrides one
    /// already set on the command instead of passing the flag twice.
    pub fn status_socket(mut self, path: impl AsRef<OsStr>) -> Self {
        let value = path.as_ref().to_os_string();
        if let Some(index) = self.status_socket_index
            && let Some(arg) = self.args.get_mut(index)
        {
            arg.text = value;
            return self;
        }
        self = self.value("--status-socket", value);
        self.status_socket_index = Some(self.args.len() - 1);
        self
    }

    /// The `--status-socket` value currently configured, if any.
    pub fn status_socket_value(&self) -> Option<&OsStr> {
        self.status_socket_index
            .and_then(|index| self.args.get(index))
            .map(|arg| arg.text.as_os_str())
    }

    // --- worktrees --------------------------------------------------------

    /// Run in a named git worktree (`--worktree <NAME>`).
    ///
    /// Requires the `git-worktree` Cargo feature and a git repository. Pair
    /// with [`Command::wt_force`] to replace an existing worktree.
    pub fn worktree(mut self, name: impl AsRef<OsStr>) -> Self {
        self.has_worktree = true;
        self.value("--worktree", name.as_ref().to_os_string())
    }

    /// Run in a timestamped worktree (`--parallel`).
    ///
    /// Implies [`Command::wt_auto_merge`] and is intended for concurrent
    /// runs. Requires the `git-worktree` Cargo feature.
    pub fn parallel(mut self) -> Self {
        self.has_worktree = true;
        self.flag("--parallel")
    }

    /// Merge the worktree back automatically when the run ends
    /// (`--wt-auto-merge`).
    ///
    /// Has no effect without [`Command::worktree`] or [`Command::parallel`];
    /// [`Command::warnings`] reports that.
    pub fn wt_auto_merge(self) -> Self {
        self.flag("--wt-auto-merge")
    }

    /// Put worktrees under an explicit base directory (`--wt-base-dir <PATH>`).
    pub fn wt_base_dir(self, path: impl AsRef<OsStr>) -> Self {
        self.value("--wt-base-dir", path.as_ref().to_os_string())
    }

    /// Recreate the worktree even if it already exists (`--wt-force`).
    ///
    /// Only valid with [`Command::worktree`] or [`Command::parallel`];
    /// [`Command::validate`] rejects it on its own.
    pub fn wt_force(mut self) -> Self {
        self.wt_force = true;
        self.flag("--wt-force")
    }

    // --- loop -------------------------------------------------------------

    /// Set the prompt that drives each loop iteration (`--loop-prompt <TEXT>`).
    ///
    /// This is the task text for the loop, separate from the positional
    /// message and from the system prompt. Requires the `loop` Cargo feature.
    pub fn loop_prompt(self, prompt: impl AsRef<OsStr>) -> Self {
        self.value("--loop-prompt", prompt.as_ref().to_os_string())
    }

    /// Read the loop iteration prompt from a file (`--loop-plan <PATH>`).
    ///
    /// Requires the `loop` Cargo feature.
    pub fn loop_plan(self, path: impl AsRef<OsStr>) -> Self {
        self.value("--loop-plan", path.as_ref().to_os_string())
    }

    /// Cap the number of loop iterations (`--loop-max <N>`).
    ///
    /// Requires the `loop` Cargo feature.
    pub fn loop_max(self, iterations: u32) -> Self {
        self.value("--loop-max", iterations.to_string())
    }

    /// Run a validation command after each iteration (`--loop-run <CMD>`).
    ///
    /// A failing command makes the next iteration address the failure. Requires
    /// the `loop` Cargo feature.
    pub fn loop_run(self, cmd: impl AsRef<OsStr>) -> Self {
        self.value("--loop-run", cmd.as_ref().to_os_string())
    }

    // --- secrets ----------------------------------------------------------

    /// Pass an API key through an environment variable instead of argv.
    ///
    /// This is the safe spelling: `--api-key` is visible to other users in
    /// `ps`/`htop`, while an environment variable is not. `env_var` should be
    /// the variable the selected provider reads (see
    /// [`provider_api_key_env`]).
    pub fn api_key_env(self, env_var: impl Into<OsString>, key: impl AsRef<OsStr>) -> Self {
        self.env(env_var, key.as_ref().to_os_string())
    }

    /// Pass an API key through the provider's documented environment variable.
    ///
    /// Unknown providers are left unchanged; use [`Command::api_key_env`] with
    /// the custom provider's configured `api_key_env` instead.
    pub fn api_key_for_provider(self, provider: impl AsRef<str>, key: impl AsRef<OsStr>) -> Self {
        match provider_api_key_env(provider.as_ref()) {
            Some(var) => self.api_key_env(var, key),
            None => self,
        }
    }

    /// Copy the provider's API key from the SDK process environment into the
    /// child's environment, when the variable is set.
    ///
    /// Convenient for local tools that already authenticate through the
    /// environment. Does nothing for an unknown provider or an unset variable.
    pub fn api_key_from_env(self, provider: impl AsRef<str>) -> Self {
        match provider_api_key_env(provider.as_ref()) {
            Some(var) => match std::env::var_os(var) {
                Some(value) => self.api_key_env(var, value),
                None => self,
            },
            None => self,
        }
    }

    // --- process environment ---------------------------------------------

    /// Set the child process's working directory.
    ///
    /// This is also where zerostack looks for `.zerostack/prompts/`,
    /// `AGENTS.md`, and its git worktree. Defaults to the SDK process's
    /// current directory.
    pub fn cwd(mut self, dir: impl Into<PathBuf>) -> Self {
        self.cwd = Some(dir.into());
        self
    }

    /// Set one environment variable for the child.
    ///
    /// Repeatable; a later call wins for the same key. Variables are added on
    /// top of the inherited environment unless [`Command::env_clear`] is used.
    pub fn env(mut self, key: impl Into<OsString>, value: impl Into<OsString>) -> Self {
        self.envs.push((key.into(), value.into()));
        self
    }

    /// Start the child from an empty environment (`env_clear`).
    ///
    /// Pairs with explicit [`Command::env`] calls, which must then supply
    /// everything the child needs (provider key, `HOME`, and so on).
    pub fn env_clear(mut self) -> Self {
        self.env_clear = true;
        self
    }

    /// Set `ZS_DATA_DIR` for the child: session files, tool outputs, and logs.
    ///
    /// The SDK also reads this variable to find the session store that
    /// corresponds to the child.
    pub fn data_dir(self, dir: impl AsRef<OsStr>) -> Self {
        self.env("ZS_DATA_DIR", dir.as_ref().to_os_string())
    }

    /// Set `ZS_CONFIG_DIR` for the child.
    ///
    /// Overrides where zerostack reads its configuration file.
    pub fn config_dir(self, dir: impl AsRef<OsStr>) -> Self {
        self.env("ZS_CONFIG_DIR", dir.as_ref().to_os_string())
    }

    /// Set `HOME` for the child.
    ///
    /// Useful to isolate global state (prompts, themes, credentials) during
    /// tests.
    pub fn home(self, dir: impl AsRef<OsStr>) -> Self {
        self.env("HOME", dir.as_ref().to_os_string())
    }

    /// Set `ZS_PROMPTS_DIR` for the child.
    ///
    /// The value is a `:`-separated list of extra prompt directories, applied
    /// after any [`Command::prompts_dir`] flags with the same precedence
    /// rules.
    pub fn prompts_env_dir(self, dir: impl AsRef<OsStr>) -> Self {
        self.env("ZS_PROMPTS_DIR", dir.as_ref().to_os_string())
    }

    /// Let the child read the SDK's stdin. Off by default: zerostack asks
    /// first-run questions on stdin, and a headless driver must not block on
    /// them.
    pub fn inherit_stdin(mut self) -> Self {
        self.inherit_stdin = true;
        self
    }

    // --- rendering --------------------------------------------------------

    /// Whether this command contains `flag` (exact or `flag=value`).
    pub fn has_flag(&self, flag: &str) -> bool {
        if let Some(custom_mode) = &self.custom_mode {
            if custom_mode == OsStr::new(flag) {
                return true;
            }
        } else if self.mode.flag() == Some(flag) {
            return true;
        }
        self.args.iter().any(|arg| match arg.kind {
            ArgKind::Flag => {
                let text = arg.text.to_string_lossy();
                text == flag
                    || text
                        .strip_prefix(flag)
                        .is_some_and(|rest| rest.starts_with('='))
            }
            ArgKind::Value => arg
                .name
                .as_deref()
                .is_some_and(|name| name == OsStr::new(flag)),
            ArgKind::Positional => false,
        })
    }

    fn needs_end_of_options(&self) -> bool {
        self.args.iter().any(|arg| {
            arg.kind == ArgKind::Positional && arg.text.to_string_lossy().starts_with('-')
        })
    }

    fn push_arg(argv: &mut Vec<OsString>, arg: &Arg) {
        match (&arg.name, arg.kind) {
            (Some(name), ArgKind::Value) => {
                let mut joined = name.clone();
                joined.push("=");
                joined.push(&arg.text);
                argv.push(joined);
            }
            _ => argv.push(arg.text.clone()),
        }
    }

    fn push_redacted_arg(argv: &mut Vec<String>, arg: &Arg) {
        let text = if arg.secret {
            "***".to_string()
        } else {
            arg.text.to_string_lossy().into_owned()
        };
        match (&arg.name, arg.kind) {
            (Some(name), ArgKind::Value) => {
                argv.push(format!("{}={text}", name.to_string_lossy()));
            }
            _ => argv.push(text),
        }
    }

    fn extend_argv(&self, argv: &mut Vec<OsString>) {
        if self.needs_end_of_options() {
            for arg in self
                .args
                .iter()
                .filter(|arg| arg.kind != ArgKind::Positional)
            {
                Self::push_arg(argv, arg);
            }
            argv.push(OsString::from("--"));
            for arg in self
                .args
                .iter()
                .filter(|arg| arg.kind == ArgKind::Positional)
            {
                Self::push_arg(argv, arg);
            }
        } else {
            for arg in &self.args {
                Self::push_arg(argv, arg);
            }
        }
    }

    fn extend_redacted_argv(&self, argv: &mut Vec<String>) {
        if self.needs_end_of_options() {
            for arg in self
                .args
                .iter()
                .filter(|arg| arg.kind != ArgKind::Positional)
            {
                Self::push_redacted_arg(argv, arg);
            }
            argv.push("--".to_string());
            for arg in self
                .args
                .iter()
                .filter(|arg| arg.kind == ArgKind::Positional)
            {
                Self::push_redacted_arg(argv, arg);
            }
        } else {
            for arg in &self.args {
                Self::push_redacted_arg(argv, arg);
            }
        }
    }

    /// Reject combinations that cannot mean anything.
    ///
    /// Runs before every spawn, so an invalid command never starts a process.
    pub fn validate(&self) -> Result<()> {
        if self.no_tools && !self.tools.is_empty() {
            return Err(Error::InvalidArgs(
                "`--tools` and `--no-tools` are mutually exclusive".into(),
            ));
        }
        if self.wt_force && !self.has_worktree {
            return Err(Error::InvalidArgs(
                "`--wt-force` only applies to `--worktree`/`--parallel`".into(),
            ));
        }
        if self.has_flag("--no-system-prompt") && self.has_flag("--load-prompt") {
            return Err(Error::InvalidArgs(
                "`--no-system-prompt` and `--load-prompt` are mutually exclusive".into(),
            ));
        }
        if self.custom_mode.is_none() && self.mode == Mode::Interactive {
            return Err(Error::InvalidArgs(
                "interactive mode needs a terminal; the SDK drives `--print` and `--loop` only"
                    .into(),
            ));
        }
        Ok(())
    }

    /// Check the command against `binary` with the full preflight.
    ///
    /// This enforces validity, the binary's minimum version, and every
    /// feature-gated flag. It names the Cargo feature to rebuild with instead
    /// of letting clap reject the flag with an opaque error.
    pub fn check(&self, binary: &Binary) -> Result<()> {
        self.preflight(binary, Preflight::Full)
    }

    /// Check the command against `binary` with an explicit preflight policy.
    pub fn preflight(&self, binary: &Binary, policy: Preflight) -> Result<()> {
        self.validate()?;
        if policy == Preflight::Off {
            return Ok(());
        }
        if policy == Preflight::VersionOnly {
            let Some(minimum) = binary.min_version() else {
                return Ok(());
            };
            let version = binary.version()?;
            let capabilities = Capabilities {
                version: Some(version),
                ..Capabilities::default()
            };
            return self.preflight_capabilities(&capabilities, Some(minimum), policy);
        }
        let capabilities = binary.capabilities()?;
        self.preflight_capabilities(capabilities, binary.min_version(), policy)
    }

    /// [`Command::check`] against this command's binary.
    ///
    /// A binary retained by [`Command::new`], [`Command::discover`], or
    /// [`Command::from_binary`] reuses its cached probe; a bare
    /// [`Command::from_program`] probes the executable each time.
    pub fn check_binary(&self) -> Result<()> {
        self.check_binary_with(Preflight::Full)
    }

    /// [`Command::check_binary`] with an explicit preflight policy.
    pub fn check_binary_with(&self, policy: Preflight) -> Result<()> {
        match &self.binary {
            Some(binary) => self.preflight(binary, policy),
            None => self.preflight(&Binary::at(self.program()), policy),
        }
    }

    /// Async form of [`Command::check`].
    #[cfg(feature = "async")]
    pub async fn check_async(&self, binary: &Binary) -> Result<()> {
        self.preflight_async(binary, Preflight::Full).await
    }

    /// Async form of [`Command::preflight`].
    #[cfg(feature = "async")]
    pub async fn preflight_async(&self, binary: &Binary, policy: Preflight) -> Result<()> {
        self.validate()?;
        if policy == Preflight::Off {
            return Ok(());
        }
        if policy == Preflight::VersionOnly {
            let Some(minimum) = binary.min_version() else {
                return Ok(());
            };
            let version = binary.version_async().await?;
            let capabilities = Capabilities {
                version: Some(version),
                ..Capabilities::default()
            };
            return self.preflight_capabilities(&capabilities, Some(minimum), policy);
        }
        let capabilities = binary.capabilities_async().await?;
        self.preflight_capabilities(capabilities, binary.min_version(), policy)
    }

    /// Async form of [`Command::check_binary`].
    #[cfg(feature = "async")]
    pub async fn check_binary_async(&self) -> Result<()> {
        self.check_binary_with_async(Preflight::Full).await
    }

    /// Async form of [`Command::check_binary_with`].
    #[cfg(feature = "async")]
    pub async fn check_binary_with_async(&self, policy: Preflight) -> Result<()> {
        match &self.binary {
            Some(binary) => self.preflight_async(binary, policy).await,
            None => {
                self.preflight_async(&Binary::at(self.program()), policy)
                    .await
            }
        }
    }

    /// [`Command::check`] against already-probed capabilities with the default
    /// minimum version.
    pub fn check_capabilities(&self, capabilities: &Capabilities) -> Result<()> {
        self.preflight_capabilities(
            capabilities,
            Some(crate::binary::MIN_ZEROSTACK_VERSION),
            Preflight::Full,
        )
    }

    fn preflight_capabilities(
        &self,
        capabilities: &Capabilities,
        min_version: Option<&str>,
        policy: Preflight,
    ) -> Result<()> {
        self.validate()?;
        if let Some(minimum) = min_version {
            capabilities.ensure_min_version_at_least(minimum)?;
        }
        // Flags introduced after `MIN_ZEROSTACK_VERSION` need a newer release;
        // only enforced while a minimum version is enforced at all, so
        // `Binary::without_version_check` stays an escape hatch.
        if min_version.is_some() {
            for (flag, minimum) in version_flags() {
                if self.has_flag(flag) {
                    capabilities.ensure_min_version_at_least(minimum)?;
                }
            }
        }
        if policy == Preflight::Full {
            for (flag, feature) in feature_flags() {
                if self.has_flag(flag) {
                    capabilities.require(flag, feature)?;
                }
            }
            for (flag, feature) in &self.required_features {
                if self.has_flag(flag) {
                    capabilities.require(flag, feature)?;
                }
            }
        }
        Ok(())
    }

    /// Non-fatal hints about flags that are valid but have no effect.
    pub fn warnings(&self) -> Vec<String> {
        let mut warnings = Vec::new();
        if self.has_flag("--sandbox-network")
            && !self.has_flag("--sandbox")
            && !self.has_flag("--sandbox-required")
        {
            warnings.push(
                "`--sandbox-network` has no effect without `--sandbox` or `--sandbox-required`"
                    .into(),
            );
        }
        if self.has_flag("--wt-auto-merge")
            && !self.has_flag("--worktree")
            && !self.has_flag("--parallel")
        {
            warnings.push("`--wt-auto-merge` has no effect without a worktree".into());
        }
        warnings
    }

    /// The validated, fully-quoted-free argv, program first.
    pub fn argv(&self) -> Result<Vec<OsString>> {
        self.validate()?;
        let mut argv = Vec::with_capacity(self.args.len() + 3);
        argv.push(self.program.as_os_str().to_os_string());
        if let Some(flag) = &self.custom_mode {
            argv.push(flag.clone());
        } else if let Some(flag) = self.mode.flag() {
            argv.push(OsString::from(flag));
        }
        self.extend_argv(&mut argv);
        Ok(argv)
    }

    /// Same as [`Command::argv`] with secret values replaced by `***`.
    pub fn redacted_argv(&self) -> Vec<String> {
        let mut argv = vec![self.program.display().to_string()];
        if let Some(flag) = &self.custom_mode {
            argv.push(flag.to_string_lossy().into_owned());
        } else {
            argv.extend(mode_flag_strings(self.mode));
        }
        self.extend_redacted_argv(&mut argv);
        argv
    }

    /// One-line, shell-ish rendering safe to log.
    pub fn redacted_command_line(&self) -> String {
        self.redacted_argv()
            .iter()
            .map(|a| quote(a))
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// A `std::process::Command` for this argv and environment, with stdio
    /// left for the caller to set.
    pub fn std_command(&self) -> Result<StdCommand> {
        let argv = self.argv()?;
        let mut cmd = StdCommand::new(&argv[0]);
        cmd.args(&argv[1..]);
        if let Some(dir) = &self.cwd {
            cmd.current_dir(dir);
        }
        if self.env_clear {
            cmd.env_clear();
        }
        for (key, value) in &self.envs {
            cmd.env(key, value);
        }
        cmd.stdin(if self.inherit_stdin {
            Stdio::inherit()
        } else {
            Stdio::null()
        });
        Ok(cmd)
    }

    /// Environment the child will see, on top of the inherited one.
    pub fn extra_env(&self) -> &[(OsString, OsString)] {
        &self.envs
    }

    /// Whether [`Command::env_clear`] was called.
    pub fn clears_env(&self) -> bool {
        self.env_clear
    }

    /// Working directory for the child, if set.
    pub fn working_dir(&self) -> Option<&Path> {
        self.cwd.as_deref()
    }

    /// Whether the child inherits stdin.
    pub fn inherits_stdin(&self) -> bool {
        self.inherit_stdin
    }
}

impl Command {
    /// Run one prompt and return its response.
    ///
    /// This is [`Run::print`] with this command as the subject.
    pub fn run(&self, prompt: &str) -> Result<PrintOutput> {
        Run::print(self, prompt)
    }

    /// Run one prompt with explicit per-run options.
    pub fn run_with_options(&self, prompt: &str, options: &RunOptions) -> Result<PrintOutput> {
        Run::print_with_options(self, prompt, options)
    }

    /// Run one prompt and return the response plus its session record.
    pub fn run_session(&self, prompt: &str) -> Result<SessionOutput> {
        Run::print_session(self, prompt)
    }

    /// Run one prompt with explicit options and return its session record too.
    pub fn run_session_with_options(
        &self,
        prompt: &str,
        options: &RunOptions,
    ) -> Result<SessionOutput> {
        Run::print_session_with_options(self, prompt, options)
    }

    /// Run this command as-is with default options.
    ///
    /// Unlike [`Command::run`], this does not append a prompt or change the
    /// mode. A non-zero exit is returned as [`Error::Exit`].
    pub fn execute(&self) -> Result<PrintOutput> {
        Run::execute(self, &RunOptions::default())
    }

    /// Run this command as-is with explicit options.
    pub fn execute_with_options(&self, options: &RunOptions) -> Result<PrintOutput> {
        Run::execute(self, options)
    }

    /// Create a named agent for this command.
    pub fn agent(&self, name: impl Into<String>) -> Agent {
        Agent::new(self).with_name(name)
    }

    /// Start a named multi-turn conversation for this command.
    pub fn conversation(&self, name: impl Into<String>) -> Result<Conversation> {
        Conversation::with_name(self, name)
    }
}

#[cfg(feature = "async")]
impl Command {
    /// Async form of [`Command::run`].
    pub async fn run_async(&self, prompt: &str) -> Result<PrintOutput> {
        crate::asynchronous::AsyncRun::print(self, prompt).await
    }

    /// Async form of [`Command::run_with_options`].
    pub async fn run_with_options_async(
        &self,
        prompt: &str,
        options: &RunOptions,
    ) -> Result<PrintOutput> {
        crate::asynchronous::AsyncRun::print_with_options(self, prompt, options).await
    }

    /// Async form of [`Command::run_session`].
    pub async fn run_session_async(&self, prompt: &str) -> Result<SessionOutput> {
        crate::asynchronous::AsyncRun::print_session(self, prompt).await
    }

    /// Async form of [`Command::run_session_with_options`].
    pub async fn run_session_with_options_async(
        &self,
        prompt: &str,
        options: &RunOptions,
    ) -> Result<SessionOutput> {
        crate::asynchronous::AsyncRun::print_session_with_options(self, prompt, options).await
    }

    /// Async form of [`Command::execute`].
    pub async fn execute_async(&self) -> Result<PrintOutput> {
        crate::asynchronous::AsyncRun::execute(self, &RunOptions::default()).await
    }

    /// Async form of [`Command::execute_with_options`].
    pub async fn execute_with_options_async(&self, options: &RunOptions) -> Result<PrintOutput> {
        crate::asynchronous::AsyncRun::execute(self, options).await
    }

    /// Create a named async agent for this command.
    pub fn async_agent(&self, name: impl Into<String>) -> crate::asynchronous::AsyncAgent {
        crate::asynchronous::AsyncAgent::new(self).with_name(name)
    }

    /// Start a named async multi-turn conversation for this command.
    pub fn async_conversation(
        &self,
        name: impl Into<String>,
    ) -> Result<crate::asynchronous::AsyncConversation> {
        crate::asynchronous::AsyncConversation::with_name(self, name)
    }
}

impl fmt::Debug for Command {
    /// Never prints secret argument values.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Command")
            .field("argv", &self.redacted_argv())
            .field("cwd", &self.cwd)
            .field("inherits_stdin", &self.inherit_stdin)
            .finish()
    }
}

impl fmt::Display for Command {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.redacted_command_line())
    }
}

fn mode_flag_strings(mode: Mode) -> Vec<String> {
    mode.flag().map(String::from).into_iter().collect()
}

/// Minimal shell quoting so a redacted command line stays copy-pasteable.
fn quote(arg: &str) -> String {
    if !arg.is_empty()
        && arg
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./=:,+@%".contains(c))
    {
        return arg.to_string();
    }
    format!("'{}'", arg.replace('\'', r"'\''"))
}

/// Environment variable zerostack reads for a provider's API key.
///
/// This mirrors `ProviderKind::env_var` in zerostack's `auth.rs`. Custom
/// providers may define a different `api_key_env`; use [`Command::api_key_env`]
/// for those.
pub fn provider_api_key_env(provider: &str) -> Option<&'static str> {
    match provider.to_ascii_lowercase().as_str() {
        "openrouter" => Some("OPENROUTER_API_KEY"),
        "openai" | "custom" => Some("OPENAI_API_KEY"),
        "anthropic" => Some("ANTHROPIC_API_KEY"),
        "gemini" | "google" => Some("GEMINI_API_KEY"),
        "ollama" => Some("OLLAMA_API_KEY"),
        "opencode-zen" | "opencode-go" => Some("OPENCODE_API_KEY"),
        _ => None,
    }
}

/// CLI flag -> oldest zerostack release that accepts it, for flags added after
/// [`MIN_ZEROSTACK_VERSION`](crate::binary::MIN_ZEROSTACK_VERSION).
fn version_flags() -> &'static [(&'static str, &'static str)] {
    &[("--no-system-prompt", "1.8.7")]
}

/// CLI flag -> Cargo feature that must be compiled into the binary.
fn feature_flags() -> &'static [(&'static str, &'static str)] {
    &[
        ("--loop", "loop"),
        ("--loop-prompt", "loop"),
        ("--loop-plan", "loop"),
        ("--loop-max", "loop"),
        ("--loop-run", "loop"),
        ("--status-socket", "status-signals"),
        ("--worktree", "git-worktree"),
        ("--parallel", "git-worktree"),
        ("--wt-auto-merge", "git-worktree"),
        ("--wt-base-dir", "git-worktree"),
        ("--wt-force", "git-worktree"),
        ("--custom-mcp", "mcp"),
        ("--custom-mcp-http", "mcp"),
        ("--advisor", "advisor"),
        ("--advisor-model", "advisor"),
        ("--advisor-max-uses", "advisor"),
        ("--advisor-human-handoff", "advisor"),
        ("--advisor-kilobytes-limit", "advisor"),
        ("--no-hooks", "hooks"),
        ("--hooks-test", "hooks"),
        ("--hooks-test-input", "hooks"),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cmd() -> Command {
        Command::from_program("/usr/bin/zerostack")
    }

    #[test]
    fn binary_command_retains_the_probe_target() {
        let binary = Binary::at("/usr/bin/zerostack");
        for command in [Command::from_binary(&binary), binary.command()] {
            assert_eq!(command.program(), Path::new("/usr/bin/zerostack"));
            assert_eq!(
                command.binary().map(Binary::path),
                Some(Path::new("/usr/bin/zerostack"))
            );
        }
    }

    #[test]
    fn print_mode_prepends_flag() {
        let argv = cmd().print().message("hello world").argv().unwrap();
        assert_eq!(
            argv,
            [
                OsString::from("/usr/bin/zerostack"),
                OsString::from("--print"),
                OsString::from("hello world"),
            ]
        );
    }

    #[test]
    fn loop_mode_replaces_print() {
        let c = cmd().print().loop_mode();
        assert_eq!(c.mode_flag(), Mode::Loop);
        assert_eq!(c.redacted_argv(), ["/usr/bin/zerostack", "--loop"]);
    }

    #[test]
    fn secret_values_are_redacted() {
        let c = cmd().print().api_key("sk-or-v1-DEADBEEF").model("m");
        let redacted = c.redacted_command_line();
        assert!(!redacted.contains("DEADBEEF"), "{redacted}");
        assert!(redacted.contains("***"), "{redacted}");
        assert!(format!("{c:?}").contains("***"));
        // The real argv still carries it, for the child only.
        assert!(
            c.argv()
                .unwrap()
                .contains(&OsString::from("--api-key=sk-or-v1-DEADBEEF"))
        );
        assert!(c.redacted_argv().contains(&"--api-key=***".to_string()));
    }

    #[test]
    fn setting_a_session_drops_continue() {
        let c = cmd().print().continue_last().session("abc").name("n");
        assert!(!c.has_flag("--continue"));
        assert_eq!(c.session_value(), Some(OsStr::new("abc")));
        assert_eq!(c.name_value(), Some(OsStr::new("n")));
        let argv = c.redacted_argv();
        assert!(!argv.iter().any(|arg| arg == "--continue"), "{argv:?}");
        assert!(argv.contains(&"--session=abc".to_string()), "{argv:?}");
        assert!(argv.contains(&"--name=n".to_string()), "{argv:?}");
    }

    #[test]
    fn continuing_drops_an_explicit_session() {
        // The two continuation flags are single-select in both orders; the
        // later call wins.
        let c = cmd().print().name("n").session("abc").continue_last();
        assert!(c.has_flag("--continue"));
        assert_eq!(c.session_value(), None);
        assert_eq!(c.name_value(), Some(OsStr::new("n")));
        let argv = c.redacted_argv();
        assert!(argv.iter().any(|arg| arg == "--continue"), "{argv:?}");
        assert!(
            !argv.iter().any(|arg| arg.starts_with("--session")),
            "{argv:?}"
        );
        assert!(argv.contains(&"--name=n".to_string()), "{argv:?}");
        c.validate().unwrap();

        // Re-selecting a session afterwards leaves exactly one continuation
        // flag and keeps a single `--session=value` argument.
        let argv = c.session("xyz").redacted_argv();
        assert!(!argv.iter().any(|arg| arg == "--continue"), "{argv:?}");
        assert_eq!(
            argv.iter()
                .filter(|arg| arg.starts_with("--session"))
                .count(),
            1,
            "{argv:?}"
        );
        assert!(argv.contains(&"--session=xyz".to_string()), "{argv:?}");
    }

    #[test]
    fn name_and_session_are_single_valued() {
        let c = cmd()
            .print()
            .name("first")
            .name("second")
            .session("aaa")
            .session("bbb");
        assert_eq!(c.name_value(), Some(OsStr::new("second")));
        assert_eq!(c.session_value(), Some(OsStr::new("bbb")));
        let argv = c.redacted_argv();
        assert_eq!(
            argv.iter().filter(|arg| arg.starts_with("--name=")).count(),
            1
        );
        assert_eq!(
            argv.iter()
                .filter(|arg| arg.starts_with("--session="))
                .count(),
            1
        );
        assert!(argv.contains(&"--name=second".to_string()));
        assert!(argv.contains(&"--session=bbb".to_string()));
    }

    #[test]
    fn status_socket_is_single_valued() {
        let c = cmd()
            .print()
            .status_socket("/tmp/old.sock")
            .status_socket("/tmp/new.sock");
        let argv = c.argv().unwrap();
        let sockets: Vec<_> = argv
            .iter()
            .filter(|arg| arg.to_string_lossy().starts_with("--status-socket="))
            .collect();
        assert_eq!(sockets.len(), 1, "{argv:?}");
        assert_eq!(sockets[0], OsStr::new("--status-socket=/tmp/new.sock"));
    }

    #[test]
    fn tools_are_comma_joined() {
        let c = cmd().print().tools(["read", "write"]).tools(["bash"]);
        assert_eq!(
            c.redacted_argv(),
            ["/usr/bin/zerostack", "--print", "--tools=read,write,bash",]
        );
    }

    #[test]
    fn system_prompt_builder_uses_prompt_ids() {
        for (prompt, id) in [
            (SystemPrompt::Code, "code"),
            (SystemPrompt::Ask, "ask"),
            (SystemPrompt::Plan, "plan"),
            (SystemPrompt::ReviewSecurity, "review-security"),
            (SystemPrompt::Tutor, "tutor"),
            (SystemPrompt::Generic("mine".into()), "mine"),
        ] {
            let c = cmd().print().system_prompt(prompt);
            assert!(
                c.redacted_argv().contains(&format!("--load-prompt={id}")),
                "{id}"
            );
        }
    }

    #[test]
    fn sandbox_network_expresses_false() {
        let on = cmd().sandbox_network(true).redacted_argv();
        let off = cmd().sandbox_network(false).redacted_argv();
        assert!(on.contains(&"--sandbox-network=true".to_string()));
        assert!(off.contains(&"--sandbox-network=false".to_string()));
    }

    #[test]
    fn rejects_tools_and_no_tools() {
        let err = cmd()
            .print()
            .tools(["read"])
            .no_tools()
            .validate()
            .unwrap_err();
        assert!(matches!(err, Error::InvalidArgs(_)));
    }

    #[test]
    fn rejects_wt_force_alone() {
        let err = cmd().print().wt_force().validate().unwrap_err();
        assert!(matches!(err, Error::InvalidArgs(_)));
        assert!(cmd().print().worktree("x").wt_force().validate().is_ok());
    }

    #[test]
    fn rejects_interactive_mode() {
        let err = cmd().validate().unwrap_err();
        assert!(matches!(err, Error::InvalidArgs(_)));
        assert!(cmd().print().validate().is_ok());
    }

    #[test]
    fn stdin_is_null_by_default() {
        let c = cmd().print();
        assert!(!c.inherits_stdin());
        assert!(c.inherit_stdin().inherits_stdin());
    }

    #[test]
    fn remove_flag_keeps_the_remaining_tracked_indexes_valid() {
        let command = cmd()
            .print()
            .name("first")
            .session("sess")
            .status_socket("/tmp/status.sock")
            .tools(["read"])
            .permission(PermissionMode::ReadOnly)
            .remove_flag("--name");
        assert_eq!(command.name_value(), None);
        assert_eq!(command.session_value(), Some(OsStr::new("sess")));
        assert_eq!(
            command.status_socket_value(),
            Some(OsStr::new("/tmp/status.sock"))
        );
        assert!(command.has_flag("--tools"));
        assert!(command.has_flag("--read-only"));

        let updated = command
            .name("second")
            .session("other")
            .status_socket("/tmp/other.sock")
            .tools(["write"])
            .permission(PermissionMode::AcceptAll);
        let argv = updated.redacted_argv();
        for expected in [
            "--name=second",
            "--session=other",
            "--status-socket=/tmp/other.sock",
            "--tools=read,write",
            "--accept-all",
        ] {
            assert!(argv.contains(&expected.to_string()), "{argv:?}");
        }
        assert!(!argv.contains(&"--read-only".to_string()), "{argv:?}");
        for prefix in ["--name=", "--session=", "--status-socket=", "--tools="] {
            assert_eq!(
                argv.iter().filter(|arg| arg.starts_with(prefix)).count(),
                1,
                "{prefix} must stay single-valued: {argv:?}"
            );
        }
    }

    #[test]
    fn removing_a_permission_flag_frees_the_tracked_slot() {
        let command = cmd()
            .print()
            .permission(PermissionMode::ReadOnly)
            .remove_flag("--read-only");
        assert!(!command.has_flag("--read-only"));
        assert_eq!(
            command
                .permission(PermissionMode::Yolo)
                .redacted_argv()
                .iter()
                .filter(|arg| *arg == "--yolo")
                .count(),
            1
        );
    }

    #[test]
    fn removing_tools_forgets_the_accumulated_list() {
        let command = cmd()
            .print()
            .tools(["read", "write"])
            .remove_flag("--tools")
            .tools(["bash"]);
        assert_eq!(
            command.redacted_argv(),
            ["/usr/bin/zerostack", "--print", "--tools=bash"]
        );
    }

    #[test]
    fn has_flag_matches_the_equals_form_without_overmatching() {
        let command = cmd()
            .print()
            .raw_flag("--sandbox-network=false")
            .raw_value("custom", "x");
        assert!(command.has_flag("--sandbox-network"));
        assert!(!command.has_flag("--sandbox"));
        assert!(command.has_flag("--custom"));
        assert!(!command.has_flag("--cus"));

        // The optional-value form is removed by its flag name, not its token.
        let without = command.remove_flag("--sandbox-network");
        assert!(!without.has_flag("--sandbox-network"));
        assert_eq!(
            without.redacted_argv(),
            ["/usr/bin/zerostack", "--print", "--custom=x"]
        );
    }

    #[test]
    fn provider_api_key_variables_match_the_documented_names() {
        for (provider, variable) in [
            ("openrouter", "OPENROUTER_API_KEY"),
            ("OpenAI", "OPENAI_API_KEY"),
            ("anthropic", "ANTHROPIC_API_KEY"),
            ("google", "GEMINI_API_KEY"),
            ("ollama", "OLLAMA_API_KEY"),
            ("opencode-zen", "OPENCODE_API_KEY"),
        ] {
            assert_eq!(provider_api_key_env(provider), Some(variable), "{provider}");
        }
        assert_eq!(provider_api_key_env("unknown-provider"), None);
    }

    #[test]
    fn custom_modes_and_permissions_accept_a_missing_double_dash() {
        let command = cmd().custom_mode("acp").custom_permission("my-permission");
        assert_eq!(command.custom_mode_value(), Some(OsStr::new("--acp")));
        assert!(command.has_flag("--acp"));
        assert!(command.has_flag("--my-permission"));
    }

    #[test]
    fn quoting_survives_spaces_and_quotes() {
        assert_eq!(quote("plain"), "plain");
        assert_eq!(quote("two words"), "'two words'");
        assert_eq!(quote("it's"), r"'it'\''s'");
        assert_eq!(quote(""), "''");
    }

    #[test]
    fn dash_leading_messages_follow_an_end_of_options_separator() {
        let c = cmd().print().model("m").message("-1 + 1?").tools(["read"]);
        assert_eq!(
            c.argv().unwrap(),
            [
                OsString::from("/usr/bin/zerostack"),
                OsString::from("--print"),
                OsString::from("--model=m"),
                OsString::from("--tools=read"),
                OsString::from("--"),
                OsString::from("-1 + 1?"),
            ]
        );
        assert_eq!(
            c.redacted_argv(),
            [
                "/usr/bin/zerostack",
                "--print",
                "--model=m",
                "--tools=read",
                "--",
                "-1 + 1?",
            ]
        );
    }

    #[test]
    fn dash_leading_values_use_the_equals_form() {
        let c = cmd()
            .print()
            .name("-name")
            .session("-session")
            .api_key("-secret")
            .model("-model");
        let argv = c.argv().unwrap();
        assert!(argv.contains(&OsString::from("--name=-name")));
        assert!(argv.contains(&OsString::from("--session=-session")));
        assert!(argv.contains(&OsString::from("--api-key=-secret")));
        assert!(argv.contains(&OsString::from("--model=-model")));

        let redacted = c.redacted_argv();
        assert!(redacted.contains(&"--api-key=***".to_string()));
        assert!(!redacted.iter().any(|arg| arg.contains("-secret")));
    }

    #[test]
    fn ordinary_messages_need_no_separator() {
        let argv = cmd().print().message("hello").argv().unwrap();
        assert_eq!(
            argv,
            [
                OsString::from("/usr/bin/zerostack"),
                OsString::from("--print"),
                OsString::from("hello"),
            ]
        );
    }

    #[test]
    fn serde_uses_stable_names() {
        assert_eq!(
            serde_json::to_string(&Mode::PrintConfig).unwrap(),
            "\"print_config\""
        );
        assert_eq!(
            serde_json::to_string(&PermissionMode::DangerouslySkipPermissions).unwrap(),
            "\"dangerously_skip_permissions\""
        );
        assert_eq!(
            serde_json::from_str::<Mode>("\"loop\"").unwrap(),
            Mode::Loop
        );
    }

    #[test]
    fn command_serde_redacts_secrets_and_omits_envs() {
        let c = cmd()
            .print()
            .api_key("sk-or-v1-DEADBEEF")
            .model("m")
            .env("SECRET_ENV", "secret-value");
        let json = serde_json::to_string(&c).unwrap();
        assert!(!json.contains("DEADBEEF"), "{json}");
        assert!(!json.contains("SECRET_ENV"), "{json}");
        assert!(!json.contains("secret-value"), "{json}");

        let back: Command = serde_json::from_str(&json).unwrap();
        assert_eq!(back.mode_flag(), Mode::Print);
        assert_eq!(back.redacted_argv(), c.redacted_argv());
        assert!(back.extra_env().is_empty());
        assert!(!back.clears_env());
    }

    #[test]
    fn custom_mode_and_permission_roundtrip_in_serde() {
        let command = cmd()
            .print()
            .custom_mode("acp")
            .permission(PermissionMode::ReadOnly)
            .custom_permission("--my-permission")
            .require_feature("--my-permission", "custom-permissions");
        assert!(
            !command.has_flag("--print"),
            "the typed mode is not emitted"
        );
        assert!(command.has_flag("--acp"));
        let json = serde_json::to_string(&command).unwrap();
        let back: Command = serde_json::from_str(&json).unwrap();
        assert_eq!(back.redacted_argv(), command.redacted_argv());
        assert_eq!(back.custom_mode_value(), Some(OsStr::new("--acp")));
        assert_eq!(back.required_features(), command.required_features());
        assert!(back.has_flag("--my-permission"));
    }

    #[test]
    fn command_serde_rejects_invalid_indexes() {
        let c = cmd()
            .print()
            .permission(PermissionMode::ReadOnly)
            .name("n")
            .session("s")
            .status_socket("/tmp/status.sock")
            .tools(["read"]);
        let value = serde_json::to_value(&c).unwrap();

        for field in [
            "permission_index",
            "name_index",
            "session_index",
            "status_socket_index",
            "tools_value",
        ] {
            let mut bad = value.clone();
            bad[field] = serde_json::json!(999);
            let err = serde_json::from_value::<Command>(bad).unwrap_err();
            assert!(err.to_string().contains(field), "{field}: {err}");
        }

        let mut wrong_kind = value.clone();
        wrong_kind["name_index"] = value["permission_index"].clone();
        assert!(serde_json::from_value::<Command>(wrong_kind).is_err());

        let mut wrong_tools = value.clone();
        wrong_tools["tools"] = serde_json::json!(["write"]);
        assert!(serde_json::from_value::<Command>(wrong_tools).is_err());

        let mut duplicate = value.clone();
        duplicate["session_index"] = value["name_index"].clone();
        assert!(serde_json::from_value::<Command>(duplicate).is_err());

        let back: Command = serde_json::from_value(value).unwrap();
        assert_eq!(back.name_value(), Some(OsStr::new("n")));
        assert_eq!(back.session_value(), Some(OsStr::new("s")));
        assert_eq!(
            back.status_socket_value(),
            Some(OsStr::new("/tmp/status.sock"))
        );
    }

    #[test]
    fn has_flag_ignores_values_and_messages() {
        let c = cmd().print().model("--loop").message("--acp");
        assert!(!c.has_flag("--loop"), "values are not flags");
        assert!(!c.has_flag("--acp"), "messages are not flags");
        assert!(c.has_flag("--model"));
        assert!(c.has_flag("--print"));

        let caps = Capabilities {
            version: Some(crate::binary::MIN_ZEROSTACK_VERSION.into()),
            ..Capabilities::default()
        };
        assert!(c.check_capabilities(&caps).is_ok());
    }
}
