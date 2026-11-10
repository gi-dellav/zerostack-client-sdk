# zerostack-client-sdk

Rust SDK for managing [`zerostack`](https://github.com/gi-dellav/zerostack) instances (CLI processes):
build typed command lines, spawn and supervise runs, watch their run state, read the session
files they leave behind.

## What it does

| Layer | Types | What you get |
| --- | --- | --- |
| Discovery | `Binary`, `Capabilities` | `ZS_BIN`/`PATH` lookup, `--help` probing, and `Command::check` preflight so feature-gated flags fail with a rebuild hint instead of an opaque clap error |
| Command line | `Command`, `Mode`, `PermissionMode` | every CLI flag as a builder method, provider-env API-key auth, redacted renderings, invalid combinations rejected before a process starts |
| Supervision | `Instance`, `InstanceId`, `SpawnOptions`, `Capture`, `Output`, `OutputEvent` | spawn, live stdout/stderr streaming, `SIGTERM`→`SIGKILL` shutdown, pipe/file capture, `--status-socket` state, exit signal and duration, no leaked children on drop |
| One-shot | `Run`, `RunOptions`, `PrintOutput`, `SessionOutput` | configurable timeouts/capture, response text, exit code, and an optional session record; `Run::shell` needs no provider; `Run::config` reads resolved config |
| Conversations | `Conversation` | multi-turn `-p` runs resumed by session id, with the updated session and cost/token totals each turn |
| Many | `Fleet`, `FleetOptions`, `InstanceSnapshot` | spawn N instances, merged status events, per-instance output and session lookup, `max_parallel`, `wait_all`, `kill_all` |
| Artifacts | `SessionStore`, `SessionRecord`, `ToolRecord` | read-only, forward-compatible parsing of `<data-dir>/sessions/*.json`, including typed tool calls/results and token/cost metadata |

Run state (`start` / `stop` / `blocked:permission` / `state:working` / `git-conflict`) follows
zerostack's documented status-signal protocol; see `docs/STATUS_SIGNALS.md` in the zerostack repo.

## Example

```rust,no_run
use zerostack_client_sdk::{Binary, Command, PermissionMode, Run, SessionStore};

# fn main() -> zerostack_client_sdk::Result<()> {
let binary = Binary::discover()?;
let cmd = Command::new(&binary)
    .permission(PermissionMode::ReadOnly)
    .name("sdk-run");

let out = Run::print(&cmd, "summarise this repository")?;
println!("{}", out.text);

let sessions = SessionStore::discover();
let session = sessions.find_by_name("sdk-run")?;
println!("{session:?}");
# Ok(())
# }
```

## Sessions and conversations

`Run::print_session` assigns a unique `--name` and returns the matching
`SessionRecord`, so a run's response and its structured transcript, tokens and
cost arrive together. `Fleet::session`/`wait_for_session` do the same for
managed instances. `Conversation` uses those sessions to keep history across
separate headless runs; each turn is still a separate process.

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
* A running status listener must not stall: zerostack's sender blocks on `connect`/`write`.
  `StatusListener::bind` creates missing parent directories as 0700 and restricts the socket
  itself to the owner, but never chmods an existing directory (which could be shared `/tmp`).
* Session files are zerostack's internal format. The SDK parses them defensively, never writes
  them, and keeps unknown fields in `SessionRecord::extra`.
* Parent processes cannot be trusted to clean up: killing the SDK with `SIGKILL` bypasses `Drop`.
  Use `Fleet::kill_all` if you need a hard guarantee.

## Tests

```sh
cargo test          # hermetic: stub binaries + temp dirs, no network, no API key
cargo clippy --all-targets -- -D warnings
```

Tests that need a real `zerostack` binary (capability probing, a provider-free `!cmd` run, and
session-file correlation) print a `skipping:` line and pass when none is installed. Point
`ZS_BIN` at a build to run them.
