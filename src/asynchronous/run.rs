//! One-shot async headless runs: `zerostack -p <prompt>`.

use std::time::Duration;

use super::{AsyncInstance, AsyncSessionStore};
use crate::command::{Command, Mode};
use crate::error::{Error, Result};
use crate::run::{DEFAULT_TIMEOUT, PrintOutput, tail};
use crate::run::{RunOptions, SessionOutput};
use crate::sessions::SessionRecord;

/// Async convenience entry points for single-prompt runs.
///
/// Helpers work on a clone of `command`: the caller's builder is left
/// untouched.
#[derive(serde::Serialize, serde::Deserialize)]
pub struct AsyncRun;

impl AsyncRun {
    /// Run `prompt` with `-p` and return the response.
    pub async fn print(command: &Command, prompt: &str) -> Result<PrintOutput> {
        Self::print_with_timeout(command, prompt, DEFAULT_TIMEOUT).await
    }

    /// [`AsyncRun::print`] with an explicit wall-clock budget.
    pub async fn print_with_timeout(
        command: &Command,
        prompt: &str,
        timeout: Duration,
    ) -> Result<PrintOutput> {
        let options = RunOptions::default().timeout(timeout);
        Self::print_with_options(command, prompt, &options).await
    }

    /// [`AsyncRun::print`] with full per-run options.
    pub async fn print_with_options(
        command: &Command,
        prompt: &str,
        options: &RunOptions,
    ) -> Result<PrintOutput> {
        let (output, _, _) = Self::run_print(command, prompt, options, false, true).await?;
        Ok(output)
    }

    /// Run `prompt` and return the response even when the child exits non-zero.
    ///
    /// A non-zero exit is reported through [`PrintOutput::code`] instead of
    /// [`Error::Exit`].
    pub async fn print_allow_failure(command: &Command, prompt: &str) -> Result<PrintOutput> {
        Self::print_allow_failure_with_options(command, prompt, &RunOptions::default()).await
    }

    /// [`AsyncRun::print_allow_failure`] with full per-run options.
    pub async fn print_allow_failure_with_options(
        command: &Command,
        prompt: &str,
        options: &RunOptions,
    ) -> Result<PrintOutput> {
        let (output, _, _) = Self::run_print(command, prompt, options, false, false).await?;
        Ok(output)
    }

    /// Run `prompt` and return both the response and its session record.
    ///
    /// Concurrent calls that reuse the same explicit session name are
    /// serialized so each caller finds its own record.
    pub async fn print_session(command: &Command, prompt: &str) -> Result<SessionOutput> {
        Self::print_session_with_options(command, prompt, &RunOptions::default()).await
    }

    /// [`AsyncRun::print_session`] with full per-run options.
    pub async fn print_session_with_options(
        command: &Command,
        prompt: &str,
        options: &RunOptions,
    ) -> Result<SessionOutput> {
        let (output, session, session_name) =
            Self::run_print(command, prompt, options, true, true).await?;
        Ok(SessionOutput {
            output,
            session,
            session_name,
        })
    }

    /// [`AsyncRun::print_session`] that reports a non-zero exit in the output
    /// instead of returning [`Error::Exit`].
    pub async fn print_session_allow_failure(
        command: &Command,
        prompt: &str,
    ) -> Result<SessionOutput> {
        Self::print_session_allow_failure_with_options(command, prompt, &RunOptions::default())
            .await
    }

    /// [`AsyncRun::print_session_allow_failure`] with full per-run options.
    pub async fn print_session_allow_failure_with_options(
        command: &Command,
        prompt: &str,
        options: &RunOptions,
    ) -> Result<SessionOutput> {
        let (output, session, session_name) =
            Self::run_print(command, prompt, options, true, false).await?;
        Ok(SessionOutput {
            output,
            session,
            session_name,
        })
    }

    /// Continue a loaded session and return both the response and its updated
    /// record.
    pub async fn print_session_continuing(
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
        .await
    }

    /// [`AsyncRun::print_session_continuing`] with full per-run options.
    pub async fn print_session_continuing_with_options(
        command: &Command,
        session: &SessionRecord,
        prompt: &str,
        options: &RunOptions,
    ) -> Result<SessionOutput> {
        let command = command.clone().resume_session(session);
        let mut options = options.clone();
        options.spawn.session_name = None;
        Self::print_session_with_options(&command, prompt, &options).await
    }

    /// Run an already-built command, without appending a prompt.
    ///
    /// The command is used as-is; the SDK only spawns, waits, and captures
    /// output. A non-zero exit is returned as [`Error::Exit`]; use
    /// [`AsyncRun::execute_allow_failure`] to inspect it as data.
    pub async fn execute(command: &Command, options: &RunOptions) -> Result<PrintOutput> {
        Self::execute_inner(command, options, true).await
    }

