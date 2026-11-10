//! End-to-end check that the typed builder reaches the child process intact.

mod support;

use std::time::Duration;

use zerostack_client_sdk::{Capture, Command, Error, Instance, Mode, PermissionMode, SpawnOptions};

const ECHO_STUB: &str = r#"echo "cwd=$PWD"
for arg in "$@"; do echo "arg=$arg"; done
echo "data=${ZS_DATA_DIR:-unset}"
echo "home=${HOME:-unset}"
echo "key=${OPENROUTER_API_KEY:-unset}"
if read -r line; then echo "stdin=$line"; else echo "stdin=eof"; fi"#;

fn run(cmd: Command) -> String {
    let mut instance = Instance::spawn(
        &cmd,
        SpawnOptions {
            capture: Capture::Piped,
            ..SpawnOptions::default()
        },
    )
    .expect("spawn stub");
    let (status, output) = instance
        .wait_output(Some(Duration::from_secs(10)))
        .expect("stub finishes");
    assert!(status.success, "stub failed: {output:?}");
    output.stdout
}

#[test]
fn arguments_environment_and_cwd_reach_the_child() {
    let dir = support::temp_dir();
    let work = dir.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let data = dir.path().join("data");
    let home = dir.path().join("home");

    let binary = support::stub_with_version(dir.path(), "zerostack-echo", ECHO_STUB);
    let cmd = Command::new(&binary)
        .print()
        .message("hello world")
        .tools(["read", "write"])
        .permission(PermissionMode::ReadOnly)
        .data_dir(&data)
        .home(&home)
        .cwd(&work);

    let stdout = run(cmd);
    assert!(
        stdout.contains(&format!("cwd={}", work.display())),
        "{stdout}"
    );
    assert!(stdout.contains("arg=--print"), "{stdout}");
    assert!(stdout.contains("arg=hello world"), "{stdout}");
    assert!(stdout.contains("arg=--tools=read,write"), "{stdout}");
    assert!(stdout.contains("arg=--read-only"), "{stdout}");
    assert!(
        stdout.contains(&format!("data={}", data.display())),
        "{stdout}"
    );
    assert!(
        stdout.contains(&format!("home={}", home.display())),
        "{stdout}"
    );
    // stdin is /dev/null by default: zerostack's first-run questions must not
    // block a headless driver.
    assert!(stdout.contains("stdin=eof"), "{stdout}");
}

#[test]
fn interactive_mode_never_spawns() {
    let dir = support::temp_dir();
    let binary = support::stub_with_version(dir.path(), "zerostack-exit", "exit 0");
    let cmd = Command::new(&binary);
    assert_eq!(cmd.mode_flag(), Mode::Interactive);
    let err = Instance::spawn(&cmd, SpawnOptions::default()).unwrap_err();
    assert!(matches!(err, zerostack_client_sdk::Error::InvalidArgs(_)));
}

#[test]
fn a_secret_api_key_is_never_logged() {
    let dir = support::temp_dir();
    let binary = support::stub_with_version(dir.path(), "zerostack-echo", ECHO_STUB);
    let cmd = Command::new(&binary)
        .print()
        .api_key("sk-or-v1-SECRET")
        .model("m");
    let logged = format!("{cmd} {cmd:?}");
    assert!(!logged.contains("SECRET"), "{logged}");
    // The child still receives the real value.
    let stdout = run(cmd);
    assert!(stdout.contains("arg=--api-key=sk-or-v1-SECRET"), "{stdout}");
}

