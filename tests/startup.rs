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

#[test]
fn import_then_query_from_another_process() {
    let dir = tempdir().unwrap();
    let (csv, _, _) = encoding_rs::WINDOWS_1251.encode(include_str!("../integration/lessons.csv"));
    std::fs::write(dir.path().join("input.csv"), csv).unwrap();
    let imported = bot()
        .current_dir(dir.path())
        .args(["import", "test-id", "6", "input.csv"])
        .output()
        .unwrap();
    assert!(imported.status.success(), "{:?}", imported.stderr);
    let result = bot()
        .current_dir(dir.path())
        .args(["week", "group", "А101", "next", "2024-02-07", "--no-time"])
        .output()
        .unwrap();
    assert!(result.status.success());
    let text = String::from_utf8(result.stdout).unwrap();
    assert!(text.contains("3. (ГК) Алгебра"));
}

#[test]
fn user_commands_persist_between_processes() {
    let dir = tempdir().unwrap();
    let (csv, _, _) = encoding_rs::WINDOWS_1251.encode(include_str!("../integration/lessons.csv"));
    std::fs::write(dir.path().join("input.csv"), csv).unwrap();
    let run = |args: &[&str]| {
        let result = bot().current_dir(dir.path()).args(args).output().unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        String::from_utf8(result.stdout).unwrap()
    };
    run(&["import", "fixture", "6", "input.csv"]);
    run(&["user", "telegram", "1", "subscribe", "А101 Петров П.П."]);
    run(&["user", "telegram", "1", "time", "off"]);
    let text = run(&["user", "telegram", "1", "week", "current", "2024-02-07"]);
    assert_eq!(text.matches("Cut\n").count(), 2);
    assert!(!text.contains("09:00"));
    assert!(
        run(&["user", "telegram", "1", "workload", "next", "2024-02-07"]).contains("март - 2 ч.")
    );
    assert_eq!(
        run(&["user", "telegram", "2", "settings"]),
        "Для вас нет сохраненных параметров\n"
    );
    run(&["user", "telegram", "1", "clear"]);
    assert!(run(&["user", "telegram", "1", "settings"]).starts_with("Нет сохраненных групп"));
}

#[test]
fn simulate_queue_across_processes() {
    let dir = tempdir().unwrap();
    let run = |args: &[&str]| {
        let result = bot().current_dir(dir.path()).args(args).output().unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        String::from_utf8(result.stdout).unwrap()
    };
    // Tomorrow is always in the notification window, even after the last lesson.
    let date =
        (chrono::Utc::now() + chrono::TimeDelta::hours(3)).date_naive() + chrono::Days::new(1);
    for (id, subject) in [("one", "Math"), ("two", "Physics")] {
        let csv = format!(
            "Group;Date;Les;Subg;Name;Subj_type;Themas;Subject;Aud\nA101;{};1;0;Smith;L;;{subject}; room\n",
            date.format("%-d-%m-%Y")
        );
        std::fs::write(dir.path().join("input.csv"), csv).unwrap();
        run(&["import", id, "1", "input.csv"]);
        if id == "one" {
            run(&["user", "telegram", "1", "subscribe", "A101"]);
        }
    }
    assert_eq!(run(&["queue", "status"]), "telegram pending 2\n");
    assert!(run(&["queue", "simulate"]).contains("для группы A101"));
    run(&["import", "two", "1", "input.csv"]);
    let rest = run(&["queue", "simulate", "all"]);
    assert!(rest.contains("Physics") && !rest.contains("Изменения"));
    assert_eq!(run(&["queue", "status"]), "telegram done 2\n");
}

#[test]
fn serve_requires_all_credentials_before_polling() {
    let dir = tempdir().unwrap();
    let result = bot()
        .current_dir(dir.path())
        .arg("serve")
        .env("TELEGRAM_TOKEN", "synthetic-only")
        .env_remove("VK_TOKEN")
        .env("TIMETABLE_LOG_LEVEL", "trace")
        .output()
        .unwrap();
    assert!(!result.status.success());
    let log = String::from_utf8_lossy(&result.stderr);
    assert!(log.contains("missing VK_TOKEN"));
    assert!(!log.contains("synthetic-only"));
}
