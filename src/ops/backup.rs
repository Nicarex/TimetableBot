use super::*;
use std::os::unix::fs::DirBuilderExt;

pub(super) fn ssh(seconds: &str) -> Command {
    let mut cmd = Command::new("timeout");
    cmd.args([
        "-k",
        "5",
        seconds,
        "ssh",
        "-oBatchMode=yes",
        "-oStrictHostKeyChecking=yes",
        "-oConnectTimeout=10",
        "-oServerAliveInterval=15",
        "-oServerAliveCountMax=3",
        "timebot-backup",
    ]);
    cmd
}

fn verify(path: &Path) -> Result<()> {
    crate::telemetry::sync("backup.verify", || {
        let db = reader(path)?;
        crate::database::check_current(&db)?;
        ensure!(db.query_row("PRAGMA integrity_check", [], |r| r.get::<_, String>(0))? == "ok");
        ensure!(!db.prepare("PRAGMA foreign_key_check")?.exists([])?);
        ensure!(db.prepare("SELECT 1 FROM versions v JOIN active a ON v.id=a.version WHERE v.row_count=(SELECT count(*) FROM lessons WHERE version=v.id)")?.exists([])?,"incomplete snapshot");
        for table in [
            "users",
            "subscriptions",
            "deliveries",
            "receipts",
            "channels",
        ] {
            db.prepare(&format!("SELECT 1 FROM {table} LIMIT 1"))?;
        }
        Ok(())
    })
}

fn copy(src: &Path, dst: &Path) -> Result<()> {
    crate::telemetry::sync("sqlite.backup", || {
        fs::File::create_new(dst)?;
        reader(src)?.backup(rusqlite::MAIN_DB, dst, rusqlite::backup::NO_PROGRESS)?;
        let db = Connection::open(dst)?;
        db.pragma_update(None, "journal_mode", "DELETE")?;
        drop(db);
        fs::File::open(dst)?.sync_all()?;
        Ok(())
    })
}

pub(super) fn stream(src: &Path) -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join(DB);
    copy(src, &path)?;
    verify(&path)?;
    crate::telemetry::sync("backup.write", || {
        io::copy(&mut fs::File::open(path)?, &mut io::stdout().lock())
    })?;
    Ok(())
}

pub(super) fn private(dir: &Path) -> Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    Ok(())
}

pub(super) fn receive(dir: &Path) -> Result<()> {
    private(dir)?;
    let tmp = NamedTempFile::new_in(dir)?;
    crate::telemetry::sync("ssh.snapshot", || -> Result<()> {
        ensure!(
            ssh("900")
                .arg("snapshot")
                .stdout(tmp.reopen()?)
                .status()?
                .success(),
            "snapshot failed"
        );
        Ok(())
    })?;
    crate::telemetry::sync("backup.sync", || tmp.as_file().sync_all())?;
    verify(tmp.path())?;
    tmp.persist_noclobber(dir.join(chrono::Utc::now().format("%Y%m%dT%H%M%SZ.db").to_string()))?;
    fs::File::open(dir)?.sync_all()?;
    Ok(())
}

fn fresh(dir: &Path, write: impl FnOnce() -> Result<()>) -> Result<()> {
    fs::DirBuilder::new().mode(0o700).create(dir)?;
    let result = write();
    if result.is_err() {
        fs::remove_dir_all(dir)?;
    }
    result
}

pub(super) fn restore(source: &Path, dir: &Path) -> Result<()> {
    fresh(dir, || {
        let dst = dir.join(DB);
        copy(source, &dst)?;
        verify(&dst)
    })
}

