//! Host commands. Never initialize or migrate the live database here.
mod backup;
mod calendar;
mod github;
mod monitor;

use anyhow::{Context, Result, bail, ensure};
use rusqlite::{Connection, OpenFlags};
use serde_json::{Value, json};
use std::{
    fs,
    io::{self, Write},
    path::Path,
    process::Command,
    time::Duration,
};
use tempfile::NamedTempFile;

const ROOT: &str = "/opt/nomad/timebot-rust";
const DB: &str = "timetablebot.db";

fn reader(path: &Path) -> Result<Connection> {
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    db.pragma_update(None, "trusted_schema", false)?;
    Ok(db)
}

fn atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let dir = path.parent().context("missing parent")?;
    let mut tmp = NamedTempFile::new_in(dir)?;
    tmp.write_all(bytes)?;
    tmp.as_file().sync_all()?;
    tmp.persist(path)?;
    fs::File::open(dir)?.sync_all()?;
    Ok(())
}

fn checked_json(cmd: &mut Command) -> Result<Value> {
    let output = cmd.output()?;
    ensure!(output.status.success(), "external command failed");
    Ok(serde_json::from_slice(&output.stdout)?)
}

pub async fn run(args: &[String]) -> Result<()> {
    let root = Path::new(ROOT);
    match args {
        [cmd] if cmd == "backup-local" => crate::telemetry::sync("backup.local", || {
            let status = Command::new("/bin/bash")
                .arg(root.join("ops/backup.sh"))
                .status()?;
            tracing::info!(
                event = "backup",
                success = status.success(),
                "Local backup finished"
            );
            ensure!(status.success(), "local backup failed");
            Ok(())
        }),
        [cmd] if cmd == "agent" => match std::env::var("SSH_ORIGINAL_COMMAND").as_deref() {
            Ok("snapshot") => crate::telemetry::sync("backup.stream", || {
                backup::stream(&root.join("data").join(DB))
            }),
            Ok("status") => crate::telemetry::request("monitor.status", monitor::status()).await,
            _ => bail!("unsupported agent command"),
        },
        [cmd, dir] if cmd == "backup" => {
            crate::telemetry::sync("backup.receive", || backup::receive(Path::new(dir)))
        }
        [cmd, dir] if cmd == "monitor" => {
            crate::telemetry::sync("monitor.check", || monitor::monitor(Path::new(dir)))
        }
        [cmd, file, dir] if cmd == "restore" => crate::telemetry::sync("backup.restore", || {
            backup::restore(Path::new(file), Path::new(dir))
        }),
        [cmd, base, rust, dir] if cmd == "rollback" => {
            crate::telemetry::sync("backup.rollback", || {
                backup::rollback(Path::new(base), Path::new(rust), Path::new(dir))
            })
        }
        [cmd] if cmd == "links" => calendar::run(root, true, true).await,
        [cmd] if cmd == "refresh" => calendar::run(root, false, false).await,
        [cmd, flag] if cmd == "refresh" && flag == "--publish" => {
            calendar::run(root, false, true).await
        }
        _ => bail!(
            "ops links | refresh [--publish] | agent | backup-local | backup DIR | restore FILE NEW_DIR | monitor DIR | rollback BASELINE RUST_DB NEW_DIR"
        ),
    }
}
