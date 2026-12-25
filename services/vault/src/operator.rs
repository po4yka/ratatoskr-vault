//! The commands that an operator runs beside the service: list, pin and release snapshots.
//!
//! They use the configuration of the service, start nothing and write to stderr, because stdout
//! belongs to the log.

use std::process::ExitCode;

use ratatoskr_vault_core::error::VaultError;
use ratatoskr_vault_core::retention::PinSource;
use ratatoskr_vault_persistence::Database;
use uuid::Uuid;

const USAGE: &str = "usage: ratatoskr-vault                       run the service
       ratatoskr-vault check-config
       ratatoskr-vault pins <owner/name | target id>
       ratatoskr-vault pin <snapshot id> <reason>
       ratatoskr-vault unpin <pin id>";

/// The exit code for a command that is not understood.
const EXIT_USAGE: u8 = 64;

/// What the operator asks for.
#[derive(Debug, PartialEq, Eq)]
enum Command {
    PinsOfName(String, String),
    PinsOfTarget(Uuid),
    Pin(Uuid, String),
    Unpin(Uuid),
}

/// Runs one command. `words` are the arguments after the name of the binary.
pub async fn run(words: &[String]) -> ExitCode {
    let Some(command) = parse(words) else {
        eprintln!("{USAGE}");
        return ExitCode::from(EXIT_USAGE);
    };
    let config = match ratatoskr_vault_core::config::load() {
        Ok(config) => config,
        Err(error) => {
            eprintln!("{}", error.report());
            return ExitCode::from(error.exit_code());
        }
    };
    let Some(database) = config.database.as_ref() else {
        eprintln!("ratatoskr-vault: RATATOSKR__DATABASE__URL is not set");
        return ExitCode::FAILURE;
    };
    let done = match Database::connect(database).await {
        Ok(database) => execute(&database, command).await,
        Err(error) => Err(error.to_string()),
    };
    match done {
        Ok(text) => {
            eprintln!("{text}");
            ExitCode::SUCCESS
        }
        Err(text) => {
            eprintln!("ratatoskr-vault: {text}");
            ExitCode::FAILURE
        }
    }
}

fn parse(words: &[String]) -> Option<Command> {
    let words: Vec<&str> = words.iter().map(String::as_str).collect();
    match words.as_slice() {
        ["pins", of] => match (Uuid::parse_str(of), of.split_once('/')) {
            (Ok(target), _) => Some(Command::PinsOfTarget(target)),
            (_, Some((owner, name))) if !owner.is_empty() && !name.is_empty() => {
                Some(Command::PinsOfName(owner.to_owned(), name.to_owned()))
            }
            _ => None,
        },
        ["pin", snapshot, reason @ ..] => {
            let reason = reason.join(" ");
            // A later listing prints the reason on a terminal.
            let usable = (1..=255).contains(&reason.len()) && !reason.contains(char::is_control);
            let snapshot = Uuid::parse_str(snapshot).ok()?;
            usable.then_some(Command::Pin(snapshot, reason))
        }
        ["unpin", pin] => Uuid::parse_str(pin).ok().map(Command::Unpin),
        _ => None,
    }
}

async fn execute(database: &Database, command: Command) -> Result<String, String> {
    match command {
        Command::PinsOfName(owner, name) => {
            let targets = database.targets_named(&owner, &name).await;
            list(database, &targets.map_err(failed)?).await
        }
        Command::PinsOfTarget(target) => list(database, &[target]).await,
        Command::Pin(snapshot, reason) => {
            let pin = database
                .pin_snapshot(snapshot, PinSource::Operator, &reason, Uuid::now_v7())
                .await;
            match pin {
                Ok(pin) => Ok(format!(
                    "snapshot {snapshot} stays until the release of pin {pin}"
                )),
                Err(VaultError::InvalidDelivery { .. }) => Err(format!(
                    "no snapshot has the id {snapshot}, or its bytes are gone"
                )),
                Err(error) => Err(failed(error)),
            }
        }
        Command::Unpin(pin) => match database.revoke_snapshot_pin(pin, Uuid::now_v7()).await {
            Ok(()) => Ok(format!(
                "pin {pin} is released; the retention rules decide about its snapshot"
            )),
            Err(VaultError::InvalidDelivery { .. }) => {
                Err(format!("no active pin has the id {pin}"))
            }
            Err(error) => Err(failed(error)),
        },
    }
}

/// The one failure that is not about the words of the operator.
#[expect(
    clippy::needless_pass_by_value,
    reason = "map_err hands the error over"
)]
fn failed(error: VaultError) -> String {
    format!("the database refused the command: {error:?}")
}

async fn list(database: &Database, targets: &[Uuid]) -> Result<String, String> {
    let snapshots = database.listed_snapshots(targets).await.map_err(failed)?;
    if snapshots.is_empty() {
        return Err("no snapshot of this repository is stored".to_owned());
    }
    let mut lines = Vec::new();
    for snapshot in snapshots {
        let pins = if snapshot.pins.is_empty() {
            "  no pin"
        } else {
            ""
        };
        lines.push(format!(
            "{} UTC  {:<10}  snapshot {}{pins}",
            snapshot.created_at, snapshot.kind, snapshot.snapshot_id
        ));
        for pin in snapshot.pins {
            lines.push(format!(
                "    pin {}  {}: {}",
                pin.pin_id, pin.source, pin.reason
            ));
        }
    }
    Ok(lines.join("\n"))
}
