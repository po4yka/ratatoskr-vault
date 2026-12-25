//! The shipped binary with a bus configured: the lane works end to end inside the process, a broker
//! that is down or lost fails `/health/ready` while the process keeps serving, and the lane works
//! again when the broker is back.
//!
//! Each test runs its own broker on a private port, so the broker can be killed without touching
//! the shared development server.

#![cfg(unix)]
#![allow(
    clippy::expect_used,
    clippy::panic,
    clippy::unwrap_used,
    reason = "assertions in a test binary"
)]

use std::io::{Read, Write as _};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use ratatoskr_vault::test_support::{
    Broker, claim_port, command_bytes, provision_topology, publish_command,
    wait_for_acknowledgements,
};
use ratatoskr_vault_persistence::test_support::TestDatabase;
use uuid::Uuid;

const PATIENCE: Duration = Duration::from_secs(40);

const REPO_A: &str = "repository:018f0000-0000-7000-8000-000000000501";

/// The binary under test, killed when the test ends however it ends.
struct Process {
    child: Child,
    admin_port: u16,
    log: PathBuf,
}

impl Process {
    /// Starts the binary. Its output goes to a file, never an undrained pipe: a child that logs
    /// more than a pipe holds would block on its own diagnostics.
    fn spawn(database_url: &str, broker_url: &str, directory: &Path) -> Self {
        let admin_port = claim_port().expect("a private admin port");
        let api_port = claim_port().expect("a private port for the read routes");
        let log = directory.join("vault.log");
        let output = std::fs::File::create(&log).expect("a log file");
        let errors = output.try_clone().expect("a second handle on the log");
        let child = Command::new(built_binary())
            .env("RATATOSKR__ADMIN__BIND", format!("127.0.0.1:{admin_port}"))
            .env("RATATOSKR__API__BIND", format!("127.0.0.1:{api_port}"))
            .env("RATATOSKR__TELEMETRY__LOG_FORMAT", "pretty")
            .env("RATATOSKR__DATABASE__URL", database_url)
            .env("RATATOSKR__BUS__URL", broker_url)
            .stdout(Stdio::from(output))
            .stderr(Stdio::from(errors))
            .spawn()
            .expect("the binary must spawn");
        Self {
            child,
            admin_port,
            log,
        }
    }

    fn log_text(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap_or_default()
    }

    fn ready(&self) -> Option<bool> {
        probe(self.admin_port, "/health/ready").map(|response| response.starts_with("HTTP/1.1 200"))
    }

    fn body(&self) -> String {
        probe(self.admin_port, "/health/ready").unwrap_or_default()
    }

