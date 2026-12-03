use gateway_config::shadow_path;

use super::*;

/// A config path in a fresh directory; nothing is written.
fn config_path() -> (tempfile::TempDir, PathBuf) {
    let temp = tempfile::TempDir::new().expect("temp dir");
    let path = temp.path().join("gateway.toml");
    (temp, path)
}

#[test]
fn when_reading_the_pending_env_the_shadow_wins_over_the_real_env_file() {
    let (_temp, config_path) = config_path();
    let env_path = config_path.with_extension("env");

    let var_name = "RV_TEST_KEY";
    let value = "sk-A";
    let shadow_value = "sk-B";

    std::fs::write(&env_path, format!("{var_name}={value}\n")).expect("error writing env file");
    std::fs::write(
        shadow_path(&env_path),
        format!("{var_name}={shadow_value}\n"),
    )
    .expect("error writing env shadow");

    let pending = PendingEnv::new(&config_path).expect("pending env reads");

    let actual = pending
        .resolve_var(var_name)
        .expect("Could not resolve test var");
    let expected = shadow_value;

    assert_eq!(actual, expected, "Got `{actual}` but expected `{expected}`");
}

#[test]
fn no_shadow_env_file_is_an_empty_pending_env() {
    let (_temp, config_path) = config_path();

    let pending = PendingEnv::new(&config_path).expect("Error building pending env");

    assert!(pending.data.is_empty());
    assert_eq!(
        pending.resolve_var("RV_TEST_UNSET_EVERYWHERE"),
        Err(VarError::NotPresent)
    );
}

#[test]
fn when_reading_the_pending_env_the_shadow_file_wins_over_the_process_environment() {
    // PATH is set in every test process, so it stands in for a variable
    // both the file and the process define.

    let (_temp, config_path) = config_path();
    std::fs::write(config_path.with_extension("env.next"), "PATH=from-file\n")
        .expect("Error writing env file");

    let pending = PendingEnv::new(&config_path).expect("Error building pending env");

    assert_eq!(pending.resolve_var("PATH"), Ok("from-file".to_owned()));
}

#[test]
fn a_variable_only_in_the_process_environment_resolves_from_it() {
    let (_temp, config_path) = config_path();

    let pending = PendingEnv::new(&config_path).expect("Error building pending env");

    assert_eq!(pending.resolve_var("PATH"), std::env::var("PATH"));
}

#[test]
fn a_malformed_env_file_is_an_error() {
    let (_temp, config_path) = config_path();
    std::fs::write(
        config_path.with_extension("env.next"),
        r#"="I'm only a value with no name!"#,
    )
    .expect("error writing env file");

    assert!(PendingEnv::new(&config_path).is_err());
}

#[test]
fn a_rollback_restores_the_previous_config_and_leaves_the_rejected_edit_pending() {
    let (_temp, config_path) = config_path();
    let env_path = config_path.with_extension("env");

    std::fs::write(&config_path, "rejected").expect("writing the config should succeed");
    std::fs::write(rollback_path(&config_path), "booted")
        .expect("writing the rollback copy should succeed");
    std::fs::write(&env_path, "KEY=rejected\n").expect("writing the env file should succeed");
    std::fs::write(rollback_path(&env_path), "KEY=booted\n")
        .expect("writing the env rollback copy should succeed");

    let restored =
        roll_back_config(Some(config_path.clone())).expect("the rollback should succeed");

    assert!(
        restored,
        "a rollback with copies to restore should report it"
    );

    for (real, booted, rejected) in [
        (&config_path, "booted", "rejected"),
        (&env_path, "KEY=booted\n", "KEY=rejected\n"),
    ] {
        assert_eq!(
            std::fs::read_to_string(real).expect("the real file should exist"),
            booted,
            "the booted copy should be real again"
        );
        assert_eq!(
            std::fs::read_to_string(shadow_path(real))
                .expect("the rejected edit should be pending"),
            rejected,
            "the rejected edit should be pending again"
        );
        assert!(
            !rollback_path(real).exists(),
            "the rollback copy should be gone"
        );
    }
}

