//! Binary discovery and `--help` capability probing.

mod support;

use zerostack_client_sdk::Binary;
use zerostack_client_sdk::error::Error;

#[test]
fn discover_returns_an_existing_binary_or_a_clear_error() {
    match Binary::discover() {
        Ok(binary) => assert!(
            binary.path().exists(),
            "discovered path must exist: {}",
            binary.path().display()
        ),
        Err(e) => assert!(
            matches!(e, Error::BinaryNotFound),
            "discovery must fail with BinaryNotFound, got {e}"
        ),
    }
}

#[test]
fn capabilities_come_from_help() {
    let dir = support::temp_dir();
    let help = support::help_text(&["--print", "--status-socket", "--custom-mcp"]);
    let binary = support::stub_with_help(dir.path(), "zerostack", &help, "exit 0");

    let caps = binary.capabilities().unwrap();
    assert_eq!(caps.version.as_deref(), Some(support::STUB_VERSION));
    assert!(caps.ensure_min_version().is_ok());
    assert!(caps.has("--print"));
    assert!(caps.status_signals());
    assert!(caps.mcp());
    assert!(!caps.acp());
    assert!(!caps.loop_mode());
    assert!(!caps.git_worktree());
    assert!(!caps.advisor());
    assert!(!caps.hooks());
}

#[test]
fn missing_features_name_the_rebuild_flag() {
    let dir = support::temp_dir();
    let help = support::help_text(&["--print"]);
    let binary = support::stub_with_help(dir.path(), "zerostack", &help, "exit 0");
    let caps = binary.capabilities().unwrap();

    let err = caps.require("--acp", "acp").unwrap_err();
    let message = err.to_string();
    assert!(message.contains("--features acp"), "{message}");
    assert!(message.contains("--acp"), "{message}");
}

#[test]
fn version_is_parsed_from_the_cli() {
    let dir = support::temp_dir();
    let binary = support::stub(
        dir.path(),
        "zerostack",
        r#"case "$1" in
  --version) echo "zerostack 9.9.9+stub" ;;
  --help) echo "Usage: zerostack" ;;
esac"#,
    );
    assert_eq!(binary.version().unwrap(), "9.9.9+stub");
}

#[test]
fn a_non_executable_path_reports_binary_not_found() {
    let binary = Binary::at("/nonexistent/zerostack");
    assert!(matches!(binary.version(), Err(Error::BinaryNotFound)));
}

#[test]
fn real_binary_reports_its_capabilities() {
    let Some(binary) = support::real_binary() else {
        eprintln!("skipping: no `zerostack` on PATH (set ZS_BIN to run this test)");
        return;
    };
    let caps = binary.capabilities().unwrap();
    assert!(caps.version.is_some(), "version must parse");
    caps.ensure_min_version().unwrap();
    assert!(caps.has("--print"));
    assert!(caps.has("--status-socket"));
    assert!(caps.has("--help"));
    assert!(
        binary
            .version()
            .unwrap()
            .chars()
            .next()
            .unwrap()
            .is_ascii_digit()
    );
}
