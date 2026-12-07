//! One-shot headless runs: `zerostack -p <prompt>`.

use std::path::PathBuf;
use std::time::Duration;

use crate::binary::Preflight;
use crate::command::{Command, Mode};
use crate::error::{Error, Result};
use crate::instance::{Capture, Instance, Output, OutputObserver, SpawnOptions};
use crate::sessions::{SessionRecord, SessionStore};

/// Default wall-clock budget for a one-shot run.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(300);

/// Default wait for a session file after the process exits.
pub const DEFAULT_SESSION_TIMEOUT: Duration = Duration::from_secs(5);

/// What a finished `-p` run produced.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[non_exhaustive]
pub struct PrintOutput {
    /// The response text: stdout with trailing whitespace trimmed.
    ///
    /// With `-p` alone, stdout carries only the assistant's answer. Adding
    /// `--pure-stdout` mixes tool calls and results in, so the SDK never sets
    /// it on its own.
    pub text: String,
    /// Raw stdout.
    pub stdout: String,
    /// Raw stderr (reasoning deltas, warnings, first-run notices).
    pub stderr: String,
    /// Process exit code.
    pub code: Option<i32>,
    /// At least one stream hit the capture cap or the output drain timed out.
    pub truncated: bool,
}

impl PrintOutput {
    pub(crate) fn from_parts(status: crate::instance::ExitStatus, output: Output) -> Self {
        Self {
            text: output.stdout.trim_end().to_string(),
            stdout: output.stdout,
            stderr: output.stderr,
            code: status.code,
            truncated: output.truncated,
        }
    }
}

/// Per-run settings for [`Run`].
///
/// The default keeps the historical `Run::print` behaviour: a 300-second
/// budget, a 16 MiB capture cap, and no session name.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[non_exhaustive]
pub struct RunOptions {
    /// Wall-clock budget for the child.
    pub timeout: Duration,
    /// How long to wait for the session file after the child exits.
    pub session_timeout: Duration,
    /// Spawn settings (capture, status socket, observer, session name).
    pub spawn: SpawnOptions,
    /// Custom session store used for correlation and resume.
    ///
    /// `None` resolves the store from the command's child environment. The
    /// store is not serialized.
    #[serde(skip)]
    pub session_store: Option<SessionStore>,
}

impl Default for RunOptions {
    fn default() -> Self {
        Self {
            timeout: DEFAULT_TIMEOUT,
            session_timeout: DEFAULT_SESSION_TIMEOUT,
            spawn: SpawnOptions {
                max_output_bytes: 16 << 20,
                ..SpawnOptions::default()
            },
            session_store: None,
        }
    }
}

impl RunOptions {
    /// Default options.
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the wall-clock budget.
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Set how long to wait for the session file.
    pub fn session_timeout(mut self, timeout: Duration) -> Self {
        self.session_timeout = timeout;
        self
    }

    /// Set the per-stream capture cap.
    pub fn max_output_bytes(mut self, bytes: usize) -> Self {
        self.spawn.max_output_bytes = bytes;
        self
    }

    /// Set how long output readers may wait for EOF after exit.
    pub fn output_drain_timeout(mut self, timeout: Duration) -> Self {
        self.spawn.output_drain_timeout = timeout;
        self
    }

    /// Choose where output is captured.
    pub fn capture(mut self, capture: Capture) -> Self {
        self.spawn.capture = capture;
        self
    }

    /// Choose how much binary probing to run before spawning.
    ///
    /// [`Preflight::Off`] is available for forks and wrappers but is not
    /// recommended.
    pub fn preflight(mut self, preflight: Preflight) -> Self {
        self.spawn.preflight = preflight;
        self
    }

    /// Observe live output chunks.
    pub fn output_observer(mut self, observer: OutputObserver) -> Self {
        self.spawn.output_observer = Some(observer);
        self
    }

    /// Bind a status listener at `path`.
    pub fn status_socket(mut self, path: impl Into<PathBuf>) -> Self {
        self.spawn.status_socket = Some(path.into());
        self
    }

    /// Set the `--name` used for session correlation.
    pub fn session_name(mut self, name: impl Into<String>) -> Self {
        self.spawn.session_name = Some(name.into());
        self
    }

    /// Use a custom session store for correlation and resume.
    pub fn session_store(mut self, store: SessionStore) -> Self {
        self.session_store = Some(store);
        self
    }
}

/// A completed run plus the session file it produced, when one exists.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[non_exhaustive]
pub struct SessionOutput {
    /// The normal one-shot result.
    pub output: PrintOutput,
    /// The session record, when the run wrote one and it could be found.
    pub session: Option<SessionRecord>,
    /// The `--name` used to correlate the run with its session file.
    pub session_name: Option<String>,
}