#[test]
fn a_rollback_restores_only_the_files_apply_replaced() {
    let (_temp, config_path) = config_path();
    let env_path = config_path.with_extension("env");

    std::fs::write(&config_path, "rejected").expect("writing the config should succeed");
    std::fs::write(rollback_path(&config_path), "booted")
        .expect("writing the rollback copy should succeed");
    std::fs::write(&env_path, "KEY=unchanged\n").expect("writing the env file should succeed");

    roll_back_config(Some(config_path.clone())).expect("the rollback should succeed");

    assert_eq!(
        std::fs::read_to_string(&env_path).expect("the env file should exist"),
        "KEY=unchanged\n",
        "an env file without a rollback copy should be left alone"
    );
    assert!(
        !shadow_path(&env_path).exists(),
        "an env file without a rollback copy should not become pending"
    );
}

#[test]
fn a_rollback_without_copies_changes_nothing() {
    let (_temp, config_path) = config_path();
    std::fs::write(&config_path, "booted").expect("writing the config should succeed");

    let restored =
        roll_back_config(Some(config_path.clone())).expect("the rollback should succeed");

    assert!(
        !restored,
        "a rollback with nothing to restore should report it"
    );
    assert_eq!(
        std::fs::read_to_string(&config_path).expect("the config should exist"),
        "booted",
        "the config should be unchanged"
    );
    assert!(
        !shadow_path(&config_path).exists(),
        "nothing should become pending"
    );
}

/// A run directory inside a profile directory, as the gateway lays them
/// out, so a [`RestartFailure`] finds the log beside it.
fn run_dir() -> (tempfile::TempDir, PathBuf) {
    let temp = tempfile::TempDir::new().expect("temp dir");
    let run_dir = temp.path().join("run");
    std::fs::create_dir_all(&run_dir).expect("creating the run dir should succeed");
    (temp, run_dir)
}

#[test]
fn a_restart_failure_keeps_the_last_64_lines_of_the_log() {
    let (temp, run_dir) = run_dir();
    let log = gateway_api_discovery::gateway_log_path(temp.path());
    std::fs::create_dir_all(log.parent().expect("the log has a directory"))
        .expect("creating the logs dir should succeed");
    let lines: Vec<String> = (1..=100).map(|line| format!("line {line}")).collect();
    std::fs::write(&log, lines.join("\n") + "\n").expect("writing the log should succeed");

    let failure = RestartFailure::capture(&run_dir, Some(1));

    assert_eq!(failure.exit, Some(1));
    assert_eq!(
        failure.log_tail,
        lines[36..].join("\n"),
        "the record should keep the log's last 64 lines"
    );
}

#[test]
fn a_restart_failure_without_a_log_has_an_empty_tail() {
    let (_temp, run_dir) = run_dir();

    let failure = RestartFailure::capture(&run_dir, None);

    assert_eq!(failure.exit, None);
    assert!(failure.log_tail.is_empty(), "there is no log to keep");
}

#[test]
fn a_written_restart_failure_is_taken_once() {
    let (_temp, run_dir) = run_dir();
    let failure = RestartFailure {
        at: "2026-12-03T00:00:00Z".to_owned(),
        exit: Some(1),
        log_tail: "error: configuration error".to_owned(),
    };

    failure
        .write_to(&run_dir)
        .expect("writing the record should succeed");

    assert_eq!(RestartFailure::take(&run_dir), Some(failure));
    assert_eq!(
        RestartFailure::take(&run_dir),
        None,
        "a taken record should be gone"
    );
}

#[test]
fn an_unreadable_restart_failure_is_removed() {
    let (_temp, run_dir) = run_dir();
    let path = run_dir.join("restart-failure.json");
    std::fs::write(&path, "not json").expect("writing the record should succeed");

    assert_eq!(RestartFailure::take(&run_dir), None);
    assert!(
        !path.exists(),
        "a record that cannot be read should be removed"
    );
}
