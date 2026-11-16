//! Automatic discovery and the explicit command constructor.

#![cfg(unix)]

mod support;

use zerostack_client_sdk::Binary;
use zerostack_client_sdk::Command;

#[test]
fn command_new_prefers_an_installed_binary() {
    let dir = support::temp_dir();
    let binary = support::stub_with_version(dir.path(), "zerostack", "echo ok");

    // SAFETY: this file contains one test, so no other test thread observes
    // the process-wide environment while it is changed.
    unsafe {
        std::env::set_var("ZS_BIN", binary.path());
    }

    let discovered = Binary::discover_or_install().unwrap();
    assert_eq!(discovered.path(), binary.path());

    let command = Command::new(true).unwrap();
    assert_eq!(command.program(), binary.path());
    assert_eq!(command.binary().map(Binary::path), Some(binary.path()));

    let command = Command::new(false).unwrap();
    assert_eq!(command.program(), binary.path());
    assert_eq!(command.binary().map(Binary::path), Some(binary.path()));
}