    /// The first `200` readiness response, headers and body included.
    fn wait_for_ready_response(&self) -> String {
        let deadline = Instant::now() + PATIENCE;
        while Instant::now() < deadline {
            let response = probe(self.admin_port, "/health/ready").unwrap_or_default();
            if response.starts_with("HTTP/1.1 200") {
                return response;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("the process never became ready");
    }

    /// Asks the process to stop, as a supervisor does.
    fn terminate(&self) {
        let status = Command::new("kill")
            .arg("-TERM")
            .arg(self.child.id().to_string())
            .status()
            .expect("kill(1) runs");
        assert!(status.success(), "SIGTERM was not delivered: {status}");
    }

    fn wait_for_exit(&mut self) -> Option<i32> {
        let deadline = Instant::now() + PATIENCE;
        while Instant::now() < deadline {
            if let Some(status) = self.child.try_wait().expect("waiting must work") {
                return status.code();
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        None
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn built_binary() -> PathBuf {
    let path = Path::new(env!("CARGO_BIN_EXE_ratatoskr-vault")).to_path_buf();
    assert!(path.is_file(), "{} has not been built", path.display());
    path
}

/// One `GET` over a raw socket; `None` when nothing answers.
fn probe(port: u16, path: &str) -> Option<String> {
    let mut socket = TcpStream::connect(("127.0.0.1", port)).ok()?;
    socket.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
    socket
        .write_all(
            format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
                .as_bytes(),
        )
        .ok()?;
    let mut response = String::new();
    socket.read_to_string(&mut response).ok()?;
    Some(response)
}

/// The process connects, verifies the Edge-provisioned durable, reports the bus as a named
/// passing check, applies a published policy and acknowledges it: the lane is wired into `main`.
#[tokio::test(flavor = "multi_thread")]
async fn the_binary_applies_a_published_policy_and_acknowledges_it() {
    let directory = tempdir("end-to-end");
    let broker = Broker::spawn(&directory, "").expect("a private broker");
    let client = async_nats::connect(broker.url()).await.expect("connect");
    let context = provision_topology(&client).await.expect("topology");
    let database = TestDatabase::create().await.expect("a database");

    let process = Process::spawn(&database.url(), &broker.url(), &directory);
    let probing = tokio::task::block_in_place(|| process.wait_for_ready_response());
    assert!(
        probing.contains("\"bus\""),
        "a ready process with a bus reports the bus as a check\n{probing}"
    );

    let command_id = Uuid::now_v7();
    let payload = command_bytes(command_id, 1, &[REPO_A]).expect("a command");
    publish_command(&context, payload, "process-test")
        .await
        .expect("published");
    let acknowledgements = wait_for_acknowledgements(&context, 1, PATIENCE)
        .await
        .expect("the process acknowledged the command");
    assert_eq!(
        acknowledgements[0].envelope.aggregate_id.to_wire(),
        "backup_policy:1"
    );

    drop(process);
    database.cleanup().await.expect("cleanup");
}

/// Polls until `condition` holds for the readiness response of the process.
fn wait_until(process: &Process, what: &str, condition: impl Fn(&str) -> bool) {
    let deadline = Instant::now() + PATIENCE;
    while !condition(&process.body()) {
        assert!(
            Instant::now() < deadline,
            "did not happen in time: {what}\n{}\n--- process log ---\n{}",
            process.body(),
            process.log_text()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Without a broker the process starts, answers its probes, names the bus as the failed check, and
/// still stops cleanly. The database it needs is there, so nothing else is wrong.
#[tokio::test(flavor = "multi_thread")]
async fn the_process_serves_while_the_broker_is_down() {
    let directory = tempdir("broker-down");
    let database = TestDatabase::create().await.expect("a database");
    let nobody = claim_port().expect("a port without a listener");
    let mut process = Process::spawn(
        &database.url(),
        &format!("nats://127.0.0.1:{nobody}"),
        &directory,
    );
    tokio::task::block_in_place(|| {
        wait_until(&process, "the bus is reported as disconnected", |body| {
            body.starts_with("HTTP/1.1 503")
                && body.contains(r#"{"name":"bus","state":"fail","reason":"disconnected"}"#)
                && body.contains(r#"{"name":"startup","state":"pass"}"#)
        });
        let live = probe(process.admin_port, "/health/live").unwrap_or_default();
        assert!(live.starts_with("HTTP/1.1 200"), "{live}");
        process.terminate();
        assert_eq!(process.wait_for_exit(), Some(0), "{}", process.log_text());
    });
    database.cleanup().await.expect("cleanup");
}

/// A lost broker fails readiness and does not end the process. When the broker is back, but Edge
/// has not provisioned the durable yet, the process still waits. Then the lane applies a command.
#[tokio::test(flavor = "multi_thread")]
async fn the_lane_recovers_after_the_broker_was_lost() {
    let directory = tempdir("broker-loss");
    let mut broker = Broker::spawn(&directory, "").expect("a private broker");
    let client = async_nats::connect(broker.url()).await.expect("connect");
    provision_topology(&client).await.expect("topology");
    let database = TestDatabase::create().await.expect("a database");
    let mut process = Process::spawn(&database.url(), &broker.url(), &directory);
    tokio::task::block_in_place(|| process.wait_for_ready_response());

    broker.stop();
    tokio::task::block_in_place(|| {
        wait_until(&process, "readiness fails after the loss", |body| {
            body.starts_with("HTTP/1.1 503")
        });
        broker.restart().expect("the broker is back");
        std::thread::sleep(Duration::from_secs(3));
    });
    assert_eq!(
        process.ready(),
        Some(false),
        "the streams are gone, so the durable is missing"
    );

    let client = async_nats::connect(broker.url()).await.expect("connect");
    let context = provision_topology(&client).await.expect("topology");
    tokio::task::block_in_place(|| process.wait_for_ready_response());
    let payload = command_bytes(Uuid::now_v7(), 1, &[REPO_A]).expect("a command");
    publish_command(&context, payload, "after-the-loss")
        .await
        .expect("published");
    wait_for_acknowledgements(&context, 1, PATIENCE)
        .await
        .expect("the same process acknowledged the command");
    tokio::task::block_in_place(|| {
        process.terminate();
        assert_eq!(process.wait_for_exit(), Some(0), "{}", process.log_text());
    });
    database.cleanup().await.expect("cleanup");
}

/// A scratch directory under the package's `target/tmp`, which cargo provides to integration
/// tests and which stays inside the clone.
fn tempdir(label: &str) -> PathBuf {
    let path =
        Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("bus-{label}-{}", Uuid::now_v7()));
    std::fs::create_dir_all(&path).expect("a scratch directory");
    path
}