/// Convenience entry points for single-prompt runs.
///
/// Helpers work on a clone of `command`: the caller's builder is left
/// untouched.
#[derive(serde::Serialize, serde::Deserialize)]
pub struct Run;

impl Run {
    /// Run `prompt` with `-p` and return the response.
    pub fn print(command: &Command, prompt: &str) -> Result<PrintOutput> {
        Self::print_with_timeout(command, prompt, DEFAULT_TIMEOUT)
    }

    /// [`Run::print`] with an explicit wall-clock budget.
    ///
    /// A run that overruns is killed and reported as [`Error::Timeout`].
    pub fn print_with_timeout(
        command: &Command,
        prompt: &str,
        timeout: Duration,
    ) -> Result<PrintOutput> {
        let options = RunOptions::default().timeout(timeout);
        Self::print_with_options(command, prompt, &options)
    }

    /// [`Run::print`] with full per-run options.
    pub fn print_with_options(
        command: &Command,
        prompt: &str,
        options: &RunOptions,
    ) -> Result<PrintOutput> {
        let (output, _, _) = Self::run_print(command, prompt, options, false, true)?;
        Ok(output)
    }

    /// Run `prompt` and return the response even when the child exits non-zero.
    ///
    /// A non-zero exit is reported through [`PrintOutput::code`] instead of
    /// [`Error::Exit`]. Spawn failures, timeouts, and I/O errors are still
    /// errors.
    pub fn print_allow_failure(command: &Command, prompt: &str) -> Result<PrintOutput> {
        Self::print_allow_failure_with_options(command, prompt, &RunOptions::default())
    }

    /// [`Run::print_allow_failure`] with full per-run options.
    pub fn print_allow_failure_with_options(
        command: &Command,
        prompt: &str,
        options: &RunOptions,
    ) -> Result<PrintOutput> {
        let (output, _, _) = Self::run_print(command, prompt, options, false, false)?;
        Ok(output)
    }

    /// Run `prompt` and return both the response and its session record.
    ///
    /// The run is automatically named (`run-<id>`) unless
    /// [`RunOptions::session_name`] is set, so the session file can be found
    /// reliably even when several runs happen concurrently. Reusing an
    /// existing name is safe: the wait ignores session ids that predate the
    /// spawn and returns only the new record. Concurrent calls that reuse the
    /// same explicit name are serialized by the SDK. A command that resumes
    /// (`--session`) or continues (`--continue`) an existing session is
    /// correlated by that session's id instead, and keeps its original name.
    pub fn print_session(command: &Command, prompt: &str) -> Result<SessionOutput> {
        Self::print_session_with_options(command, prompt, &RunOptions::default())
    }

    /// [`Run::print_session`] with full per-run options.
    pub fn print_session_with_options(
        command: &Command,
        prompt: &str,
        options: &RunOptions,
    ) -> Result<SessionOutput> {
        let (output, session, session_name) =
            Self::run_print(command, prompt, options, true, true)?;
        Ok(SessionOutput {
            output,
            session,
            session_name,
        })
    }

    /// [`Run::print_session`] that reports a non-zero exit in the output
    /// instead of returning [`Error::Exit`].
    ///
    /// This is the primitive checkpoint loops use: a failed attempt still has
    /// stdout, stderr, an exit code, and a session record to inspect or
    /// continue.
    pub fn print_session_allow_failure(command: &Command, prompt: &str) -> Result<SessionOutput> {
        Self::print_session_allow_failure_with_options(command, prompt, &RunOptions::default())
    }

    /// [`Run::print_session_allow_failure`] with full per-run options.
    pub fn print_session_allow_failure_with_options(
        command: &Command,
        prompt: &str,
        options: &RunOptions,
    ) -> Result<SessionOutput> {
        let (output, session, session_name) =
            Self::run_print(command, prompt, options, true, false)?;
        Ok(SessionOutput {
            output,
            session,
            session_name,
        })
    }

    /// Continue a loaded session and return both the response and its updated
    /// record.
    ///
    /// Equivalent to setting `--session <id>` on a clone of `command` and
    /// calling [`Run::print_session_with_options`].
    pub fn print_session_continuing(
        command: &Command,
        session: &SessionRecord,
        prompt: &str,
    ) -> Result<SessionOutput> {
        Self::print_session_continuing_with_options(
            command,
            session,
            prompt,
            &RunOptions::default(),
        )
    }