#[test]
fn integration_flags_reach_the_child() {
    let dir = support::temp_dir();
    let binary = support::stub_with_version(dir.path(), "zerostack-echo", ECHO_STUB);
    let cmd = Command::new(&binary)
        .print()
        .custom_mcp("fetch", "npx -y server")
        .custom_mcp_http("docs", "https://example.com/mcp")
        .disable_lazygit()
        .advisor()
        .advisor_model("reviewer")
        .advisor_max_uses(2)
        .advisor_human_handoff(false)
        .advisor_kilobytes_limit(64)
        .hooks_test("bash")
        .hooks_test_input(r#"{"command":"ls"}"#);

    let stdout = run(cmd);
    for expected in [
        "arg=--custom-mcp=fetch=npx -y server",
        "arg=--custom-mcp-http=docs=https://example.com/mcp",
        "arg=--disable-lazygit",
        "arg=--advisor",
        "arg=--advisor-model=reviewer",
        "arg=--advisor-max-uses=2",
        "arg=--advisor-human-handoff=false",
        "arg=--advisor-kilobytes-limit=64",
        "arg=--hooks-test=bash",
        r#"arg=--hooks-test-input={"command":"ls"}"#,
    ] {
        assert!(stdout.contains(expected), "missing {expected:?}:\n{stdout}");
    }
}

#[test]
fn permission_modes_are_single_select() {
    let dir = support::temp_dir();
    let binary = support::stub_with_version(dir.path(), "zerostack-echo", ECHO_STUB);
    let cmd = Command::new(&binary)
        .print()
        .permission(PermissionMode::ReadOnly)
        .permission(PermissionMode::AcceptAll);

    let argv = cmd.redacted_argv();
    assert!(argv.contains(&"--accept-all".to_string()), "{argv:?}");
    assert!(!argv.contains(&"--read-only".to_string()), "{argv:?}");
}

#[test]
fn api_keys_can_stay_out_of_argv() {
    let dir = support::temp_dir();
    let binary = support::stub_with_version(dir.path(), "zerostack-echo", ECHO_STUB);
    let cmd = Command::new(&binary)
        .print()
        .api_key_for_provider("openrouter", "sk-or-v1-SECRET");

    let logged = format!("{cmd} {cmd:?}");
    assert!(!logged.contains("SECRET"), "{logged}");
    assert!(!cmd.redacted_argv().iter().any(|arg| arg.contains("SECRET")));

    let stdout = run(cmd);
    assert!(stdout.contains("key=sk-or-v1-SECRET"), "{stdout}");
}

#[test]
fn preflight_names_missing_features() {
    let dir = support::temp_dir();
    let full = support::stub_with_help(
        dir.path(),
        "zerostack-full",
        &support::help_text(&["--print", "--custom-mcp"]),
        "exit 0",
    );
    let missing = support::stub_with_help(
        dir.path(),
        "zerostack-missing",
        &support::help_text(&["--print"]),
        "exit 0",
    );

    let cmd = Command::new(&full).print().custom_mcp("fetch", "server");
    cmd.check(&full).unwrap();

    let err = cmd.check(&missing).unwrap_err();
    assert!(matches!(err, Error::Unsupported { .. }), "{err}");
    assert!(err.to_string().contains("--features mcp"), "{err}");
}

#[test]
fn old_zerostack_versions_are_rejected() {
    let dir = support::temp_dir();
    let help = support::help_text(&["--print"]);
    let binary =
        support::stub_with_help_version(dir.path(), "zerostack-old", &help, "exit 0", "1.7.9");
    let cmd = Command::new(&binary).print();

    let err = cmd.check(&binary).unwrap_err();
    assert!(matches!(err, Error::Unsupported { .. }), "{err}");
    assert!(err.to_string().contains("1.8.0"), "{err}");
}

#[test]
fn warnings_flag_no_op_combinations() {
    let dir = support::temp_dir();
    let binary = support::stub_with_version(dir.path(), "zerostack-echo", ECHO_STUB);

    let cmd = Command::new(&binary).print().sandbox_network(true);
    assert_eq!(cmd.warnings().len(), 1);

    let cmd = Command::new(&binary)
        .print()
        .sandbox(true)
        .sandbox_network(true);
    assert!(cmd.warnings().is_empty(), "{:?}", cmd.warnings());
}
