//! End-to-end check that the typed builder reaches the child process intact.

mod support;

use std::time::Duration;

use zerostack_client_sdk::Command;
use zerostack_client_sdk::PermissionMode;
use zerostack_client_sdk::command::Mode;
use zerostack_client_sdk::error::Error;
use zerostack_client_sdk::instance::{Capture, Instance, SpawnOptions};

const ECHO_STUB: &str = r#"echo "cwd=$PWD"
for arg in "$@"; do echo "arg=$arg"; done
echo "data=${ZS_DATA_DIR:-unset}"
echo "home=${HOME:-unset}"
echo "key=${OPENROUTER_API_KEY:-unset}"
if read -r line; then echo "stdin=$line"; else echo "stdin=eof"; fi"#;

fn run(cmd: Command) -> String {
    let mut instance = Instance::spawn(
        &cmd,
        support::spawn_options(|opts| opts.capture = Capture::Piped),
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
    let cmd = Command::from_binary(&binary)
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
    let cmd = Command::from_binary(&binary);
    assert_eq!(cmd.mode_flag(), Mode::Interactive);
    let err = Instance::spawn(&cmd, SpawnOptions::default()).unwrap_err();
    assert!(matches!(
        err,
        zerostack_client_sdk::error::Error::InvalidArgs(_)
    ));
}

#[test]
fn a_secret_api_key_is_never_logged() {
    let dir = support::temp_dir();
    let binary = support::stub_with_version(dir.path(), "zerostack-echo", ECHO_STUB);
    let cmd = Command::from_binary(&binary)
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
    let cmd = Command::from_binary(&binary)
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
    let cmd = Command::from_binary(&binary)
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
    let cmd = Command::from_binary(&binary)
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

    let cmd = Command::from_binary(&full)
        .print()
        .custom_mcp("fetch", "server");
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
    let cmd = Command::from_binary(&binary).print();

    let err = cmd.check(&binary).unwrap_err();
    assert!(matches!(err, Error::Unsupported { .. }), "{err}");
    assert!(err.to_string().contains("1.8.0"), "{err}");
}

#[test]
fn warnings_flag_no_op_combinations() {
    let dir = support::temp_dir();
    let binary = support::stub_with_version(dir.path(), "zerostack-echo", ECHO_STUB);

    let cmd = Command::from_binary(&binary).print().sandbox_network(true);
    assert_eq!(cmd.warnings().len(), 1);

    let cmd = Command::from_binary(&binary)
        .print()
        .sandbox(true)
        .sandbox_network(true);
    assert!(cmd.warnings().is_empty(), "{:?}", cmd.warnings());

    let cmd = Command::from_binary(&binary).print().wt_auto_merge();
    assert_eq!(cmd.warnings().len(), 1, "{:?}", cmd.warnings());

    let cmd = Command::from_binary(&binary)
        .print()
        .parallel()
        .wt_auto_merge();
    assert!(cmd.warnings().is_empty(), "{:?}", cmd.warnings());
}

#[test]
fn raw_and_secret_arguments_render_and_redact() {
    let cmd = Command::from_program("/usr/bin/zerostack")
        .print()
        .arg("--raw-flag")
        .secret_arg("hunter2");

    let argv = cmd.argv().unwrap();
    assert!(argv.iter().any(|arg| arg == "--raw-flag"), "{argv:?}");
    assert!(argv.iter().any(|arg| arg == "hunter2"), "{argv:?}");

    let redacted = cmd.redacted_argv();
    assert!(redacted.contains(&"--raw-flag".to_string()), "{redacted:?}");
    assert!(redacted.contains(&"***".to_string()), "{redacted:?}");
    assert!(!redacted.iter().any(|arg| arg.contains("hunter2")));
    assert!(!cmd.redacted_command_line().contains("hunter2"));
}

#[test]
fn model_prompt_and_sandbox_options_render_in_argv() {
    let cmd = Command::from_program("/usr/bin/zerostack")
        .print()
        .quick_model("fast")
        .max_tokens(1024)
        .max_agent_turns(7)
        .temperature(0.25)
        .prompt_mode("custom")
        .prompts_dir("/prompts-a")
        .prompts_dir("/prompts-b")
        .sandbox(true)
        .sandbox_backend("bwrap")
        .sandbox_network(false)
        .sandbox_expose("/data")
        .sandbox_required()
        .shell("/bin/bash")
        .edit_system("hashedit");

    let argv = cmd.redacted_argv();
    for expected in [
        "--quick-model=fast",
        "--max-tokens=1024",
        "--max-agent-turns=7",
        "--temperature=0.25",
        "--load-prompt=custom",
        "--prompts-dir=/prompts-a",
        "--prompts-dir=/prompts-b",
        "--sandbox",
        "--sandbox-backend=bwrap",
        "--sandbox-network=false",
        "--sandbox-expose=/data",
        "--sandbox-required",
        "--shell=/bin/bash",
        "--edit-system=hashedit",
    ] {
        assert!(
            argv.contains(&expected.to_string()),
            "missing {expected}: {argv:?}"
        );
    }
}

#[test]
fn worktree_loop_and_logging_flags_render_in_argv() {
    let cmd = Command::from_program("/usr/bin/zerostack")
        .print()
        .worktree("wt")
        .parallel()
        .wt_auto_merge()
        .wt_base_dir("/base")
        .wt_force()
        .loop_prompt("iterate")
        .loop_plan("/plan.md")
        .loop_max(3)
        .loop_run("cargo test")
        .no_color()
        .no_context_files()
        .no_hooks()
        .verbose()
        .log_file("/var/log/zs.log")
        .log_level("debug")
        .resume();

    let argv = cmd.redacted_argv();
    for expected in [
        "--worktree=wt",
        "--parallel",
        "--wt-auto-merge",
        "--wt-base-dir=/base",
        "--wt-force",
        "--loop-prompt=iterate",
        "--loop-plan=/plan.md",
        "--loop-max=3",
        "--loop-run=cargo test",
        "--no-color",
        "--no-context-files",
        "--no-hooks",
        "--verbose",
        "--log-file=/var/log/zs.log",
        "--log-level=debug",
        "--resume",
    ] {
        assert!(
            argv.contains(&expected.to_string()),
            "missing {expected}: {argv:?}"
        );
    }
}

#[test]
fn status_socket_is_single_valued_and_loop_mode_is_rendered() {
    let cmd = Command::from_program("/usr/bin/zerostack")
        .loop_mode()
        .status_socket("/tmp/first.sock")
        .status_socket("/tmp/second.sock");

    assert_eq!(cmd.mode_flag(), Mode::Loop);
    assert_eq!(
        cmd.status_socket_value(),
        Some(std::ffi::OsStr::new("/tmp/second.sock"))
    );
    let argv = cmd.redacted_argv();
    assert_eq!(
        argv.iter()
            .filter(|arg| arg.starts_with("--status-socket="))
            .count(),
        1,
        "{argv:?}"
    );
    assert!(argv.contains(&"--status-socket=/tmp/second.sock".to_string()));
    assert!(argv.contains(&"--loop".to_string()), "{argv:?}");
}

#[test]
fn print_config_and_pure_stdout_render_in_argv() {
    let cmd = Command::from_program("/usr/bin/zerostack")
        .print_config()
        .pure_stdout();

    assert_eq!(cmd.mode_flag(), Mode::PrintConfig);
    let argv = cmd.redacted_argv();
    assert!(argv.contains(&"--print-config".to_string()), "{argv:?}");
    assert!(argv.contains(&"--pure-stdout".to_string()), "{argv:?}");
}

#[test]
fn process_environment_and_std_command_are_exposed() {
    let binary = "/usr/bin/zerostack";
    let cmd = Command::from_program(binary)
        .print()
        .cwd("/tmp")
        .env_clear()
        .env("EXTRA", "value")
        .data_dir("/data")
        .config_dir("/config")
        .prompts_env_dir("/prompts")
        .inherit_stdin();

    assert!(cmd.clears_env());
    assert_eq!(cmd.working_dir(), Some(std::path::Path::new("/tmp")));
    assert!(cmd.inherits_stdin());
    assert!(cmd.has_flag("--print"));
    assert!(!cmd.has_flag("--loop"));
    assert_eq!(
        cmd.extra_env(),
        &[
            ("EXTRA".into(), "value".into()),
            ("ZS_DATA_DIR".into(), "/data".into()),
            ("ZS_CONFIG_DIR".into(), "/config".into()),
            ("ZS_PROMPTS_DIR".into(), "/prompts".into()),
        ]
    );

    let std_command = cmd.std_command().unwrap();
    assert_eq!(std_command.get_program(), binary);
    assert!(
        std_command.get_args().any(|arg| arg == "--print"),
        "{:?}",
        std_command.get_args().collect::<Vec<_>>()
    );
}

#[test]
fn unknown_providers_leave_the_command_unchanged() {
    let cmd = Command::from_program("/usr/bin/zerostack")
        .print()
        .api_key_for_provider("not-a-provider", "sk-secret")
        .api_key_from_env("not-a-provider");

    assert!(cmd.extra_env().is_empty());
    assert!(
        !cmd.redacted_argv()
            .iter()
            .any(|arg| arg.contains("sk-secret"))
    );
    assert_eq!(
        Command::from_program("/usr/bin/zerostack")
            .print()
            .sandbox(false)
            .redacted_argv(),
        Command::from_program("/usr/bin/zerostack")
            .print()
            .redacted_argv()
    );
}

#[test]
fn no_system_prompt_renders_and_rejects_a_prompt_selection() {
    let cmd = Command::from_program("/usr/bin/zerostack")
        .print()
        .no_system_prompt();
    assert!(
        cmd.redacted_argv()
            .contains(&"--no-system-prompt".to_string())
    );

    let err = Command::from_program("/usr/bin/zerostack")
        .print()
        .prompt_mode("ask")
        .no_system_prompt()
        .validate()
        .unwrap_err();
    assert!(matches!(err, Error::InvalidArgs(_)), "{err}");

    // Dropping the prompt selection makes the pair legal again.
    Command::from_program("/usr/bin/zerostack")
        .print()
        .prompt_mode("ask")
        .no_system_prompt()
        .remove_flag("--load-prompt")
        .validate()
        .unwrap();
}

#[test]
fn flags_newer_than_the_minimum_version_are_version_gated() {
    let dir = support::temp_dir();
    let help = support::help_text(&["--print", "--no-system-prompt"]);
    let newer =
        support::stub_with_help_version(dir.path(), "zerostack-new", &help, "exit 0", "1.8.7");
    let older =
        support::stub_with_help_version(dir.path(), "zerostack-older", &help, "exit 0", "1.8.6");

    let cmd = Command::from_binary(&newer).print().no_system_prompt();
    cmd.check(&newer).unwrap();

    let err = cmd.check(&older).unwrap_err();
    assert!(matches!(err, Error::Unsupported { .. }), "{err}");
    assert!(err.to_string().contains("1.8.7"), "{err}");
}
