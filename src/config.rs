use std::{env, path::PathBuf};

use anyhow::{Context, Result, ensure};
use tracing::Level;

pub struct Config {
    pub data_dir: PathBuf,
    pub log_level: Level,
}

impl Config {
    pub fn from_env() -> Result<Self> {
        let data_dir = env::var_os("TIMETABLE_DATA_DIR").unwrap_or_else(|| "rust-data".into());
        ensure!(!data_dir.is_empty(), "TIMETABLE_DATA_DIR cannot be empty");

        let log_level = match env::var("TIMETABLE_LOG_LEVEL") {
            Ok(level) => level.parse().context("invalid TIMETABLE_LOG_LEVEL")?,
            Err(env::VarError::NotPresent) => Level::INFO,
            Err(env::VarError::NotUnicode(_)) => anyhow::bail!("invalid TIMETABLE_LOG_LEVEL"),
        };
        Ok(Self {
            data_dir: data_dir.into(),
            log_level,
        })
    }
}