    /// [`Run::print_session_continuing`] with full per-run options.
    pub fn print_session_continuing_with_options(
        command: &Command,
        session: &SessionRecord,
        prompt: &str,
        options: &RunOptions,
    ) -> Result<SessionOutput> {
        let command = command.clone().resume_session(session);
        let mut options = options.clone();
        // The resumed record keeps its own name; a `--name` here would only
        // confuse wrappers that honour it while `--session` is set.
        options.spawn.session_name = None;
        Self::print_session_with_options(&command, prompt, &options)
    }

    /// Run an already-built command, without appending a prompt.
    ///
    /// This is the escape hatch for modes and flags that [`Run::print`] does
    /// not model. The command is used as-is; the SDK only spawns, waits, and
    /// captures output. A non-zero exit is returned as [`Error::Exit`]; use
    /// [`Run::execute_allow_failure`] to inspect it as data.
    pub fn execute(command: &Command, options: &RunOptions) -> Result<PrintOutput> {
        Self::execute_inner(command, options, true)
    }

    /// [`Run::execute`] that reports a non-zero exit in the output.
    pub fn execute_allow_failure(command: &Command, options: &RunOptions) -> Result<PrintOutput> {
        Self::execute_inner(command, options, false)
    }

    fn execute_inner(
        command: &Command,
        options: &RunOptions,
        fail_on_exit: bool,
    ) -> Result<PrintOutput> {
        let mut instance = Instance::spawn(command, options.spawn.clone())?;
        let (status, output) = instance.wait_output(Some(options.timeout))?;
        if fail_on_exit && !status.success {
            return Err(Error::Exit {
                code: status.code,
                stderr_tail: tail(&output.stderr),
            });
        }
        Ok(PrintOutput::from_parts(status, output))
    }

    /// Run a shell command through zerostack's `!<cmd>` path.
    ///
    /// Needs no provider, model or API key: the output is the command's
    /// stdout, which makes it the cheap way to check that the SDK can drive a
    /// binary at all.
    pub fn shell(command: &Command, shell_command: &str) -> Result<PrintOutput> {
        Self::print(command, &format!("!{shell_command}"))
    }

    /// [`Run::shell`] with full per-run options.
    pub fn shell_with_options(
        command: &Command,
        shell_command: &str,
        options: &RunOptions,
    ) -> Result<PrintOutput> {
        Self::print_with_options(command, &format!("!{shell_command}"), options)
    }

    /// Run `--print-config` and return the resolved configuration text.
    pub fn config(command: &Command) -> Result<PrintOutput> {
        Self::config_with_options(command, &RunOptions::default())
    }

    /// [`Run::config`] with full per-run options.
    pub fn config_with_options(command: &Command, options: &RunOptions) -> Result<PrintOutput> {
        let command = command.clone().mode(Mode::PrintConfig);
        let mut instance = Instance::spawn(&command, options.spawn.clone())?;
        let (status, output) = instance.wait_output(Some(options.timeout))?;
        if !status.success {
            return Err(Error::Exit {
                code: status.code,
                stderr_tail: tail(&output.stderr),
            });
        }
        Ok(PrintOutput::from_parts(status, output))
    }

