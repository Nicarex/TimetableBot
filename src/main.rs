mod config;
mod database;
mod lesson;
mod schedule;
mod store;

use std::process::ExitCode;

use anyhow::{Result, bail, ensure};
use chrono::Datelike;
use config::Config;
use database::Database;
use schedule::Kind;
use store::Store;
use tracing::{error, info};

#[tokio::main]
async fn main() -> Result<ExitCode> {
    let config = Config::from_env()?;
    tracing_subscriber::fmt()
        .with_max_level(config.log_level)
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .init();

    info!(directory = ?config.data_dir, "Opening local storage");
    if let Err(err) = run(config).await {
        error!(error = ?err, "{}", if std::env::args_os().len()==1 {"Storage check failed"} else {"Command failed"});
        return Ok(ExitCode::FAILURE);
    }
    Ok(ExitCode::SUCCESS)
}

async fn run(config: Config) -> Result<()> {
    let db = Database::open(config.data_dir).await?;
    let store = Store::open(db).await?;
    let args: Vec<_> = std::env::args().skip(1).collect();
    match args.as_slice() {
        [] => info!(
            version = store.active.load().version,
            "Storage check passed"
        ),
        [cmd, message, count, files @ ..] if cmd == "import" && !files.is_empty() => {
            let changed = store
                .import(message.clone(), count.parse()?, files.to_vec())
                .await?;
            info!(
                changed,
                version = store.active.load().version,
                "Import complete"
            );
        }
        [cmd, entity, name, period, options @ ..] if cmd == "week" => {
            let kind = match entity.as_str() {
                "group" => Kind::Group,
                "teacher" => Kind::Teacher,
                _ => bail!("expected group or teacher"),
            };
            ensure!(
                matches!(period.as_str(), "current" | "next"),
                "expected current or next"
            );
            let (dates, time) = match options {
                [dates @ .., flag] if flag == "--no-time" => (dates, false),
                _ => (options, true),
            };
            let date = match dates {
                [] => schedule::today(),
                [date] => date.parse()?,
                _ => bail!("expected [YYYY-MM-DD] [--no-time]"),
            };
            ensure!((1..=9999).contains(&date.year()), "invalid year");
            let snapshot = store.active.load();
            ensure!(snapshot.version > 0, "no active schedule");
            println!(
                "{}",
                snapshot.answer(kind, name, date, period == "next", time)
            );
        }
        _ => bail!(
            "expected import MESSAGE ROWS FILE... or week group|teacher NAME current|next [YYYY-MM-DD] [--no-time]"
        ),
    }
    Ok(())
}

#[cfg(test)]
mod tests;