    /// [`AsyncRun::execute`] that reports a non-zero exit in the output.
    pub async fn execute_allow_failure(
        command: &Command,
        options: &RunOptions,
    ) -> Result<PrintOutput> {
        Self::execute_inner(command, options, false).await
    }

    async fn execute_inner(
        command: &Command,
        options: &RunOptions,
        fail_on_exit: bool,
    ) -> Result<PrintOutput> {
        let mut instance = AsyncInstance::spawn(command, options.spawn.clone()).await?;
        let (status, output) = instance.wait_output(Some(options.timeout)).await?;
        if fail_on_exit && !status.success {
            return Err(Error::Exit {
                code: status.code,
                stderr_tail: tail(&output.stderr),
            });
        }
        Ok(PrintOutput::from_parts(status, output))
    }

    /// Run a shell command through zerostack's `!<cmd>` path.
    pub async fn shell(command: &Command, shell_command: &str) -> Result<PrintOutput> {
        Self::print(command, &format!("!{shell_command}")).await
    }

    /// [`AsyncRun::shell`] with full per-run options.
    pub async fn shell_with_options(
        command: &Command,
        shell_command: &str,
        options: &RunOptions,
    ) -> Result<PrintOutput> {
        Self::print_with_options(command, &format!("!{shell_command}"), options).await
    }

    /// Run `--print-config` and return the resolved configuration text.
    pub async fn config(command: &Command) -> Result<PrintOutput> {
        Self::config_with_options(command, &RunOptions::default()).await
    }

    /// [`AsyncRun::config`] with full per-run options.
    pub async fn config_with_options(
        command: &Command,
        options: &RunOptions,
    ) -> Result<PrintOutput> {
        let command = command.clone().mode(Mode::PrintConfig);
        let mut instance = AsyncInstance::spawn(&command, options.spawn.clone()).await?;
        let (status, output) = instance.wait_output(Some(options.timeout)).await?;
        if !status.success {
            return Err(Error::Exit {
                code: status.code,
                stderr_tail: tail(&output.stderr),
            });
        }
        Ok(PrintOutput::from_parts(status, output))
    }

    async fn run_print(
        command: &Command,
        prompt: &str,
        options: &RunOptions,
        want_session: bool,
        fail_on_exit: bool,
    ) -> Result<(PrintOutput, Option<SessionRecord>, Option<String>)> {
        let command = command.clone().print().message(prompt);
        let mut spawn = options.spawn.clone();

        let store = match &options.session_store {
            Some(store) => AsyncSessionStore::from_store(store.clone()),
            None => AsyncSessionStore::for_command(&command),
        };
        let session_enabled = want_session && !command.has_flag("--no-session");
        let resuming = command.has_flag("--session");
        let continuing = !resuming && command.has_flag("--continue");

        let resume_id = if !session_enabled {
            None
        } else if resuming {
            match command.session_value().and_then(|prefix| prefix.to_str()) {
                Some(prefix) => store
                    .resolve(prefix)
                    .await
                    .ok()
                    .flatten()
                    .map(|session| session.id),
                None => None,
            }
        } else if continuing {
            store.newest_session_id().await.ok().flatten()
        } else {
            None
        };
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

        let _name_lock = if session_enabled && !resumes_existing && has_explicit_name {
            match session_name.as_deref() {
                Some(name) => {
                    let dir = store.dir().to_path_buf();
                    let name = name.to_string();
                    let lock = tokio::task::spawn_blocking(move || {
                        crate::session_lock::SessionNameLock::acquire(&dir, &name)
                    })
                    .await
                    .map_err(|e| Error::Protocol(format!("session lock task failed: {e}")))??;
                    Some(lock)
                }
                None => None,
            }
        } else {
            None
        };

        let known_ids: Vec<String> = match (&session_name, session_enabled, resumes_existing) {
            (Some(name), true, false) => store
                .find_all_by_name(name)
                .await?
                .into_iter()
                .map(|session| session.id)
                .collect(),
            _ => Vec::new(),
        };

        let mut instance = AsyncInstance::spawn(&command, spawn).await?;
        let (status, output) = instance.wait_output(Some(options.timeout)).await?;
        if fail_on_exit && !status.success {
            return Err(Error::Exit {
                code: status.code,
                stderr_tail: tail(&output.stderr),
            });
        }

        let session = if !session_enabled {
            None
        } else if let Some(id) = &resume_id {
            store.wait_for_id(id, options.session_timeout).await?
        } else if let Some(name) = &session_name {
            store
                .wait_for_name_excluding(name, &known_ids, options.session_timeout)
                .await?
        } else {
            None
        };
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
