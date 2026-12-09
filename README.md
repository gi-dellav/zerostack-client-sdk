# zerostack-client-sdk

Rust SDK for driving [`zerostack`](https://github.com/gi-dellav/zerostack) CLI processes: typed
command builders, spawn + supervision, live stdout/stderr streaming, status-socket state, and
read-only parsing of the session files they leave behind. Sync by default; native Tokio with the
`async` feature.

## Quick start

```rust,no_run
use zerostack_client_sdk::{Command, PermissionMode};

# fn main() -> zerostack_client_sdk::error::Result<()> {
let cmd = Command::new(false)?
    .permission(PermissionMode::ReadOnly)
    .name("sdk-run");

let out = cmd.run("summarise this repository")?;
println!("{}", out.text);

let session = cmd.session_store().find_by_name("sdk-run")?;
println!("{session:?}");
# Ok(())
# }
```

## Layers

| Layer | Types | Purpose |
| --- | --- | --- |
| Discovery | `Binary`, `Capabilities`, `Preflight` | `ZS_BIN`/`PATH` lookup, version gate, `--help` probing, install |
| Command line | `Command`, `Mode`, `PermissionMode` | every flag as a builder method, plus raw escape hatches |
| Supervision | `Instance`, `SpawnOptions`, `Capture`, `StdinMode`, `OutputEvent` | spawn, streaming, piped stdin, tee/file capture, process-group shutdown |
| One-shot | `Run`, `RunOptions`, `PrintOutput`, `SessionOutput` | timeouts, response text, exit code, optional session record |
| Agents | `Agent`, `AgentCheckpoints`, `Loop` | named agents, durable checkpoints, resume, save→run→check retries |
| Conversations | `Conversation` | multi-turn `-p` runs resumed by session id |
| Many | `Fleet`, `FleetOptions` | bounded fan-out, merged events, `wait_all`, `kill_all` |
| Artifacts | `SessionStore`, `SessionSource`, `SessionRecord` | forward-compatible session JSON parsing |

Enable async with `features = ["async"]`; the async types mirror the sync ones
(`AsyncInstance`, `AsyncRun`, `AsyncAgent`, `AsyncLoop`, `AsyncFleet`, ...) and need a Tokio runtime
with I/O and time drivers (`#[tokio::main]` or `enable_all()`).

## Compatibility

Requires **zerostack >= 1.8.0** (tested against 1.8.7). Spawning probes the binary and preflights
every feature-gated flag in the command, failing before spawn with a rebuild hint rather than an
opaque clap error. Flags newer than the minimum (`--no-system-prompt`, zerostack 1.8.7+) are
version-gated the same way. Tune with `Preflight::{Full, VersionOnly, Off}` on `SpawnOptions`/`RunOptions`/
`FleetOptions`, or call `Command::check` manually. `Command::new(true)` runs the upstream installer
when nothing is found; `Command::new(false)`/`Command::discover()` return `Error::BinaryNotFound`.

Unix-only features (status sockets, process-group shutdown, the installer) return
`Error::Unsupported` elsewhere. Status-socket paths are length-checked (~100 bytes max).

## Examples

`examples/` follows one fictional release assistant ("Shipshape") across the supervision layers.
Each writes under `target/zerostack-examples/`, resolves `ZS_BIN` then `zerostack` on `PATH`, and
needs a configured provider.

```sh
cargo run --example agent          # checkpoints, resume, per-turn usage
cargo run --example conversation   # multi-turn session resumed by name
cargo run --example fleet          # fan-out, merged events, eviction
cargo run --example instance       # live streaming, early termination
cargo run --example loop           # retry until a Rust check passes
cargo run --example status         # status-signal state transitions
cargo run --features async --example async_workflow
```

## Caveats

* `-p`/`--loop` are headless: every permission prompt is denied. Pick a `PermissionMode`.
* `-p` stdout is a human format, not a machine contract. For structured tool calls use
  `Run::print_session` or `SessionStore`.
* Child stdin is `/dev/null` by default; use `Command::inherit_stdin` to opt in.
* Live output events require `Capture::Piped` (the default); `Capture::Files` writes 0600 files and
  never overwrites.
* Instance ids and session ids are validated as single filename components.
* Interactive TUI and ACP are not supported; `Command::validate` rejects them.
* Dispose of instances explicitly (`Fleet::kill_all`) — a `SIGKILL` on the SDK bypasses `Drop`.

## Development

```sh
cargo test                      # hermetic sync suite
cargo test --features async
cargo clippy --all-targets --features async -- -D warnings
```

Tests needing a real binary print `skipping:` and pass when none is installed; point `ZS_BIN` at a
build to run them.

## License

MIT. See [LICENSE](LICENSE).
