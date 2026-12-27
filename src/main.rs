mod config;
mod database;

use std::process::ExitCode;

use anyhow::Result;
use config::Config;
use database::Database;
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
    if let Err(err) = check_storage(config).await {
        error!(error = ?err, "Storage check failed");
        return Ok(ExitCode::FAILURE);
    }
    Ok(ExitCode::SUCCESS)
}

async fn check_storage(config: Config) -> Result<()> {
    let db = Database::open(config.data_dir).await?;
    let version = db
        .run(|conn| {
            Ok(conn.query_row("SELECT sqlite_version()", [], |row| row.get::<_, String>(0))?)
        })
        .await?;
    info!(sqlite_version = %version, "Storage check passed");
    Ok(())
}