    fn run_print(
        command: &Command,
        prompt: &str,
        options: &RunOptions,
        want_session: bool,
        fail_on_exit: bool,
    ) -> Result<(PrintOutput, Option<SessionRecord>, Option<String>)> {
        let command = command.clone().print().message(prompt);
        let mut spawn = options.spawn.clone();

        let store = options
            .session_store
            .clone()
            .unwrap_or_else(|| SessionStore::for_command(&command));
        let session_enabled = want_session && !command.has_flag("--no-session");
        let resuming = command.has_flag("--session");
        let continuing = !resuming && command.has_flag("--continue");

        // Resolve the session the child will resume *before* it starts, so the
        // new run can be matched by id even when it is unnamed (zerostack keeps
        // the original name when resuming).
        let resume_id = if !session_enabled {
            None
        } else if resuming {
            command
                .session_value()
                .and_then(|prefix| prefix.to_str())
                .and_then(|prefix| store.resolve(prefix).ok().flatten())
                .map(|session| session.id)
        } else if continuing {
            store.newest_session_id().ok().flatten()
        } else {
            None
        };
        // `--continue` with no session to continue is an ordinary new run.
        let resumes_existing = session_enabled && (resuming || (continuing && resume_id.is_some()));

        let explicit_name = spawn
            .session_name
            .clone()
            .filter(|name| !name.is_empty())
            .or_else(|| {
                command
                    .name_value()
                    .filter(|name| !name.is_empty())
                    .map(|name| name.to_string_lossy().into_owned())
            });
        let has_explicit_name = explicit_name.is_some();
        let session_name = if want_session {
            if resumes_existing {
                // A resumed session keeps its own name; an auto-generated one
                // would be ignored by zerostack and could clobber it in tests
                // or wrappers that do honour `--name`.
                explicit_name
            } else {
                Some(
                    explicit_name
                        .unwrap_or_else(|| format!("run-{}", spawn.id.clone().unwrap_or_default())),
                )
            }
        } else {
            explicit_name
        };
        spawn.session_name = session_name.clone();

        // Serialize runs that reuse the same explicit name. The lock must be
        // held from before the pre-spawn snapshot through the final lookup.
        let _name_lock = if session_enabled && !resumes_existing && has_explicit_name {
            match session_name.as_deref() {
                Some(name) => Some(crate::session_lock::SessionNameLock::acquire(
                    store.dir(),
                    name,
                )?),
                None => None,
            }
        } else {
            None
        };

        // A reused --name must not return a session left by an earlier run.
        let known_ids: Vec<String> = match (&session_name, session_enabled, resumes_existing) {
            (Some(name), true, false) => store
                .find_all_by_name(name)?
                .into_iter()
                .map(|session| session.id)
                .collect(),
            _ => Vec::new(),
        };

        let mut instance = Instance::spawn(&command, spawn)?;
        let (status, output) = instance.wait_output(Some(options.timeout))?;
        if fail_on_exit && !status.success {
            return Err(Error::Exit {
                code: status.code,
                stderr_tail: tail(&output.stderr),
            });
        }

        let session = if !session_enabled {
            None
        } else if let Some(id) = &resume_id {
            store.wait_for_id(id, options.session_timeout)?
        } else if let Some(name) = &session_name {
            store.wait_for_name_excluding(name, &known_ids, options.session_timeout)?
        } else {
            None
        };
        // For a resumed run the correlation key is the session id, not the
        // (possibly absent) `--name`; report the record's own name.
        let session_name = if resumes_existing {
            match &session {
                Some(session) if !session.name.is_empty() => Some(session.name.clone()),
                _ => session_name,
            }
        } else {
            session_name
        };
        Ok((
            PrintOutput::from_parts(status, output),
            session,
            session_name,
        ))
    }
}

pub(crate) fn tail(s: &str) -> String {
    const MAX: usize = 2000;
    let trimmed = s.trim_end();
    if trimmed.len() <= MAX {
        return trimmed.to_string();
    }
    let mut start = trimmed.len() - MAX;
    while !trimmed.is_char_boundary(start) {
        start += 1;
    }
    trimmed[start..].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_is_stdout_without_trailing_newline() {
        let out = PrintOutput::from_parts(
            crate::instance::ExitStatus {
                code: Some(0),
                success: true,
                signal: None,
            },
            Output {
                stdout: "answer\n\n".into(),
                stderr: "noise\n".into(),
                truncated: false,
            },
        );
        assert_eq!(out.text, "answer");
        assert_eq!(out.stdout, "answer\n\n");
        assert_eq!(out.stderr, "noise\n");
    }

    #[test]
    fn tail_keeps_the_end_on_char_boundaries() {
        let s = "à".repeat(3000);
        let t = tail(&s);
        assert!(t.len() <= 2000);
        assert!(t.chars().all(|c| c == 'à'));
    }

    #[test]
    fn tail_leaves_short_text_alone_except_for_trailing_whitespace() {
        assert_eq!(tail("short"), "short");
        assert_eq!(tail("  padded  \n"), "  padded");
        assert_eq!(tail(""), "");
    }

    #[test]
    fn tail_only_truncates_past_the_limit() {
        let at_limit = "a".repeat(2000);
        assert_eq!(tail(&at_limit), at_limit);
        assert_eq!(tail(&format!("{at_limit}\n")), at_limit);

        let over = "a".repeat(2001);
        let tailed = tail(&over);
        assert_eq!(tailed.len(), 2000);
        assert_eq!(tailed, "a".repeat(2000));
    }

    #[test]
    fn from_parts_preserves_truncation() {
        let output = PrintOutput::from_parts(
            crate::instance::ExitStatus {
                code: Some(3),
                success: false,
                signal: None,
            },
            Output {
                stdout: "abcdef".into(),
                stderr: "err".into(),
                truncated: true,
            },
        );
        assert_eq!(output.code, Some(3));
        assert!(output.truncated);
        assert_eq!(output.text, "abcdef");
    }

    #[test]
    fn default_run_options_keep_the_old_caps() {
        let options = RunOptions::default();
        assert_eq!(options.timeout, DEFAULT_TIMEOUT);
        assert_eq!(options.spawn.max_output_bytes, 16 << 20);
    }
}
