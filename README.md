# zerostack-client-sdk

Rust SDK for managing [`zerostack`](https://github.com/gi-dellav/zerostack) instances (CLI processes):
build typed command lines, spawn and supervise runs, watch their run state, read the session
files they leave behind. The default API is synchronous; an optional native-Tokio async API is
available with the `async` feature.

## What it does

| Layer | Types | What you get |
| --- | --- | --- |
| Discovery | `Binary`, `Capabilities`, `Preflight` | `ZS_BIN`/`PATH` lookup, injectable capabilities, `--help` probing, and configurable `Command::check` preflight so feature-gated flags fail with a rebuild hint instead of an opaque clap error |
| Command line | `Command`, `Mode`, `PermissionMode`, `ArgView` | every CLI flag as a builder method, raw-argument escape hatches, custom modes/permissions, provider-env API-key auth, redacted renderings, invalid combinations rejected before a process starts |
| Supervision | `Instance`, `InstanceId`, `SpawnOptions`, `Capture`, `StdinMode`, `SpawnHook`, `Output`, `OutputEvent` | spawn, live stdout/stderr streaming, piped stdin, tee capture, per-spawn env and hooks, process-group `SIGTERM`→`SIGKILL` shutdown, pipe/file capture, `--status-socket` state, exit signal and duration, bounded output drains |
| One-shot | `Run`, `RunOptions`, `PrintOutput`, `SessionOutput` | configurable timeouts/capture, response text, exit code, and an optional session record; `Run::shell` needs no provider; `Run::config` reads resolved config |
| Agents | `Agent`, `AgentCheckpoint`, `AgentCheckpoints`, `Loop` | named agents, per-turn usage deltas, durable JSON checkpoints, resume/history, and save→run→check retry loops with a Rust check closure |
| Conversations | `Conversation` | multi-turn `-p` runs resumed by session id, with the updated session and cost/token totals each turn |
| Many | `Fleet`, `FleetOptions`, `InstanceSnapshot` | spawn N instances, merged status events, per-instance output and session lookup, `max_parallel`, `wait_all`, `kill_all`, `remove`/`remove_finished` eviction |
| Artifacts | `SessionStore`, `SessionSource`, `SessionRecord`, `ToolRecord` | read-only, forward-compatible parsing of `<data-dir>/sessions/*.json`, including typed tool calls/results and token/cost metadata, with pluggable sources |

Run state (`start` / `stop` / `blocked:permission` / `state:working` / `git-conflict`) follows
zerostack's documented status-signal protocol; see `docs/STATUS_SIGNALS.md` in the zerostack repo.

## Compatibility

This SDK requires **zerostack >= 1.8.0** (`MIN_ZEROSTACK_VERSION`); it is tested against 1.8.5.
`Instance::spawn` probes the binary, rejects older versions, and preflights every feature-gated flag
in the command with a rebuild hint. Probes are cached when the command retains a `Binary`
(`Command::new(..)`, `Command::discover`, or `Command::from_binary`); `Command::from_program`
re-probes on each spawn. `Command::check` performs the same preflight manually.

`Command::new(true)` calls `Binary::discover_or_install()`: if no installed binary is found, it runs
the upstream install script. `Command::new(false)` only discovers and returns
`Error::BinaryNotFound` when nothing is installed, matching `Command::discover()`; use either when
installation must not happen implicitly.

Preflight can be tuned with `Preflight::{Full, VersionOnly, Off}` on `SpawnOptions`,
`RunOptions`, or `FleetOptions`. `Binary::with_min_version` and
`Binary::without_version_check` override the version gate, and
`Binary::from_capabilities` injects a cached probe. Turning preflight off is supported but not
recommended: unsupported flags then fail after spawn instead of before it.

| SDK | zerostack |
| --- | --- |
| 1.0.x | >= 1.8.0, tested with 1.8.5 |

## Platform support

The crate builds on every platform `std` supports. Status sockets, process-group shutdown, and the
upstream installer require Unix; on other targets they return `Error::Unsupported` at runtime.
`Binary::install` relies on the upstream installer, which supports Linux and macOS; BSD and Windows
users should install `zerostack` themselves and use `Binary::discover` or `Binary::at`.

Unix socket paths are limited to roughly 100 bytes (104 on macOS/BSD, 108 on Linux). The SDK
checks status-socket paths before binding and returns `Error::InvalidArgs` with a shorter-path
hint instead of an opaque OS error. `FleetOptions::status_dir` defaults to `/tmp` for this reason.

## Installing zerostack

If zerostack is not installed, the SDK can run the upstream install script for you:

```rust,no_run
# fn main() -> zerostack_client_sdk::error::Result<()> {
use zerostack_client_sdk::Binary;

let binary = Binary::install()?;
println!("installed at {}", binary.path().display());
# Ok(())
# }
```

This downloads the latest GitHub release with `curl` and runs the official script with `bash`, so it
needs network access and those programs. It executes code fetched from the network; only call it
when you trust the zerostack release channel. The default destination is `$HOME/.local/bin/zerostack`;
the returned `Binary` points at it even when that directory is not on `PATH`. Use
`Binary::install_to(dir)` for a custom directory. With the `async` feature,
`Binary::install_async()` and `Binary::install_to_async(dir)` are available. The installer supports
Linux and macOS.

## Example

```rust,no_run
use zerostack_client_sdk::{Command, PermissionMode};

# fn main() -> zerostack_client_sdk::error::Result<()> {
let cmd = Command::new(false)?
    .permission(PermissionMode::ReadOnly)
    .name("sdk-run");

let out = cmd.run("summarise this repository")?;
println!("{}", out.text);

let sessions = cmd.session_store();
let session = sessions.find_by_name("sdk-run")?;
println!("{session:?}");
# Ok(())
# }
```

## Examples

The `examples/` directory follows one fictional release assistant ("Shipshape") across the
different supervision layers. Every example writes its sandbox under
`target/zerostack-examples/`, resolves `ZS_BIN` and then `zerostack` on `PATH`, and needs a
configured provider.

| Example | Workflow |
| --- | --- |
| `agent` | checkpointed review, session continuation, per-turn usage and checkpoint history |
| `conversation` | multi-turn support session resumed later by name |
| `fleet` | bounded fan-out, merged status events, per-instance output, eviction |
| `instance` | live output streaming, early termination, process accounting |
| `loop` | retry until a Rust check passes, adaptive prompts, backoff |
| `status` | live status-signal state tracking and the documented transition replay |
| `async_workflow` | concurrent async agents and a two-turn async conversation |

```sh
cargo run --example agent
cargo run --example conversation
cargo run --example fleet
cargo run --example instance
cargo run --example loop
cargo run --example status
cargo run --features async --example async_workflow
```

## Async API

Enable the optional feature for a native-Tokio supervision layer:

```toml
zerostack-client-sdk = { version = "1.0", features = ["async"] }
```

```rust,no_run
use zerostack_client_sdk::asynchronous::AsyncFleet;
use zerostack_client_sdk::{Command, PermissionMode};

# async fn example() -> zerostack_client_sdk::error::Result<()> {
let cmd = Command::discover()?
    .permission(PermissionMode::ReadOnly)
    .name("sdk-async");

let out = cmd.run_async("summarise this repository").await?;
println!("{}", out.text);

let mut fleet = AsyncFleet::new(Default::default());
let id = fleet.spawn(&cmd).await?;
fleet.wait_all(Some(std::time::Duration::from_secs(300))).await?;
println!("{:?}", fleet.output(&id).await);
# Ok(())
# }
```

The async types mirror the sync ones: `AsyncInstance`, `AsyncStatusListener`,
`AsyncSessionStore`, `AsyncRun`, `AsyncConversation`, `AsyncFleet`, `AsyncAgent`,
and `AsyncLoop`. They use `tokio::process`, `tokio::net`, `tokio::fs`, and Tokio
tasks rather than blocking threads. `AsyncAgent`/`AsyncLoop` use the same
checkpoint format and move checkpoint JSON I/O to Tokio's blocking pool;
`AsyncLoop::with_command` supports raw commands.
The runtime must have I/O and time drivers enabled (`#[tokio::main]` enables them; explicit
builders should use `enable_all()`). `Binary::version_async`/`capabilities_async` and
`Command::check_async`/`check_binary_async` provide async probing and preflight.

Async output and status subscriptions use bounded Tokio channels with the same lossy
backpressure behaviour as the sync API. The optional `OutputObserver` callback is synchronous
and runs on a Tokio worker task, so keep it non-blocking. Dropping a running `AsyncInstance`
or `AsyncFleet` is best-effort: it signals the process group, but an async `Drop` cannot wait
for every descendant to exit.

## Flexible commands and preflight

Raw escape hatches cover flags and modes added by newer zerostack releases:

```rust,no_run
# use zerostack_client_sdk::command::Command;
# use zerostack_client_sdk::error::Result;
# fn main() -> Result<()> {
let command = Command::from_program("/usr/bin/zerostack")
    .custom_mode("acp")
    .custom_permission("--my-permission")
    .raw_flag("--future-flag")
    .raw_value("setting", "value")
    .raw_secret_value("token", "secret")
    .require_feature("--future-flag", "future");
# let _ = command;
# Ok(())
# }
```

`raw_value` renders `--setting=value`, so the flag/value link participates in `has_flag` and
redaction. `remove_flag` removes typed or raw arguments. `custom_mode` bypasses the built-in
interactive-mode rejection, and `custom_permission` replaces any earlier typed permission flag.
`require_feature` adds a raw flag to preflight so a missing binary feature produces the usual
rebuild hint.

Preflight defaults to `Full`. `SpawnOptions::preflight(Preflight::VersionOnly)` checks only the
minimum version, and `Preflight::Off` skips probing entirely. `Off` is intentionally available but
not recommended.

## Process I/O

`SpawnOptions` can connect stdin, tee output to files, override the child environment per spawn, and
run a hook immediately before the process starts:

```rust,no_run
# use zerostack_client_sdk::command::Command;
# use zerostack_client_sdk::instance::{Instance, SpawnHook, SpawnOptions, StdinMode};
# fn main() -> zerostack_client_sdk::error::Result<()> {
# let command = Command::from_program("/usr/bin/zerostack");
let hook = SpawnHook::new(|command| {
    command.env("RUST_BACKTRACE", "1");
});
let mut instance = Instance::spawn(
    &command,
    SpawnOptions::default()
        .stdin(StdinMode::Piped)
        .tee_to("/tmp/zerostack-captures")
        .env("MY_VAR", "value")
        .spawn_hook(hook),
)?;
instance.write_stdin(b"hello\n")?;
instance.close_stdin();
# let _ = instance;
# Ok(())
# }
```

`Capture::Tee { dir }` keeps live output events and the in-memory cap while also writing
`<id>.stdout` and `<id>.stderr` with the same permissions as `Capture::Files`. On Unix the hook can
install a `pre_exec` closure; changing stdout/stderr in a hook can break capture.
`Run::execute` runs a fully prepared command without appending a prompt.

## Custom stores and reusable options

`SessionSource` backs `SessionStore` with a database, remote store, or test fixture.
`CheckpointStore` does the same for `Agent` checkpoints. Both have filesystem implementations
already (`SessionStore` and `AgentCheckpoints`), so this is only needed when the default JSON files
are not the right backend.

`Command` is the reusable base command, and `RunOptions` carries reusable run defaults, including a
custom session store. Both are cheap to clone, so an application that wants a single configuration
object can hold them together:

```rust,no_run
# use std::sync::Arc;
# use zerostack_client_sdk::agent::{Agent, CheckpointStore};
# use zerostack_client_sdk::command::Command;
# use zerostack_client_sdk::run::RunOptions;
# use zerostack_client_sdk::sessions::{SessionSource, SessionStore};
# fn example(
#     source: Arc<dyn SessionSource>,
#     checkpoints: Arc<dyn CheckpointStore>,
# ) -> zerostack_client_sdk::error::Result<()> {
let store = SessionStore::with_source("/var/lib/my-app", source);
let command = Command::from_binary(&zerostack_client_sdk::Binary::at("/usr/bin/zerostack"))
    .data_dir("/var/lib/my-app");
let options = RunOptions::default().session_store(store.clone());

let output = command.run_with_options("summarise the diff", &options)?;
let agent = Agent::new(&command)
    .with_name("reviewer")
    .with_options(options)
    .with_checkpoint_store(checkpoints);
# let _ = (output, agent, store);
# Ok(())
# }
```

For a single configured object, define an application-level struct holding `Command` and
`RunOptions` and add the few methods your application needs. The SDK intentionally keeps those
pieces separate so `Run`, `Agent`, `Conversation`, and `Fleet` remain independently usable.

## Agents, checkpoints and loops

`Agent` adds identity and durable state on top of a `Command`. Every attempt is
written under `<data-dir>/agent-checkpoints/<agent>/` (0600 files), and each
checkpoint stores the correlated session id, attempt number, exit code, text and
per-turn token/cost usage. Checkpoints need session persistence, so a command
with `--no-session` is rejected unless you call `without_checkpoints()`.

```rust,no_run
# fn main() -> zerostack_client_sdk::error::Result<()> {
use zerostack_client_sdk::agent::Agent;
use zerostack_client_sdk::r#loop::{Loop, LoopOptions};
use zerostack_client_sdk::PermissionMode;

let command = zerostack_client_sdk::Command::new(false)?
    .permission(PermissionMode::AcceptAll)
    .data_dir("/tmp/zs-data");

let agent = Agent::new(&command).with_name("reviewer");

// One shot, checkpointed.
let first = agent.run("review the diff")?;
println!("{} ({:?})", first.text, first.usage);

// Continue a session loaded from disk.
let session = agent.latest_session()?.expect("session");
let second = agent.run_continuing(&session, "fix the findings")?;
println!("{}", second.text);

// Save -> run -> check loop. Failed attempts are data, not errors;
// exit_code() is 0 only when the check passes.
let outcome = Loop::new(agent, |attempt| {
    attempt
        .output
        .as_ref()
        .is_some_and(|output| output.success() && output.text.contains("clean"))
})
.with_options(LoopOptions::default().max_attempts(3))
.run("make the check pass")?;
std::process::exit(outcome.exit_code());
# }
```

`Run::print_session_allow_failure` returns stdout/stderr/exit code even when the
child exits non-zero, which is what the loop uses to inspect failed attempts.
`agent.history()`, `agent.resume_latest(prompt)`, and `Loop::resume_latest()`
continue after a crash. `SessionStore::latest`/`load_matching`,
`Run::print_session_continuing`, and `Conversation::from_session`/`resume_latest`
do the corresponding session work outside an agent.

A loop can also drive a raw command without constructing an `Agent` first:

```rust,no_run
# fn main() -> zerostack_client_sdk::error::Result<()> {
# use zerostack_client_sdk::r#loop::Loop;
# let command = zerostack_client_sdk::Command::from_program("/usr/bin/zerostack");
let outcome = Loop::with_command(&command, |attempt| {
    attempt.output.as_ref().is_some_and(|output| output.success())
})
.with_name("my-loop")
.run("make the check pass")?;
# let _ = outcome;
# Ok(())
# }
```

`Agent` is `Clone` and serde-serializable. Its serialized form includes the
command, name, run options and checkpoint settings, but not the child
environment (the same redaction `Command` already applies), and secret argument
values are redacted too. Re-supply credentials after deserializing. `Copy` is
not possible because the command and name own data.

Loops can adapt between attempts. `Loop::try_new` accepts a fallible check,
`with_prompt_fn` derives the next prompt from the previous attempt,
`on_attempt_start`/`on_attempt_end` install hooks, and `with_backoff` replaces the fixed retry
delay. `AsyncLoop::new_async` accepts an async check and the same prompt/hook/backoff methods.

```rust,no_run
# fn main() -> zerostack_client_sdk::error::Result<()> {
# use zerostack_client_sdk::agent::Agent;
# use zerostack_client_sdk::r#loop::Loop;
# let command = zerostack_client_sdk::Command::from_program("/usr/bin/zerostack");
let outcome = Loop::try_new(
    Agent::new(&command),
    |attempt| Ok(attempt.exit_code() == Some(0)),
)
.with_prompt_fn(|attempt| {
    attempt
        .output
        .as_ref()
        .map(|output| format!("previous attempt said: {}", output.text))
})
.on_attempt_start(|attempt| eprintln!("attempt {attempt}"))
.with_backoff(|attempt| std::time::Duration::from_millis(100 * u64::from(attempt)))
.run("make the check pass")?;
# let _ = outcome;
# Ok(())
# }
```

For "no validation" loops, `Loop::without_check(agent)` and
`Loop::with_command_without_check(&command)` are shorthands: an attempt passes
only when the child exits 0, so I/O, process, timeout and non-zero-exit failures
are still retried and reported. `Agent::run_loop_without_check` wraps the same
behaviour.

`Agent` and `Loop` also run through a `Fleet`:

* `Agent::run_in_fleet(&mut fleet, prompt)` or `Fleet::run_agent(&agent, prompt)`.
* `Fleet::spawn_agent` + `Fleet::wait_agent` if you want to keep the fleet
  snapshot and collect the result separately.
* `Loop::run_in_fleet` / `resume_in_fleet` spawn each attempt through the fleet
  and remove it after collecting output; checkpointing stays in the loop.
* Async: `AsyncAgent::run_in_fleet`, `AsyncFleet::run_agent`, and
  `AsyncLoop::run_in_fleet`.

## Sessions and conversations

`Run::print_session` assigns a unique `--name` and returns the matching
`SessionRecord`, so a run's response and its structured transcript, tokens and
cost arrive together. When a caller reuses a `--name`, the SDK waits for a
session id that did not exist before the spawn, so an older session with the
same name is never returned. A run that resumes (`--session`) or continues
(`--continue`) an existing session is matched by that session's id instead and
keeps its original name. `Fleet::session`/`wait_for_session` do the same for
managed instances. `Conversation::new`/`with_name` return `Result` and reject
commands carrying `--no-session`; `Conversation` uses those sessions to keep
history across separate headless runs, and each turn is still a separate
process.

Live output is available through `SpawnOptions::output_observer` (from the first
byte) or `Instance::subscribe_output` (from subscription onward). State changes
can be awaited with `Instance::wait_for_state`, `StatusListener::wait_for_state`,
or `Fleet::next_event`; `Capture::Files` does not produce live output events
because the child writes the files directly.

API keys can stay out of argv: `Command::api_key_for_provider("openrouter", key)`
uses zerostack's documented provider environment variables, while
`Command::api_key_env(var, key)` handles custom providers.

## Interaction modes

* **`-p/--print` (supported).** One prompt, response on stdout, exit. This is what `Run` drives.
  stdout carries *only* the answer unless you pass `--pure-stdout`, which mixes in tool calls and
  results in a human format — the SDK never sets it.
* **`--loop` (supported).** Headless iterations; needs a binary built with `--features loop`
  (checked automatically before spawning).
* **ACP (`--acp`) and the interactive TUI (not supported).** ACP is a separate JSON-RPC surface;
  the TUI needs a terminal and is deliberately rejected (`Command::validate`).

## Caveats worth knowing

* Headless runs have nobody to ask: `-p`/`--loop` deny every permission prompt. Pick a
  `PermissionMode` explicitly.
* `-p` stdout is a human format, not a stable machine contract. `PrintOutput::text` is
  "stdout, trimmed"; for structured tool calls use `Run::print_session` or `SessionStore`.
* Child stdin is `/dev/null` by default: zerostack asks first-run questions on stdin, and a
  headless driver must not block on them. Use `Command::inherit_stdin` only when you want them.
* `Run::print_session` and `Fleet` correlate sessions through `--name`; a run started with
  `--no-session` has no session to return. Custom `ZS_DATA_DIR` values are read from the
  command's child environment, falling back to `SessionStore::discover`.
* Live output events require `Capture::Piped` (the default); file capture is designed for runs
  whose output should never grow the SDK's heap.
* `Capture::Files` creates new capture files with mode 0600 on Unix (and new directories with
  mode 0700). It never overwrites an existing `<id>.stdout`/`<id>.stderr`; a collision is an
  `Error::Io`.
* Concurrent `Run::print_session`/`AsyncRun::print_session` calls that use the same explicit
  `--name` are serialized by the SDK so each caller finds its own session. On Unix the lock is
  cross-process; other writers are not coordinated. Distinct names remain the fastest option.
* A running status listener must not stall: zerostack's sender blocks on `connect`/`write`.
  `StatusListener::bind` creates missing parent directories as 0700 and restricts the socket
  itself to the owner, but never chmods an existing directory (which could be shared `/tmp`).
  It only replaces a stale socket; a regular file, symlink, or live socket is refused.
* Session files are zerostack's internal format. The SDK parses them defensively, never writes
  them, and keeps unknown fields in `SessionRecord::extra`. A file caught mid-write is retried by
  `wait_for_id`; if it never becomes readable before the timeout, the wait returns `None`.
* `InstanceId` and session ids deserialized from JSON are validated as single filename components,
  and malformed serialized `Command` indices are rejected instead of panicking later.
* On Unix, an instance owns its process group: `terminate`/`kill` signal the whole group, and
  reaping the direct child also kills surviving descendants. A descendant that daemonizes into a
  new session/process group can escape; output reads are bounded by
  `SpawnOptions::output_drain_timeout` and return partial output with `truncated = true`.
* Parent processes cannot be trusted to clean up: killing the SDK with `SIGKILL` bypasses `Drop`.
  Use `Fleet::kill_all` if you need a hard guarantee, then `Fleet::remove_finished` to release
  captured buffers in a long-lived fleet.
* Command values are rendered as `--flag=value`, so values starting with `-` are passed verbatim.
* `Preflight::Off` and `Binary::without_version_check` give up the before-spawn compatibility
  guarantee; use them only for forks, wrappers, or known binaries.
* A `SpawnHook` runs after the SDK has configured argv, environment, and stdio. Changing
  stdout/stderr or stdin there can break capture and stdin piping.
* `Capture::Tee` writes full streams to disk but still applies `max_output_bytes` to the in-memory
  copy, exactly like `Capture::Piped`.
* Custom `SessionSource` and `CheckpointStore` values are not serialized with `RunOptions` or
  `Agent`; re-supply them after deserializing.
* Skipped/corrupt session files and other non-fatal warnings are emitted through the `log`
  crate; install a logger to see them.

## Tests

```sh
cargo test                      # hermetic sync suite: stub binaries + temp dirs
cargo test --features async     # sync + async suites
cargo clippy --all-targets --features async -- -D warnings
```

Tests that need a real `zerostack` binary (capability probing, a provider-free `!cmd` run, and
session-file correlation) print a `skipping:` line and pass when none is installed. Point
`ZS_BIN` at a build to run them. Session parsing also has property-based tests and a deterministic
mutation fuzz smoke test (backed by `proptest`).

## License

MIT. See [LICENSE](LICENSE).
