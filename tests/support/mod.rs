//! Shared helpers for the integration tests: stub binaries and temp dirs.
#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use tempfile::TempDir;
use zerostack_client_sdk::Binary;

/// Serialises "write an executable" against "fork a child".
///
/// A writable file descriptor alive in the parent at `fork` time makes the
/// child's `exec` fail with `ETXTBSY` ("Text file busy"), so tests that write
/// stub scripts and tests that spawn must not overlap.
static WRITE_LOCK: Mutex<()> = Mutex::new(());

/// Build non-exhaustive [`FleetOptions`](zerostack_client_sdk::fleet::FleetOptions).
pub fn fleet_options(
    configure: impl FnOnce(&mut zerostack_client_sdk::fleet::FleetOptions),
) -> zerostack_client_sdk::fleet::FleetOptions {
    let mut options = zerostack_client_sdk::fleet::FleetOptions::default();
    configure(&mut options);
    options
}

/// Build non-exhaustive [`SpawnOptions`](zerostack_client_sdk::instance::SpawnOptions).
pub fn spawn_options(
    configure: impl FnOnce(&mut zerostack_client_sdk::instance::SpawnOptions),
) -> zerostack_client_sdk::instance::SpawnOptions {
    let mut options = zerostack_client_sdk::instance::SpawnOptions::default();
    configure(&mut options);
    options
}

/// A short scratch directory that deletes itself.
///
/// Unix socket paths are limited to roughly 100 bytes, and macOS temp dirs are
/// long (`/var/folders/...`), so prefer `/tmp` with a tiny prefix.
pub fn temp_dir() -> TempDir {
    #[cfg(unix)]
    if Path::new("/tmp").is_dir() {
        // macOS makes `/tmp` a symlink to `/private/tmp`; a child's `getcwd`
        // reports the resolved path, so create the directory at the real one
        // to keep paths comparable.
        let base = std::fs::canonicalize("/tmp").unwrap_or_else(|_| PathBuf::from("/tmp"));
        if let Ok(dir) = tempfile::Builder::new().prefix("zs-").tempdir_in(base) {
            return dir;
        }
    }
    tempfile::Builder::new()
        .prefix("zs-")
        .tempdir()
        .expect("create temp dir")
}

/// Write an executable shell script and wrap it as a [`Binary`].
///
/// The bytes are written by a *child* process: a writable descriptor open in
/// the test process at `fork` time would make every concurrent `exec` of that
/// file fail with `ETXTBSY`, so the parent never holds one.
pub fn stub(dir: &Path, name: &str, body: &str) -> Binary {
    let _guard = WRITE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let path = dir.join(name);
    let mut child = std::process::Command::new("/bin/sh")
        .arg("-c")
        .arg(r#"cat > "$1" && chmod 755 "$1""#)
        .arg("sh")
        .arg(&path)
        .stdin(std::process::Stdio::piped())
        .spawn()
        .expect("start stub writer");
    {
        use std::io::Write;
        let mut stdin = child.stdin.take().expect("stdin");
        stdin
            .write_all(format!("#!/bin/sh\n{body}\n").as_bytes())
            .expect("write stub");
    }
    let status = child.wait().expect("stub writer finishes");
    assert!(
        status.success(),
        "stub writer failed for {}",
        path.display()
    );
    Binary::at(path)
}

/// Version reported by stubs that need to pass the SDK's minimum check.
pub const STUB_VERSION: &str = "1.8.0+stub";

/// Feature flags advertised by the default versioned stub.
const STUB_FLAGS: &[&str] = &[
    "--print",
    "--status-socket",
    "--loop",
    "--loop-prompt",
    "--loop-plan",
    "--loop-max",
    "--loop-run",
    "--worktree",
    "--parallel",
    "--wt-auto-merge",
    "--wt-base-dir",
    "--wt-force",
    "--custom-mcp",
    "--custom-mcp-http",
    "--advisor",
    "--advisor-model",
    "--advisor-max-uses",
    "--advisor-human-handoff",
    "--advisor-kilobytes-limit",
    "--no-hooks",
    "--hooks-test",
    "--hooks-test-input",
];

/// A stub that passes preflight and behaves like a real `-p` run otherwise.
pub fn stub_with_version(dir: &Path, name: &str, body: &str) -> Binary {
    stub_with_help_version(dir, name, &help_text(STUB_FLAGS), body, STUB_VERSION)
}

/// A stub that answers `--help` / `--version` with `help` and behaves like a
/// real `-p` run otherwise (`body`).
pub fn stub_with_help(dir: &Path, name: &str, help: &str, body: &str) -> Binary {
    stub_with_help_version(dir, name, help, body, STUB_VERSION)
}

/// [`stub_with_help`] with an explicit reported version.
pub fn stub_with_help_version(
    dir: &Path,
    name: &str,
    help: &str,
    body: &str,
    version: &str,
) -> Binary {
    let script = format!(
        r#"case "$1" in
  --help) cat <<'HELP_EOF'
{help}
HELP_EOF
    ;;
  --version|-) echo "zerostack {version}" ;;
  *) {body} ;;
esac"#
    );
    stub(dir, name, &script)
}

/// The real `zerostack`, when one is installed.
pub fn real_binary() -> Option<Binary> {
    let binary = Binary::discover().ok()?;
    binary.capabilities().ok()?;
    Some(binary)
}

/// A stub that writes one uniquely identified session per process.
///
/// It sleeps briefly before writing so concurrent runs overlap.
pub const CONCURRENT_SESSION_STUB: &str = r#"name=""
prompt=""
for arg in "$@"; do
  case "$arg" in
    --name=*) name="${arg#--name=}";;
    -*) ;;
    *) prompt="$arg";;
  esac
done
sleep 0.2
id="sess-$$"
mkdir -p "$ZS_DATA_DIR/sessions"
printf '{"id":"%s","name":"%s","messages":[{"role":"assistant","content":"%s"}]}' "$id" "$name" "$prompt" > "$ZS_DATA_DIR/sessions/$id.json"
echo "done""#;

/// A `zerostack` command for a stub, isolated from the user's real data dir.
pub fn isolated_env(
    dir: &Path,
) -> impl Fn(zerostack_client_sdk::Command) -> zerostack_client_sdk::Command {
    let data = dir.join("data");
    let config = dir.join("config");
    let home = dir.join("home");
    move |cmd| cmd.data_dir(&data).config_dir(&config).home(&home)
}

/// Write a file, creating parents.
pub fn write(path: impl AsRef<Path>, content: &str) {
    let path = path.as_ref();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("create parent");
    }
    std::fs::write(path, content).expect("write file");
}

/// Path that is guaranteed not to exist yet.
pub fn unused_path(dir: &Path, name: &str) -> PathBuf {
    dir.join(name)
}

/// A minimal `--help` payload that only advertises the given long flags.
pub fn help_text(flags: &[&str]) -> String {
    let mut help = String::from(
        "Minimal coding agent\n\nUsage: zerostack [OPTIONS] [MESSAGE]...\n\nOptions:\n",
    );
    for flag in flags {
        help.push_str(&format!("      {flag}\n          stub flag\n"));
    }
    help
}
