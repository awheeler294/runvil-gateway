//! Restarts under the supervisor: a relaunch on the same port, the cap on a
//! failing restart's launches, the rollback of an applied config, and the
//! Settings page's sign-in surviving it all.

use std::path::Path;
use std::time::{Duration, Instant};

use gateway_api_discovery::GatewayDiscoveryFile;

use super::{BOOT_TIMEOUT, EXIT_TIMEOUT, launches, process_exited, run_dir};
use crate::boot::{race_config, write_config};
use crate::support::{GatewayProcess, wait_for_connection};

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

/// A supervised restart keeps the Settings page signed in: the `/auth`
/// cookie the first child minted still verifies in the next, because the
/// supervisor hands every child the same handoff salt. `trust_loopback` is
/// off, so the cookie is the page's only way in.
#[test]
fn a_restart_keeps_the_auth_cookie_valid() {
    let temp = tempfile::tempdir().unwrap();
    let config = write_config(
        &temp,
        "config-version = 0\n\n[server]\nbind = \"127.0.0.1:0\"\napi_key = \"test-token\"\n\
         trust_loopback = false\n\n[[profile]]\nname = \"main\"\nmodels = []\n"
            .to_string(),
    );
    let mut supervisor = GatewayProcess::spawn_headless_launch(&config, temp.path(), &[]);

    let first = wait_for_connection(&run_dir(&temp), BOOT_TIMEOUT);

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    // No pooled connection: the first child closes its connections when
    // it exits, and the next child serves on the same port.
    let http = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .pool_max_idle_per_host(0)
        .build()
        .unwrap();

    let handoff = runtime
        .block_on(
            http.get(format!(
                "http://127.0.0.1:{}/auth?key=test-token",
                first.port
            ))
            .send(),
        )
        .expect("the handoff should answer");
    let cookie = handoff
        .headers()
        .get(reqwest::header::SET_COOKIE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .expect("the handoff should set a cookie")
        .to_owned();

    // What the Settings page sends: the cookie, the same-origin Fetch
    // Metadata a browser adds, and no bearer.
    let status_with_cookie = |port: u16| {
        runtime
            .block_on(
                http.get(format!("http://127.0.0.1:{port}/admin/status"))
                    .header(reqwest::header::COOKIE, &cookie)
                    .header("Sec-Fetch-Site", "same-origin")
                    .send(),
            )
            .expect("the status request should answer")
            .status()
    };

    assert_eq!(
        status_with_cookie(first.port),
        reqwest::StatusCode::OK,
        "the cookie should sign the page in"
    );

    request_restart(first.port);
    let second = wait_for_new_child(&run_dir(&temp), first.pid);

    assert_eq!(
        status_with_cookie(second.port),
        reqwest::StatusCode::OK,
        "the cookie should still sign the page in after a restart"
    );

    supervisor.stop(EXIT_TIMEOUT);
}
