use anyhow::Result;
use rusqlite::Connection;
use std::{
    fs,
    io::Write,
    process::{Command, Output, Stdio},
};
use tempfile::{TempDir, tempdir};

struct Fixture(TempDir);

impl Fixture {
    fn new() -> Result<Self> {
        let dir = tempdir()?;
        let conn = Connection::open(dir.path().join("source.db"))?;
        conn.execute_batch("
 CREATE TABLE users(id INTEGER,platform TEXT,platform_id TEXT,notification INTEGER,lesson_time INTEGER);
 CREATE TABLE user_groups(user_id INTEGER,group_id TEXT);
 CREATE TABLE user_teachers(user_id INTEGER,teacher TEXT);
 INSERT INTO users VALUES (71,'telegram','-42',0,1),(29,'vk_chat','42',1,0),(96,'vk_user','42',0,0);
 INSERT INTO user_groups VALUES(71,'Архив'),(29,'А101');
 INSERT INTO user_teachers VALUES(29,'Петров П.П.');
 ")?;
        Ok(Self(dir))
    }

    fn bot(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_timetablebot"));
        cmd.current_dir(self.0.path())
            .env("TIMETABLE_DATA_DIR", "dest")
            .env_remove("TIMETABLE_LOG_LEVEL");
        cmd
    }
    fn migrate(&self, apply: bool) -> Output {
        let mut cmd = self.bot();
        cmd.args(["migrate-users", "source.db"]);
        if apply {
            cmd.arg("--apply");
        }
        cmd.output().unwrap()
    }
    fn target(&self) -> Connection {
        Connection::open(self.0.path().join("dest/timetablebot.db")).unwrap()
    }
}

#[test]
fn preview_apply_verify_and_replay() -> Result<()> {
    let f = Fixture::new()?;
    let path = f.0.path().join("source.db");
    let before = fs::read(&path)?;
    let preview = f.migrate(false);
    assert!(preview.status.success());
    assert_eq!(
        preview.stdout,
        b"would-import users=3 groups=2 teachers=1\n"
    );
    assert!(!f.0.path().join("dest").exists());
    assert!(f.migrate(true).status.success());
    for write in [false, true] {
        let result = f.migrate(write);
        assert!(result.status.success());
        assert_eq!(result.stdout, b"unchanged users=3 groups=2 teachers=1\n");
    }
    assert_eq!(before, fs::read(path)?);
    let conn = f.target();
    let mut q = conn.prepare(
        "SELECT platform,platform_id,notification,lesson_time,coalesce(name,'')
         FROM users LEFT JOIN subscriptions ON users.id=user_id ORDER BY platform,entity",
    )?;
    let rows = q
        .query_map([], |r| {
            Ok(format!(
                "{} {} {} {} {}",
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, String>(4)?
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    assert_eq!(
        rows,
        [
            "telegram -42 0 1 Архив",
            "vk_chat 42 1 0 А101",
            "vk_chat 42 1 0 Петров П.П.",
            "vk_user 42 0 0 "
        ]
    );
    assert!(!conn.prepare("SELECT 1 FROM deliveries")?.exists([])?);
    Ok(())
}

#[test]
fn preserves_destination_changes_and_queue() -> Result<()> {
    let f = Fixture::new()?;
    assert!(f.migrate(true).status.success());
    let conn = f.target();
    conn.execute_batch("UPDATE users SET notification=0 WHERE platform='vk_chat';
 INSERT INTO versions(row_count) VALUES(1);
 INSERT INTO deliveries(version,user_id,part,channel,body) SELECT 1,id,0,'telegram','unchanged' FROM users WHERE platform='telegram'")?;
    for write in [false, true] {
        assert!(!f.migrate(write).status.success())
    }
    assert!(
        conn.prepare("SELECT 1 FROM users WHERE platform='vk_chat' AND notification=0")?
            .exists([])?
    );
    assert!(
        conn.prepare("SELECT 1 FROM deliveries WHERE state='pending' AND body='unchanged'")?
            .exists([])?
    );
    Ok(())
}

#[test]
fn refuses_invalid_source_without_creating_target() -> Result<()> {
    for sql in [
        "UPDATE users SET platform='unsupported'",
        "UPDATE users SET platform_id=' '",
        "UPDATE users SET notification=2",
        "UPDATE users SET lesson_time=NULL",
        "INSERT INTO users VALUES(100,'telegram','-42',1,1)",
        "INSERT INTO user_groups VALUES(71,'Архив')",
        "INSERT INTO user_teachers VALUES(111,'unknown')",
        "UPDATE user_groups SET group_id=''",
        "DROP TABLE user_groups",
        "CREATE TABLE telegram(id INTEGER)",
    ] {
        let f = Fixture::new()?;
        Connection::open(f.0.path().join("source.db"))?.execute_batch(sql)?;
        assert!(!f.migrate(true).status.success(), "{sql}");
        assert!(!f.0.path().join("dest").exists());
    }
    Ok(())
}

#[test]
fn late_subscription_error_rolls_back_all_profiles() -> Result<()> {
    let f = Fixture::new()?;
    assert!(f.bot().output()?.status.success());
    let conn = f.target();
    conn.execute_batch("CREATE TRIGGER fail_insert BEFORE INSERT ON subscriptions WHEN NEW.entity='teacher' BEGIN SELECT RAISE(ABORT,'test failure'); END;")?;
    assert!(!f.migrate(true).status.success());
    for table in ["users", "subscriptions", "deliveries"] {
        assert!(
            !conn
                .prepare(&format!("SELECT 1 FROM {table}"))?
                .exists([])?
        )
    }
    conn.execute_batch("DROP TRIGGER fail_insert")?;
    assert!(f.migrate(true).status.success());
    Ok(())
}

#[test]
fn shadow_rejects_mismatches_and_incomplete_references() -> Result<()> {
    let f = Fixture::new()?;
    let source = Connection::open(f.0.path().join("source.db"))?;
    source.execute_batch(
        "DELETE FROM user_groups;DELETE FROM user_teachers;DELETE FROM users WHERE id!=71",
    )?;
    fs::write(
        f.0.path().join("input.csv"),
        encoding_rs::WINDOWS_1251
            .encode(include_str!("../integration/lessons.csv"))
            .0,
    )?;
    let line = "[\"telegram\",\"-42\",[\"private-text\",\"\",\"\",\"\",\"\"]]\n";
    for input in [
        String::new(),
        line.to_string(),
        line.repeat(2),
        line.replace("-42", "-33"),
    ] {
        let mut child = f
            .bot()
            .args(["shadow", "source.db", "2024-02-07", "6", "input.csv"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        child.stdin.take().unwrap().write_all(input.as_bytes())?;
        let out = child.wait_with_output()?;
        assert!(!out.status.success());
        if input == line {
            assert_eq!(out.stdout,b"profiles=1 comparisons=5 mismatched_profiles=1 settings=1 week=1 next_week=1 workload=1 next_workload=1\n");
        } else {
            assert!(out.stdout.is_empty())
        }
        assert!(!String::from_utf8_lossy(&out.stderr).contains("private-text"));
        assert!(!f.0.path().join("dest").exists());
    }
    Ok(())
}
