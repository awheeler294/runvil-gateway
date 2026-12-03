//! Test he supervisor through the production binary: an ordinary launch serves
//! through a `--supervised` child, ends with it, stops it when killed, and
//! hands a second launch off to it.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use gateway_api_discovery::{GatewayDiscoveryFile, ValidatedConnection};

use super::race_config;
use crate::boot::write_config;
use crate::support::{GatewayProcess, wait_for_connection};

const BOOT_TIMEOUT: Duration = Duration::from_secs(30);
const EXIT_TIMEOUT: Duration = Duration::from_secs(10);

fn run_dir(temp: &tempfile::TempDir) -> PathBuf {
    temp.path().join(".runvil").join("run")
}

/// Polls `condition` until it holds, failing with `what` after `timeout`.
fn wait_until(timeout: Duration, what: &str, mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + timeout;

    while !condition() {
        assert!(Instant::now() < deadline, "{what} within {timeout:?}");
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// Whether `pid` has exited. A zombie counts: it has exited and only waits
/// for whoever inherited it to reap it.
fn process_exited(pid: u32) -> bool {
    let pid = sysinfo::Pid::from_u32(pid);
    let mut system = sysinfo::System::new();
    system.refresh_processes(sysinfo::ProcessesToUpdate::Some(&[pid]), true);

    system
        .process(pid)
        .is_none_or(|process| process.status() == sysinfo::ProcessStatus::Zombie)
}

/// Launches the supervisor made, counted by the launch record each child
/// writes to stdout and the supervisor forwards.
fn launches(stdout: &str) -> usize {
    let record = format!("runvil-gateway {} starting", env!("CARGO_PKG_VERSION"));

    stdout.matches(&record).count()
}

/// Asks the gateway serving on `port` to restart.
fn request_restart(port: u16) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    let response = runtime
        .block_on(
            reqwest::Client::new()
                .post(format!("http://127.0.0.1:{port}/admin/restart"))
                .bearer_auth("test-token")
                .send(),
        )
        .expect("the restart request should send");

    assert_eq!(response.status(), reqwest::StatusCode::ACCEPTED);
}

/// The `GET /admin/status` reply of the gateway serving on `port`.
fn get_status(port: u16) -> serde_json::Value {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    runtime
        .block_on(async {
            reqwest::Client::new()
                .get(format!("http://127.0.0.1:{port}/admin/status"))
                .bearer_auth("test-token")
                .send()
                .await?
                .json()
                .await
        })
        .expect("the status request should succeed")
}

/// Waits for a discovery file published by a process other than `old_pid`.
fn wait_for_new_child(run_dir: &Path, old_pid: u32) -> GatewayDiscoveryFile {
    let deadline = Instant::now() + BOOT_TIMEOUT;

    loop {
        if let Ok(Some(file)) = GatewayDiscoveryFile::read(run_dir)
            && file.pid != old_pid
        {
            return file;
        }

        assert!(
            Instant::now() < deadline,
            "a new child should publish within {BOOT_TIMEOUT:?}"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// Kills `pid` from outside its supervisor.
fn kill(pid: u32) {
    let pid = sysinfo::Pid::from_u32(pid);
    let mut system = sysinfo::System::new();
    system.refresh_processes(sysinfo::ProcessesToUpdate::Some(&[pid]), true);

    let killed = system
        .process(pid)
        .expect("the child should be running")
        .kill();

    assert!(killed, "the child should accept the kill");
}

/// `POST /shutdown` stops the child, and the supervisor exits with the
/// child's 0.
#[test]
fn a_shutdown_request_ends_the_child_and_the_supervisor_with_success() {
    let temp = tempfile::tempdir().unwrap();
    let config = race_config(&temp);
    let mut supervisor = GatewayProcess::spawn_headless_launch(&config, temp.path(), &[]);

    let connection = wait_for_connection(&run_dir(&temp), BOOT_TIMEOUT);
    let child_pid = connection.pid;
    assert_ne!(
        child_pid,
        supervisor.id(),
        "the supervisor's child should serve, not the supervisor"
    );

    let validated_connection =
        ValidatedConnection::validate_before(connection, Instant::now() + EXIT_TIMEOUT)
            .expect("the published connection should validate");

    gateway_api_discovery::request_shutdown(&validated_connection)
        .expect("the Gateway should accept a shutdown");

    let status = supervisor.wait_for_exit(EXIT_TIMEOUT);

    assert!(
        status.success(),
        "a stopped child should end the supervisor with 0, got {status}"
    );
    assert!(
        process_exited(child_pid),
        "the child exited before its supervisor"
    );
}

/// Killing the supervisor closes the child's stdin, and the child's
/// watchdog stops it cleanly: it removes its discovery file, which a
/// killed process would leave behind.
#[test]
fn killing_the_supervisor_stops_its_child() {
    let temp = tempfile::tempdir().unwrap();
    let config = race_config(&temp);
    let mut supervisor = GatewayProcess::spawn_headless_launch(&config, temp.path(), &[]);

    let connection = wait_for_connection(&run_dir(&temp), BOOT_TIMEOUT);
    let child_pid = connection.pid;

    supervisor.stop(EXIT_TIMEOUT);

    let file = gateway_api_discovery::gateway_discovery_file_path(&run_dir(&temp));
    wait_until(
        EXIT_TIMEOUT,
        "an orphaned child should remove its discovery file",
        || !file.exists(),
    );
    wait_until(EXIT_TIMEOUT, "an orphaned child should exit", || {
        process_exited(child_pid)
    });
}

/// A second ordinary launch finds the first supervisor's lock held and its
/// child live, hands off, and exits 0, leaving the first child serving.
/// `--login` keeps the handoff from opening a browser.
#[test]
fn a_second_launch_attaches_to_the_supervised_child() {
    let temp = tempfile::tempdir().unwrap();
    let config = race_config(&temp);

    let mut first = GatewayProcess::spawn_headless_launch(&config, temp.path(), &[]);

    let connection = wait_for_connection(&run_dir(&temp), BOOT_TIMEOUT);

    let mut second = GatewayProcess::spawn_headless_launch(&config, temp.path(), &["--login"]);

    let status = second.wait_for_exit(EXIT_TIMEOUT);
    assert!(
        status.success(),
        "a second launch should hand off with 0, got {status}"
    );

    let after = GatewayDiscoveryFile::read(&run_dir(&temp))
        .expect("read the gateway discovery file should not fail")
        .expect("the first child should still publish");

    assert_eq!(
        after.pid, connection.pid,
        "the first supervisor's child should still serve"
    );
    assert!(
        first.try_wait().is_none(),
        "the first supervisor should keep running"
    );

    first.stop(EXIT_TIMEOUT);
}

/// `POST /admin/restart` replaces the child: a new pid publishes on the
/// same port, and the supervisor keeps running.
#[test]
fn a_restart_request_relaunches_the_child_on_the_same_port() {
    let temp = tempfile::tempdir().unwrap();
    let config = race_config(&temp);
    let mut supervisor = GatewayProcess::spawn_headless_launch(&config, temp.path(), &[]);

    let first = wait_for_connection(&run_dir(&temp), BOOT_TIMEOUT);

    request_restart(first.port);

    let second = wait_for_new_child(&run_dir(&temp), first.pid);

    assert_eq!(
        second.port, first.port,
        "the relaunched child should bind the port the first published"
    );
    assert!(
        process_exited(first.pid),
        "the first child should have exited"
    );
    assert!(
        supervisor.try_wait().is_none(),
        "the supervisor should keep running across a restart"
    );

    supervisor.stop(EXIT_TIMEOUT);
}

/// A config that cannot load fails the first boot, and the supervisor exits
/// with the child's code after that one launch.
#[test]
fn a_failed_first_boot_ends_the_supervisor_without_a_relaunch() {
    let temp = tempfile::tempdir().unwrap();
    let config = write_config(&temp, "not a config".to_string());
    let mut supervisor = GatewayProcess::spawn_headless_launch_capturing(&config, temp.path(), &[]);

    let status = supervisor.wait_for_exit(BOOT_TIMEOUT);

    assert_eq!(
        status.code(),
        Some(1),
        "a failed first boot should end the supervisor with the child's code, got {status}"
    );
    assert_eq!(
        launches(&supervisor.stdout()),
        1,
        "a failed first boot should not be relaunched"
    );
}

/// A serving child killed from outside is a crash, not a restart: the
/// supervisor exits non-zero after that one launch.
#[test]
fn a_child_killed_from_outside_ends_the_supervisor_without_a_relaunch() {
    let temp = tempfile::tempdir().unwrap();
    let config = race_config(&temp);
    let mut supervisor = GatewayProcess::spawn_headless_launch_capturing(&config, temp.path(), &[]);

    let connection = wait_for_connection(&run_dir(&temp), BOOT_TIMEOUT);

    kill(connection.pid);

    let status = supervisor.wait_for_exit(EXIT_TIMEOUT);

    assert!(
        !status.success(),
        "a killed child should end the supervisor with a failure, got {status}"
    );
    assert_eq!(
        launches(&supervisor.stdout()),
        1,
        "a killed child should not be relaunched"
    );
}

/// A restart whose every launch fails (the config is broken and no `.prev`
/// exists to roll back to) stops after five launches and ends the
/// supervisor with the last child's code.
#[test]
fn a_restart_whose_launches_all_fail_stops_after_five() {
    let temp = tempfile::tempdir().unwrap();
    let config = race_config(&temp);
    let mut supervisor = GatewayProcess::spawn_headless_launch_capturing(&config, temp.path(), &[]);

    let connection = wait_for_connection(&run_dir(&temp), BOOT_TIMEOUT);

    std::fs::write(&config, "not a config").expect("breaking the config should succeed");
    request_restart(connection.port);

    // Five failed launches with backoffs of 250 ms to 2 s in between.
    let status = supervisor.wait_for_exit(BOOT_TIMEOUT);

    assert_eq!(
        status.code(),
        Some(1),
        "an exhausted restart should end the supervisor with the last child's code, got {status}"
    );
    assert_eq!(
        launches(&supervisor.stdout()),
        6,
        "the first boot and five restart launches"
    );
}

/// A restart that fails on an applied config rolls back: the config that
/// booted returns, the rejected edit is pending as `.next`, and a child
/// serves on the restored config, on the same port.
#[test]
fn a_restart_that_fails_on_an_applied_config_rolls_back() {
    let temp = tempfile::tempdir().unwrap();
    let config = race_config(&temp);
    let booted = std::fs::read_to_string(&config).expect("reading the config should succeed");
    let mut supervisor = GatewayProcess::spawn_headless_launch(&config, temp.path(), &[]);

    let first = wait_for_connection(&run_dir(&temp), BOOT_TIMEOUT);

    // What Apply leaves: the booted config kept as `.prev`, the new one real.
    // The new one names a variable nothing defines, so it cannot load.
    let rejected = booted.replace(
        "api_key = \"test-token\"",
        "api_key = \"${RUNVIL_TEST_ROLLBACK_UNDEFINED}\"",
    );
    assert_ne!(rejected, booted, "the rejected config should differ");

    std::fs::write(temp.path().join("gateway.toml.prev"), &booted)
        .expect("writing the rollback copy should succeed");
    std::fs::write(&config, &rejected).expect("applying the broken config should succeed");

    request_restart(first.port);

    let restored = wait_for_new_child(&run_dir(&temp), first.pid);

    assert_eq!(
        std::fs::read_to_string(&config).expect("reading the config should succeed"),
        booted,
        "the config that booted should be restored"
    );
    assert_eq!(
        std::fs::read_to_string(temp.path().join("gateway.toml.next"))
            .expect("the rejected edit should be pending"),
        rejected,
        "the rejected edit should be pending again"
    );
    assert!(
        !temp.path().join("gateway.toml.prev").exists(),
        "the rollback copy should be gone"
    );
    assert_eq!(
        restored.port, first.port,
        "the restored child should keep the port"
    );
    assert!(
        supervisor.try_wait().is_none(),
        "the supervisor should keep running after a rollback"
    );

    let status = get_status(restored.port);
    let failure = &status["restart_failure"];
    assert_eq!(
        failure["exit"], 1,
        "the record should carry the failed child's exit code: {status}"
    );
    assert!(
        failure["log_tail"]
            .as_str()
            .is_some_and(|tail| tail.contains("RUNVIL_TEST_ROLLBACK_UNDEFINED")),
        "the record's log tail should say why the child failed: {status}"
    );
    assert!(
        !run_dir(&temp).join("restart-failure.json").exists(),
        "the restored child should have taken the record"
    );

    supervisor.stop(EXIT_TIMEOUT);
}

/// A Ctrl-C reaches only the supervisor, which stops its child gracefully by
/// closing the child's stdin, and ends with the child's 0. The child removes
/// its discovery file, which a child killed by the signal would leave behind.
#[cfg(unix)]
#[test]
fn an_interrupt_stops_the_child_gracefully_and_the_supervisor_with_success() {
    let temp = tempfile::tempdir().unwrap();
    let config = race_config(&temp);
    let mut supervisor = GatewayProcess::spawn_headless_launch(&config, temp.path(), &[]);

    let connection = wait_for_connection(&run_dir(&temp), BOOT_TIMEOUT);

    let supervisor_pid = sysinfo::Pid::from_u32(supervisor.id());
    let mut system = sysinfo::System::new();
    system.refresh_processes(sysinfo::ProcessesToUpdate::Some(&[supervisor_pid]), true);

    let interrupted = system
        .process(supervisor_pid)
        .expect("the supervisor should be running")
        .kill_with(sysinfo::Signal::Interrupt);
    assert_eq!(
        interrupted,
        Some(true),
        "the supervisor should accept the interrupt"
    );

    let status = supervisor.wait_for_exit(EXIT_TIMEOUT);

    assert!(
        status.success(),
        "an interrupted supervisor should end with its child's 0, got {status}"
    );
    assert!(
        process_exited(connection.pid),
        "the child should have exited"
    );
    assert!(
        !gateway_api_discovery::gateway_discovery_file_path(&run_dir(&temp)).exists(),
        "the child should have stopped gracefully and removed its discovery file"
    );
}