pub(super) fn rollback(base: &Path, rust: &Path, dir: &Path) -> Result<()> {
    fresh(dir, || {
        let tmp = tempfile::tempdir_in(dir)?;
        let frozen = tmp.path().join(DB);
        copy(rust, &frozen)?;
        verify(&frozen)?;
        let path = dir.join("user_settings.db");
        copy(base, &path)?;
        let mut dest = Connection::open(&path)?;
        dest.pragma_update(None, "trusted_schema", false)?;
        dest.pragma_update(None, "foreign_keys", true)?;
        dest.execute(
            "ATTACH DATABASE ? AS rust",
            [frozen.to_str().context("invalid path")?],
        )?;
        let tx = dest.transaction()?;
        ensure!(
            !tx.prepare(
                "SELECT 1 FROM rust.deliveries WHERE state IN ('pending','leased','failed')"
            )?
            .exists([])?,
            "reconcile outstanding deliveries"
        );
        ensure!(!tx.prepare("SELECT 1 FROM main.users p WHERE NOT EXISTS (SELECT 1 FROM rust.users r WHERE r.platform=p.platform AND r.platform_id=p.platform_id)")?.exists([])?,"missing profiles");
        tx.execute_batch("INSERT INTO main.users(platform,platform_id,notification,lesson_time)
            SELECT platform,platform_id,notification,lesson_time FROM rust.users WHERE true
            ON CONFLICT(platform,platform_id) DO UPDATE SET notification=excluded.notification,lesson_time=excluded.lesson_time")?;
        for (table, field, kind) in [
            ("user_groups", "group_id", "group"),
            ("user_teachers", "teacher", "teacher"),
        ] {
            tx.execute(&format!("DELETE FROM main.{table}"), [])?;
            tx.execute(&format!("INSERT INTO main.{table}(user_id,{field})
            SELECT p.id,s.name FROM rust.subscriptions s JOIN rust.users r ON r.id=s.user_id
            JOIN main.users p ON p.platform=r.platform AND p.platform_id=r.platform_id WHERE s.entity=?"),[kind])?;
        }
        ensure!(!tx.prepare("PRAGMA main.foreign_key_check")?.exists([])?);
        tx.commit()?;
        drop(dest);
        crate::migration::confirm_rollback(&reader(&frozen)?, &path)
    })
}

#[tokio::test]
async fn backup_live_wal_and_rollback_preserve_profiles() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let store = crate::Store::open(crate::Database::open(root.to_owned()).await?).await?;
    let csv = root.join("input.csv");
    fs::write(
        &csv,
        encoding_rs::WINDOWS_1251
            .encode(include_str!("../../integration/lessons.csv"))
            .0,
    )?;
    store
        .import("initial".into(), 6, vec![csv.display().to_string()])
        .await?;
    store
        .user(
            "telegram",
            "123",
            crate::users::Command::Subscribe("А101".into()),
        )
        .await?;
    let dest = root.join("restore");
    restore(&root.join(DB), &dest)?;
    assert!(restore(&root.join(DB), &dest).is_err());
    let base = root.join("base.db");
    Connection::open(&base)?.execute_batch("
      CREATE TABLE users(id INTEGER PRIMARY KEY,platform TEXT,platform_id TEXT,notification INTEGER,lesson_time INTEGER, UNIQUE(platform,platform_id));
      CREATE TABLE user_groups(user_id INTEGER,group_id TEXT);
      CREATE TABLE user_teachers(user_id INTEGER,teacher TEXT);
      INSERT INTO users VALUES (42,'telegram','123',0,0);")?;
    let back = root.join("rollback");
    rollback(&base, &dest.join(DB), &back)?;
    let legacy = reader(&back.join("user_settings.db"))?;
    assert!(
        legacy
            .prepare("SELECT 1 FROM user_groups WHERE user_id=42 AND group_id='А101'")?
            .exists([])?
    );
    let broken = root.join("broken");
    assert!(restore(&base, &broken).is_err());
    assert!(!broken.exists());
    Connection::open(dest.join(DB))?.execute_batch("INSERT INTO deliveries(version,user_id,part,channel,body) SELECT 1,id,0,'telegram','test' FROM users")?;
    assert!(rollback(&base, &dest.join(DB), &broken).is_err());
    assert!(!broken.exists());
    Ok(())
}
