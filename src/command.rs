//! Typed `zerostack` command line builder.
//!
//! Every flag the CLI accepts has a method here, so callers never hand-format
//! arguments. Argument values that must not appear in logs are tracked and
//! replaced by `***` in [`Command::redacted_argv`] / `Debug` / `Display`.

use std::ffi::{OsStr, OsString};
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::{Command as StdCommand, Stdio};

use crate::{Binary, Capabilities, Error, Result, SessionRecord};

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

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
enum ArgKind {
    Flag,
    Value,
    Positional,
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
/// # use zerostack_client_sdk::{Binary, Command, Mode, PermissionMode};
/// # fn main() -> zerostack_client_sdk::Result<()> {
/// let binary = Binary::discover()?;
/// let cmd = Command::new(&binary)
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
            if arg.kind != ArgKind::Flag || !is_permission_flag(&arg.text) {
                return Err(format!(
                    "permission_index {index} does not point to a permission flag"
                ));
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

fn is_permission_flag(value: &OsStr) -> bool {
    [
        PermissionMode::Restrictive,
        PermissionMode::ReadOnly,
        PermissionMode::Guarded,
        PermissionMode::AcceptAll,
        PermissionMode::Yolo,
        PermissionMode::DangerouslySkipPermissions,
    ]
    .into_iter()
    .any(|mode| OsStr::new(mode.flag()) == value)
}

impl Command {
    /// Start a command line for `binary`.
    ///
    /// The binary (and its cached capability probe) is retained, so automatic
    /// preflight before spawning does not re-probe on every run.
    pub fn new(binary: &Binary) -> Self {
        Self {
            binary: Some(binary.clone()),
            ..Self::from_program(binary.path())
        }
    }

    /// Same as [`Command::new`], for a bare executable path.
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

    /// Current mode.
    pub fn mode_flag(&self) -> Mode {
        self.mode
    }

    // --- generic escape hatches -------------------------------------------

    /// Append one raw argument.
    pub fn arg(mut self, arg: impl Into<OsString>) -> Self {
        self.args.push(Arg {
            text: arg.into(),
            secret: false,
            kind: ArgKind::Flag,
            name: None,
        });
        self
    }

    /// Append one raw argument whose value must never be logged.
    pub fn secret_arg(mut self, arg: impl Into<OsString>) -> Self {
        self.args.push(Arg {
            text: arg.into(),
            secret: true,
            kind: ArgKind::Value,
            name: None,
        });
        self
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

    /// Select the run mode (`-p`, `--loop`, or the interactive default).
    pub fn mode(mut self, mode: Mode) -> Self {
        self.mode = mode;
        self
    }

    /// `-p/--print`.
    pub fn print(self) -> Self {
        self.mode(Mode::Print)
    }

    /// `--loop`.
    pub fn loop_mode(self) -> Self {
        self.mode(Mode::Loop)
    }

    /// `--print-config`: print the resolved configuration and exit.
    pub fn print_config(self) -> Self {
        self.mode(Mode::PrintConfig)
    }

    /// `--pure-stdout`: with `-p`, also dump tool calls/results to stdout.
    ///
    /// Off by default: `-p` alone leaves stdout holding only the response
    /// text. With this flag stdout becomes a human-facing transcript.
    pub fn pure_stdout(self) -> Self {
        self.flag("--pure-stdout")
    }

    /// Positional `[MESSAGE]...` argument.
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

    /// `--provider`.
    pub fn provider(self, provider: impl AsRef<OsStr>) -> Self {
        self.value("--provider", provider.as_ref().to_os_string())
    }

    /// `--model`.
    pub fn model(self, model: impl AsRef<OsStr>) -> Self {
        self.value("--model", model.as_ref().to_os_string())
    }

    /// `--quick-model`.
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

    /// `--max-tokens`.
    pub fn max_tokens(self, tokens: u64) -> Self {
        self.value("--max-tokens", tokens.to_string())
    }

    /// `--max-agent-turns`.
    pub fn max_agent_turns(self, turns: usize) -> Self {
        self.value("--max-agent-turns", turns.to_string())
    }

    /// `--temperature`.
    pub fn temperature(self, temperature: f64) -> Self {
        self.value("--temperature", temperature.to_string())
    }

    // --- prompts ----------------------------------------------------------

    /// `--load-prompt <NAME>` (same as `/prompt`).
    pub fn prompt_mode(self, name: impl AsRef<OsStr>) -> Self {
        self.value("--load-prompt", name.as_ref().to_os_string())
    }

    /// `--prompts-dir <PATH>`, repeatable.
    pub fn prompts_dir(self, dir: impl AsRef<OsStr>) -> Self {
        self.value("--prompts-dir", dir.as_ref().to_os_string())
    }

    // --- permissions / sandbox -------------------------------------------

    /// One `--restrictive`/`--read-only`/… flag.
    ///
    /// Permission modes are single-select: a later call replaces the earlier
    /// flag, so an impossible combination cannot be built.
    pub fn permission(mut self, mode: PermissionMode) -> Self {
        if let Some(index) = self.permission_index
            && let Some(arg) = self.args.get_mut(index)
        {
            arg.text = OsString::from(mode.flag());
            return self;
        }
        self.args.push(Arg {
            text: OsString::from(mode.flag()),
            secret: false,
            kind: ArgKind::Flag,
            name: None,
        });
        self.permission_index = Some(self.args.len() - 1);
        self
    }

    /// `--sandbox`.
    pub fn sandbox(self, enabled: bool) -> Self {
        if enabled {
            self.flag("--sandbox")
        } else {
            self
        }
    }

    /// `--sandbox-backend <bwrap|zerobox>`.
    pub fn sandbox_backend(self, backend: impl AsRef<OsStr>) -> Self {
        self.value("--sandbox-backend", backend.as_ref().to_os_string())
    }

    /// `--sandbox-required` (implies `--sandbox`).
    pub fn sandbox_required(self) -> Self {
        self.flag("--sandbox-required")
    }

    /// `--sandbox-network[=true|false]`.
    pub fn sandbox_network(self, enabled: bool) -> Self {
        // The flag takes an optional value; the `=value` form is the only one
        // that can express `false`.
        self.flag(if enabled {
            "--sandbox-network=true"
        } else {
            "--sandbox-network=false"
        })
    }

    /// `--sandbox-expose <PATH>`, repeatable.
    pub fn sandbox_expose(self, path: impl AsRef<OsStr>) -> Self {
        self.value("--sandbox-expose", path.as_ref().to_os_string())
    }

    /// `--shell`.
    pub fn shell(self, shell: impl AsRef<OsStr>) -> Self {
        self.value("--shell", shell.as_ref().to_os_string())
    }

    /// `--edit-system <similarity|hashedit>`.
    pub fn edit_system(self, system: impl AsRef<OsStr>) -> Self {
        self.value("--edit-system", system.as_ref().to_os_string())
    }

    // --- MCP / integrations ----------------------------------------------

    /// `--custom-mcp <NAME=COMMAND ...>`, repeatable.
    pub fn custom_mcp(self, name: impl AsRef<OsStr>, command: impl AsRef<OsStr>) -> Self {
        let mut joined = name.as_ref().to_os_string();
        joined.push("=");
        joined.push(command.as_ref());
        self.value("--custom-mcp", joined)
    }

    /// `--custom-mcp-http <NAME=URL>`, repeatable.
    pub fn custom_mcp_http(self, name: impl AsRef<OsStr>, url: impl AsRef<OsStr>) -> Self {
        let mut joined = name.as_ref().to_os_string();
        joined.push("=");
        joined.push(url.as_ref());
        self.value("--custom-mcp-http", joined)
    }

    /// `--disable-lazygit`.
    pub fn disable_lazygit(self) -> Self {
        self.flag("--disable-lazygit")
    }

    // --- advisor ----------------------------------------------------------

    /// `--advisor`: enable the advisor tool.
    pub fn advisor(self) -> Self {
        self.flag("--advisor")
    }

    /// `--advisor-model <MODEL>`.
    pub fn advisor_model(self, model: impl AsRef<OsStr>) -> Self {
        self.value("--advisor-model", model.as_ref().to_os_string())
    }

    /// `--advisor-max-uses <N>`.
    pub fn advisor_max_uses(self, uses: usize) -> Self {
        self.value("--advisor-max-uses", uses.to_string())
    }

    /// `--advisor-human-handoff[=true|false]`.
    pub fn advisor_human_handoff(self, enabled: bool) -> Self {
        self.flag(if enabled {
            "--advisor-human-handoff=true"
        } else {
            "--advisor-human-handoff=false"
        })
    }

    /// `--advisor-kilobytes-limit <N>`.
    pub fn advisor_kilobytes_limit(self, kilobytes: u32) -> Self {
        self.value("--advisor-kilobytes-limit", kilobytes.to_string())
    }

    // --- hooks ------------------------------------------------------------

    /// `--hooks-test <TOOL>`: dry-run PreToolUse hooks for `tool` and exit.
    pub fn hooks_test(self, tool: impl AsRef<OsStr>) -> Self {
        self.value("--hooks-test", tool.as_ref().to_os_string())
    }

    /// `--hooks-test-input <JSON>`: tool input for [`Command::hooks_test`].
    pub fn hooks_test_input(self, json: impl AsRef<OsStr>) -> Self {
        self.value("--hooks-test-input", json.as_ref().to_os_string())
    }

    // --- tools ------------------------------------------------------------

    /// `-t/--tools a,b,c`. Repeat calls extend the list; the flag is emitted
    /// once with everything joined.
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

    /// `--no-tools`.
    pub fn no_tools(mut self) -> Self {
        self.no_tools = true;
        self.flag("--no-tools")
    }

    // --- sessions ---------------------------------------------------------

    /// `--name <NAME>`: the SDK uses this to correlate an instance with its
    /// on-disk session file.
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

    /// `--session <ID-PREFIX>`.
    ///
    /// Single-valued: a later call replaces the earlier session. Setting an
    /// explicit session also drops `--continue`, because the two select
    /// different continuation targets.
    pub fn session(mut self, id_prefix: impl AsRef<OsStr>) -> Self {
        self.drop_continue();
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

    fn drop_continue(&mut self) {
        let mut index = 0;
        while index < self.args.len() {
            if self.args[index].kind == ArgKind::Flag
                && self.args[index].text == OsStr::new("--continue")
            {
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

    /// `-c/--continue`.
    pub fn continue_last(self) -> Self {
        self.flag("--continue")
    }

    /// `-r/--resume` (lists recent sessions and exits).
    pub fn resume(self) -> Self {
        self.flag("--resume")
    }

    /// `--no-session`: ephemeral, nothing is written to disk.
    pub fn no_session(self) -> Self {
        self.flag("--no-session")
    }

    // --- output / logging -------------------------------------------------

    /// `--no-color`.
    pub fn no_color(self) -> Self {
        self.flag("--no-color")
    }

    /// `-n/--no-context-files`.
    pub fn no_context_files(self) -> Self {
        self.flag("--no-context-files")
    }

    /// `--no-hooks`.
    pub fn no_hooks(self) -> Self {
        self.flag("--no-hooks")
    }

    /// `-v/--verbose`.
    pub fn verbose(self) -> Self {
        self.flag("--verbose")
    }

    /// `--log-file <PATH>`.
    pub fn log_file(self, path: impl AsRef<OsStr>) -> Self {
        self.value("--log-file", path.as_ref().to_os_string())
    }

    /// `--log-level <LEVEL>`.
    pub fn log_level(self, level: impl AsRef<OsStr>) -> Self {
        self.value("--log-level", level.as_ref().to_os_string())
    }

    /// `--status-socket <PATH>`: run-state signals for external observers.
    ///
    /// Single-valued: a later call replaces the earlier path, so a listener
    /// configured through [`SpawnOptions`](crate::SpawnOptions) overrides one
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

    /// `--worktree <NAME>`.
    pub fn worktree(mut self, name: impl AsRef<OsStr>) -> Self {
        self.has_worktree = true;
        self.value("--worktree", name.as_ref().to_os_string())
    }

    /// `--parallel` (timestamped worktree, implies `--wt-auto-merge`).
    pub fn parallel(mut self) -> Self {
        self.has_worktree = true;
        self.flag("--parallel")
    }

    /// `--wt-auto-merge`.
    pub fn wt_auto_merge(self) -> Self {
        self.flag("--wt-auto-merge")
    }

    /// `--wt-base-dir <PATH>`.
    pub fn wt_base_dir(self, path: impl AsRef<OsStr>) -> Self {
        self.value("--wt-base-dir", path.as_ref().to_os_string())
    }

    /// `--wt-force`.
    pub fn wt_force(mut self) -> Self {
        self.wt_force = true;
        self.flag("--wt-force")
    }

    // --- loop -------------------------------------------------------------

    /// `--loop-prompt <TEXT>`.
    pub fn loop_prompt(self, prompt: impl AsRef<OsStr>) -> Self {
        self.value("--loop-prompt", prompt.as_ref().to_os_string())
    }

    /// `--loop-plan <PATH>`.
    pub fn loop_plan(self, path: impl AsRef<OsStr>) -> Self {
        self.value("--loop-plan", path.as_ref().to_os_string())
    }

    /// `--loop-max <N>`.
    pub fn loop_max(self, iterations: u32) -> Self {
        self.value("--loop-max", iterations.to_string())
    }

    /// `--loop-run <CMD>`: validation command run after each iteration.
    pub fn loop_run(self, cmd: impl AsRef<OsStr>) -> Self {
        self.value("--loop-run", cmd.as_ref().to_os_string())
    }

    // --- secrets ----------------------------------------------------------

    /// Pass an API key through an environment variable instead of argv.
    ///
    /// This is the safe spelling: `--api-key` is visible to other users in
    /// `ps`/`htop`, while an environment variable is not.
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

    /// Working directory for the child process.
    pub fn cwd(mut self, dir: impl Into<PathBuf>) -> Self {
        self.cwd = Some(dir.into());
        self
    }

    /// Set one environment variable for the child.
    pub fn env(mut self, key: impl Into<OsString>, value: impl Into<OsString>) -> Self {
        self.envs.push((key.into(), value.into()));
        self
    }

    /// Start from an empty environment. Pairs with explicit [`Command::env`] calls.
    pub fn env_clear(mut self) -> Self {
        self.env_clear = true;
        self
    }

    /// `ZS_DATA_DIR` for the child: session files, tool outputs, logs.
    pub fn data_dir(self, dir: impl AsRef<OsStr>) -> Self {
        self.env("ZS_DATA_DIR", dir.as_ref().to_os_string())
    }

    /// `ZS_CONFIG_DIR` for the child.
    pub fn config_dir(self, dir: impl AsRef<OsStr>) -> Self {
        self.env("ZS_CONFIG_DIR", dir.as_ref().to_os_string())
    }

    /// `HOME` for the child.
    pub fn home(self, dir: impl AsRef<OsStr>) -> Self {
        self.env("HOME", dir.as_ref().to_os_string())
    }

    /// `ZS_PROMPTS_DIR` for the child.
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
        if self.mode.flag() == Some(flag) {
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
        if self.mode == Mode::Interactive {
            return Err(Error::InvalidArgs(
                "interactive mode needs a terminal; the SDK drives `--print` and `--loop` only"
                    .into(),
            ));
        }
        Ok(())
    }

    /// Check the command against `binary`: validity, minimum version, and
    /// every feature-gated flag.
    ///
    /// Unlike the per-spawn `--loop` check, this is the full preflight: it
    /// names the Cargo feature to rebuild with instead of letting clap reject
    /// the flag with an opaque error.
    pub fn check(&self, binary: &Binary) -> Result<()> {
        self.validate()?;
        self.check_capabilities(binary.capabilities()?)
    }

    /// [`Command::check`] against this command's binary.
    ///
    /// A binary retained by [`Command::new`] reuses its cached probe; a bare
    /// [`Command::from_program`] probes the executable each time.
    pub fn check_binary(&self) -> Result<()> {
        match &self.binary {
            Some(binary) => self.check(binary),
            None => self.check(&Binary::at(self.program())),
        }
    }

    /// Async form of [`Command::check`].
    #[cfg(feature = "async")]
    pub async fn check_async(&self, binary: &Binary) -> Result<()> {
        self.validate()?;
        let capabilities = binary.capabilities_async().await?;
        self.check_capabilities(capabilities)
    }

    /// Async form of [`Command::check_binary`].
    #[cfg(feature = "async")]
    pub async fn check_binary_async(&self) -> Result<()> {
        match &self.binary {
            Some(binary) => self.check_async(binary).await,
            None => self.check_async(&Binary::at(self.program())).await,
        }
    }

    /// [`Command::check`] against already-probed capabilities.
    pub fn check_capabilities(&self, capabilities: &Capabilities) -> Result<()> {
        self.validate()?;
        capabilities.ensure_min_version()?;
        for (flag, feature) in feature_flags() {
            if self.has_flag(flag) {
                capabilities.require(flag, feature)?;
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
        if self.mode == Mode::Interactive {
            // unreachable: validate() already rejected it
            return Err(Error::InvalidArgs(
                "interactive mode is not supported".into(),
            ));
        }
        let mut argv = Vec::with_capacity(self.args.len() + 3);
        argv.push(self.program.as_os_str().to_os_string());
        if let Some(flag) = self.mode.flag() {
            argv.push(OsString::from(flag));
        }
        self.extend_argv(&mut argv);
        Ok(argv)
    }

    /// Same as [`Command::argv`] with secret values replaced by `***`.
    pub fn redacted_argv(&self) -> Vec<String> {
        let mut argv = vec![self.program.display().to_string()];
        argv.extend(mode_flag_strings(self.mode));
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
    fn quoting_survives_spaces_and_quotes() {
        assert_eq!(quote("plain"), "plain");
        assert_eq!(quote("two words"), "'two words'");
        assert_eq!(quote("it's"), r"'it'\''s'");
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
            version: Some(crate::MIN_ZEROSTACK_VERSION.into()),
            ..Capabilities::default()
        };
        assert!(c.check_capabilities(&caps).is_ok());
    }
}
