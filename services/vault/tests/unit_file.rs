//! The shipped systemd unit agrees with the configuration example, with the limits of the
//! configuration and with the declared user.

#![allow(
    clippy::expect_used,
    reason = "a file that is missing from the repository is the failure under test"
)]

use std::path::Path;

use ratatoskr_vault_core::config::SHUTDOWN_CEILING_SECONDS;

fn repository(path: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(path);
    std::fs::read_to_string(path).expect("the file exists")
}

fn unit() -> String {
    repository("deploy/systemd/ratatoskr-vault.service")
}

/// The value of the one `key=` line of the unit.
fn value<'unit>(unit: &'unit str, key: &str) -> &'unit str {
    let mut values = unit
        .lines()
        .filter_map(|line| line.split_once('='))
        .filter(|(name, _)| *name == key)
        .map(|(_, value)| value);
    let value = values.next().expect("the unit sets the key");
    assert!(values.next().is_none(), "{key} is set once");
    value
}

#[test]
fn the_unit_runs_the_binary_with_the_files_that_the_example_names() {
    let unit = unit();
    let example = repository("deploy/systemd/vault.conf.example");
    let binary = Path::new(env!("CARGO_BIN_EXE_ratatoskr-vault"))
        .file_name()
        .and_then(|name| name.to_str())
        .expect("the binary has a name");

    let installed = format!("/usr/local/bin/{binary}");
    assert_eq!(value(&unit, "ExecStart"), installed);
    let check = format!("{installed} check-config");
    assert_eq!(value(&unit, "ExecStartPre"), check);
    let environment = format!("EnvironmentFile={}", value(&unit, "EnvironmentFile"));
    assert!(example.contains(&environment), "{environment}");
    let seed = format!(
        "RATATOSKR__BUS__NKEY_SEED_PATH={}",
        value(&unit, "ReadOnlyPaths")
    );
    assert!(example.lines().any(|line| line == seed), "{seed}");
}

/// `.env.example` names the data roots of the host, and the unit makes the rest read-only.
#[test]
fn the_unit_may_write_every_documented_data_root() {
    let unit = unit();
    let writable: Vec<&str> = value(&unit, "ReadWritePaths").split(' ').collect();
    let variables = repository(".env.example");
    let roots: Vec<String> = variables
        .lines()
        .filter_map(|line| line.trim_start_matches('#').split_once("ROOT="))
        .map(|(_, path)| format!("-{path}"))
        .collect();
    assert_eq!(roots.len(), 3, "{roots:?}");
    assert_eq!(writable, roots);
}

#[test]
fn the_unit_gives_the_process_longer_to_stop_than_any_valid_configuration() {
    let unit = unit();
    let limit: u64 = value(&unit, "TimeoutStopSec")
        .trim_end_matches('s')
        .parse()
        .expect("whole seconds");
    assert!(limit > SHUTDOWN_CEILING_SECONDS, "{limit} seconds");
}

#[test]
fn the_user_of_the_unit_is_declared() {
    let unit = unit();
    let users = repository("deploy/sysusers.d/ratatoskr-vault.conf");
    let user = value(&unit, "User");
    assert_eq!(user, value(&unit, "Group"));
    assert!(
        users
            .lines()
            .any(|line| line.split_whitespace().take(2).eq(["u", user]))
    );
}
