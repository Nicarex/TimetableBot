mod adapters;
mod config;
mod database;
mod export;
mod lesson;
mod migration;
mod ops;
mod queue;
mod schedule;
mod store;
mod telemetry;
mod users;

use std::process::ExitCode;

use anyhow::{Result, bail, ensure};
use chrono::{Datelike, NaiveDate};
use config::Config;
use database::Database;
use export::{Report, Selection};
use schedule::Kind;
use store::Store;
use tracing::{error, info};
use users::Command;

#[tokio::main]
async fn main() -> Result<ExitCode> {
    let config = Config::from_env()?;
    tracing_subscriber::fmt()
        .json()
        .flatten_event(true)
        .with_target(false)
        // HTTP and gateway traces may contain credentials or message bodies.
        .with_env_filter(tracing_subscriber::EnvFilter::new(format!(
            "timetablebot={}",
            config.log_level
        )))
        .with_writer(telemetry::Log::default)
        .with_ansi(false)
        .init();

    let provider = telemetry::init().unwrap_or_else(|_| {
        tracing::warn!("Tracing exporter unavailable");
        None
    });
    let result = match std::env::args().nth(1).as_deref() {
        Some("serve") if std::env::args().len() == 2 => adapters::serve(config.data_dir).await,
        Some("ops")
            if matches!(
                std::env::args().nth(2).as_deref(),
                Some("links" | "refresh")
            ) =>
        {
            run(config).await
        }
        Some("ops") => telemetry::request("ops.request", run(config)).await,
        _ => telemetry::request("cli.request", run(config)).await,
    };
    if let Some(provider) = provider {
        let _ = tokio::task::spawn_blocking(move || provider.shutdown()).await;
    }
    if let Err(err) = result {
        error!(error = ?err, "{}", if std::env::args_os().len()==1 {"Storage check failed"} else {"Command failed"});
        return Ok(ExitCode::FAILURE);
    }
    Ok(ExitCode::SUCCESS)
}

async fn run(config: Config) -> Result<()> {
    let args: Vec<_> = telemetry::measure("cli.arguments", || std::env::args().skip(1).collect());
    if let Some(cmd) = args.first() {
        // Never attach unrecognised argv or command parameters.
        match cmd.as_str() {
            "ops" | "compare-archive" | "shadow" | "migrate-users" | "announce" | "queue"
            | "import" | "ical-batch" | "excel" | "ical" | "user" | "week" => {
                telemetry::tag("command", cmd)
            }
            _ => {}
        }
    }
    match args.as_slice() {
        [cmd, rest @ ..] if cmd == "ops" => return ops::run(rest).await,
        [cmd, path, count] if cmd == "compare-archive" => {
            return telemetry::sync("archive.compare", || {
                migration::archive(path, count.parse()?)
            });
        }
        [cmd, path, options @ ..] if cmd == "migrate-users" => {
            ensure!(
                options.is_empty() || matches!(options,[flag] if flag=="--apply"),
                "expected migrate-users SOURCE [--apply]"
            );
            return migration::migrate(config.data_dir, path.into(), !options.is_empty()).await;
        }
        [cmd, path, date, count, files @ ..] if cmd == "shadow" && !files.is_empty() => {
            let (date, _) = period_date("current", std::slice::from_ref(date))?;
            return migration::shadow(path.into(), date, count.parse()?, files.to_vec()).await;
        }
        [cmd, ..] if matches!(cmd.as_str(), "migrate-users" | "shadow" | "compare-archive") => {
            bail!("expected migrate-users SOURCE [--apply] or shadow SOURCE DATE ROWS FILE...")
        }
        _ => {}
    }
    telemetry::measure(
        "cli.log_open",
        || info!(directory = ?config.data_dir, "Opening local storage"),
    );
    let db = Database::open(config.data_dir.clone()).await?;
    let store = Store::open(db).await?;
    let result = execute(config, &store, &args).await;
    // SQLite close and dropping a large in-memory snapshot can be expensive.
    telemetry::measure("storage.close", || drop(store));
    result
}

