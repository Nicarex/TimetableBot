use std::process::Command;
use tempfile::tempdir;

fn bot() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_timetablebot"));
    command
        .env_remove("TIMETABLE_DATA_DIR")
        .env_remove("TIMETABLE_LOG_LEVEL");
    command
}

#[test]
fn default_startup_checks_local_storage() {
    let dir = tempdir().unwrap();
    let result = bot().current_dir(dir.path()).output().unwrap();
    assert!(result.status.success());
    assert!(dir.path().join("rust-data/timetablebot.db").is_file());
    assert!(String::from_utf8_lossy(&result.stderr).contains("Storage check passed"));
}

#[test]
fn custom_directory_and_log_level() {
    let dir = tempdir().unwrap();
    let result = bot()
        .current_dir(dir.path())
        .env("TIMETABLE_DATA_DIR", "custom")
        .env("TIMETABLE_LOG_LEVEL", "warn")
        .output()
        .unwrap();
    assert!(result.status.success());
    assert!(dir.path().join("custom/timetablebot.db").is_file());
    assert!(result.stderr.is_empty());
}

#[test]
fn invalid_config_fails_before_creating_storage() {
    for (name, value) in [
        ("TIMETABLE_LOG_LEVEL", "unknown"),
        ("TIMETABLE_DATA_DIR", ""),
    ] {
        let dir = tempdir().unwrap();
        let result = bot()
            .current_dir(dir.path())
            .env(name, value)
            .output()
            .unwrap();
        assert!(!result.status.success());
        assert!(String::from_utf8_lossy(&result.stderr).contains(name));
        assert!(dir.path().read_dir().unwrap().next().is_none());
    }
}

#[test]
fn storage_failure_is_logged_and_returns_failure() {
    let dir = tempdir().unwrap();
    std::fs::write(dir.path().join("rust-data"), "occupied").unwrap();
    let result = bot().current_dir(dir.path()).output().unwrap();
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("Storage check failed"));
}