async fn execute(config: Config, store: &Store, args: &[String]) -> Result<()> {
    match args {
        [cmd, platform, id, path, flags @ ..] if cmd == "announce" => {
            ensure!(flags.is_empty() || matches!(flags,[flag] if flag=="--apply"));
            let apply = !flags.is_empty();
            let text = telemetry::sync("announcement.read", || std::fs::read_to_string(path))?;
            let platform = platform.clone();
            let id = id.clone();
            let count = store
                .db
                .run(move |db| queue::announce(db, &platform, &id, &text, apply))
                .await?;
            println!("recipients={count} applied={apply}");
        }

        [] => telemetry::measure("cli.log_check", || {
            info!(
                version = store.active.load().version,
                "Storage check passed"
            )
        }),
        [cmd, action] if cmd == "queue" && action == "status" => {
            print!("{}", store.db.status().await?)
        }
        [cmd, action, options @ ..] if cmd == "queue" && action == "simulate" => {
            use queue::Outcome;
            let outcome = match options {
                [] => Outcome::Delivered,
                [flag] if flag == "all" => Outcome::Delivered,
                [flag] if flag == "retry" => Outcome::Retry,
                [flag] if flag == "reject" => Outcome::Rejected,
                [flag, seconds] if flag == "limit" => Outcome::Limited(seconds.parse()?),
                _ => bail!("expected queue simulate [all|retry|reject|limit SECONDS]"),
            };
            let simulate = async |job: &queue::Message| {
                println!(
                    "simulation #{} attempt={} platform={} recipient={}\n{}",
                    job.id, job.attempt, job.platform, job.recipient, job.body
                );
                outcome
            };
            if matches!(options, [flag] if flag == "all") {
                store.db.drain(simulate).await?;
            } else if !store.db.dispatch_one(simulate).await? {
                println!("idle");
            }
        }
        [cmd, message, count, files @ ..] if cmd == "import" && !files.is_empty() => {
            let changed = store
                .import(message.clone(), count.parse()?, files.to_vec())
                .await?;
            telemetry::measure("cli.log_import", || {
                info!(
                    changed,
                    version = store.active.load().version,
                    "Import complete"
                )
            });
        }
        [cmd] if cmd == "ical-batch" => {
            let input: Vec<(String, String)> = telemetry::sync("cli.read_batch", || {
                serde_json::from_reader(std::io::stdin().lock())
            })?;
            let targets = input
                .into_iter()
                .map(|(kind, name)| {
                    ensure!(!name.trim().is_empty(), "empty calendar name");
                    Ok((parse_kind(&kind)?, name))
                })
                .collect::<Result<Vec<_>>>()?;
            let paths = store
                .export(config.data_dir, Selection::Batch(targets), Report::Calendar)
                .await?;
            telemetry::sync("cli.write_batch", || -> Result<()> {
                println!("{}", serde_json::to_string(&paths)?);
                Ok(())
            })?;
        }
        [cmd, entity, name, options @ ..] if matches!(cmd.as_str(), "excel" | "ical") => {
            let selection = Selection::One(parse_kind(entity)?, name.clone());
            let paths = store
                .export(config.data_dir, selection, parse_report(cmd, options)?)
                .await?;
            telemetry::measure("cli.write_files", || {
                for path in paths {
                    println!("{}", path.display());
                }
            });
        }
        [cmd, platform, id, action, options @ ..]
            if cmd == "user" && matches!(action.as_str(), "excel" | "ical") =>
        {
            let selection = Selection::Subscriptions(platform.clone(), id.clone());
            let paths = store
                .export(config.data_dir, selection, parse_report(action, options)?)
                .await?;
            telemetry::measure("cli.write_files", || {
                for path in paths {
                    println!("{}", path.display());
                }
            });
        }
        [cmd, platform, id, action, options @ ..] if cmd == "user" => {
            let command = match (action.as_str(), options) {
                ("subscribe", [request]) => Command::Subscribe(request.clone()),
                ("settings", []) => Command::Settings,
                ("clear", []) => Command::Clear,
                ("notifications" | "time", [value]) => {
                    let on = match value.as_str() {
                        "on" => true,
                        "off" => false,
                        _ => bail!("expected on or off"),
                    };
                    if action == "time" {
                        Command::LessonTime(on)
                    } else {
                        Command::Notifications(on)
                    }
                }
                ("week" | "workload", [period, dates @ ..]) => {
                    let (date, next) = period_date(period, dates)?;
                    if action == "week" {
                        Command::Week(date, next)
                    } else {
                        Command::Workload(date, next)
                    }
                }
                _ => bail!(
                    "expected subscribe TEXT, settings, clear, notifications|time on|off or week|workload current|next [YYYY-MM-DD]"
                ),
            };
            if let Some(reply) = store.user(platform, id, command).await? {
                telemetry::measure("cli.write_reply", || println!("{reply}"));
            }
        }
        [cmd, entity, name, period, options @ ..] if cmd == "week" => {
            let kind = parse_kind(entity)?;
            let (dates, time) = match options {
                [dates @ .., flag] if flag == "--no-time" => (dates, false),
                _ => (options, true),
            };
            let (date, next) = period_date(period, dates)?;
            let snapshot = store.active.load();
            ensure!(snapshot.version > 0, "no active schedule");
            let _guard = telemetry::child("schedule.render").attach();
            println!("{}", snapshot.answer(kind, name, date, next, time));
        }
        _ => bail!(
            "expected serve, excel|ical group|teacher NAME, ical-batch, queue status|simulate, user PLATFORM ID ACTION, import MESSAGE ROWS FILE... or week group|teacher NAME current|next [YYYY-MM-DD] [--no-time]"
        ),
    }
    Ok(())
}

fn parse_kind(entity: &str) -> Result<Kind> {
    match entity {
        "group" => Ok(Kind::Group),
        "teacher" => Ok(Kind::Teacher),
        _ => bail!("expected group or teacher"),
    }
}

fn parse_report(format: &str, options: &[String]) -> Result<Report> {
    match (format, options) {
        ("ical", []) => Ok(Report::Calendar),
        ("excel", [all]) if all == "all" => Ok(Report::Excel(None)),
        ("excel", [period, dates @ ..]) => {
            let (date, next) = period_date(period, dates)?;
            Ok(Report::Excel(Some(if next {
                date + chrono::Months::new(1)
            } else {
                date
            })))
        }
        _ => bail!("expected ical or excel all|current|next [YYYY-MM-DD]"),
    }
}

fn period_date(period: &str, dates: &[String]) -> Result<(NaiveDate, bool)> {
    ensure!(
        matches!(period, "current" | "next"),
        "expected current or next"
    );
    let date: NaiveDate = match dates {
        [] => schedule::today(),
        [date] => date.parse()?,
        _ => bail!("expected optional YYYY-MM-DD"),
    };
    ensure!((1..=9999).contains(&date.year()), "invalid year");
    Ok((date, period == "next"))
}

#[cfg(test)]
mod tests;
