use opentelemetry::trace::FutureExt;
use std::{fs, path::PathBuf, sync::Arc, time::Duration};

use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, TransactionBehavior};
use tokio::{sync::Mutex, task::spawn_blocking};

const APPLICATION_ID: i32 = 0x54544254; // TTBT
const SCHEMA_VERSION: i32 = 4;

pub struct Database(Arc<Mutex<Connection>>);

impl Database {
    pub async fn open(directory: PathBuf) -> Result<Self> {
        crate::telemetry::request("sqlite.open", async {
            spawn_blocking(move || {
                fs::create_dir_all(&directory).context("cannot create data directory")?;
                let mut conn = Connection::open(directory.join("timetablebot.db"))
                    .context("cannot open timetablebot.db")?;
                conn.busy_timeout(Duration::from_secs(5))?;
                conn.pragma_update(None, "foreign_keys", true)?;
                initialize(&mut conn)?;
                Ok(Self(Arc::new(Mutex::new(conn))))
            })
            .await?
        })
        .await
    }

    pub async fn run<T, F>(&self, operation: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&mut Connection) -> Result<T> + Send + 'static,
    {
        // Wait asynchronously before occupying a blocking thread.
        let mut conn = self
            .0
            .clone()
            .lock_owned()
            .with_context(crate::telemetry::child("sqlite.wait"))
            .await;
        let parent = crate::telemetry::current();
        spawn_blocking(move || {
            let _parent = parent.attach();
            let _span = crate::telemetry::child("sqlite.execute").attach();
            let result = operation(&mut conn);
            if result.is_err() {
                crate::telemetry::failed();
            }
            result
        })
        .await?
    }
}

pub(crate) fn check_current(conn: &Connection) -> Result<()> {
    let id: i32 = conn.pragma_query_value(None, "application_id", |row| row.get(0))?;
    let version: i32 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
    ensure!(
        id == APPLICATION_ID && version == SCHEMA_VERSION,
        "expected current Rust database"
    );
    Ok(())
}

fn initialize(conn: &mut Connection) -> Result<()> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let id: i32 = tx.pragma_query_value(None, "application_id", |row| row.get(0))?;
    let version: i32 = tx.pragma_query_value(None, "user_version", |row| row.get(0))?;
    if id == 0 && version == 0 {
        ensure!(
            !tx.prepare("SELECT 1 FROM sqlite_schema")?.exists([])?,
            "refusing to initialize a nonempty database"
        );
        tx.pragma_update(None, "application_id", APPLICATION_ID)?;
    } else {
        ensure!(id == APPLICATION_ID, "unexpected SQLite application ID");
        ensure!(
            (1..=SCHEMA_VERSION).contains(&version),
            "unsupported schema version {version}"
        );
    }
    if version < 2 {
        tx.execute_batch(include_str!("schema.sql"))?;
    }
    if version < 3 {
        tx.execute_batch(include_str!("subscriptions.sql"))?;
    }
    if version < 4 {
        tx.execute_batch(include_str!("queue.sql"))?;
        tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
    }
    // Additive metadata for existing schema-4 installations.
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS csv_inbox (
            mailbox TEXT NOT NULL, validity INTEGER NOT NULL, uid INTEGER NOT NULL,
            PRIMARY KEY (mailbox, validity)
        )",
    )?;
    tx.commit()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[tokio::test]
    async fn reopens_with_data_and_foreign_keys() -> Result<()> {
        let dir = tempdir()?;
        let db = Database::open(dir.path().into()).await?;
        db.run(|conn| {
            conn.execute_batch(
                "CREATE TABLE sample(id INTEGER PRIMARY KEY);
                                INSERT INTO sample VALUES (42);",
            )?;
            Ok(())
        })
        .await?;
        drop(db);

        let db = Database::open(dir.path().into()).await?;
        db.run(|conn| {
            assert!(
                conn.prepare("SELECT 1 FROM sample WHERE id = 42")?
                    .exists([])?
            );
            assert!(conn.pragma_query_value(None, "foreign_keys", |row| row.get::<_, bool>(0))?);
            Ok(())
        })
        .await
    }

    #[tokio::test]
    async fn leaves_unrecognized_database_untouched() -> Result<()> {
        let dir = tempdir()?;
        let conn = Connection::open(dir.path().join("timetablebot.db"))?;
        conn.execute_batch("CREATE TABLE unrelated(id INTEGER)")?;
        assert!(Database::open(dir.path().into()).await.is_err());
        assert_eq!(
            conn.pragma_query_value(None, "application_id", |r| r.get::<_, i32>(0))?,
            0
        );
        assert!(
            conn.prepare("SELECT 1 FROM sqlite_schema WHERE name='unrelated'")?
                .exists([])?
        );
        Ok(())
    }

    #[tokio::test]
    async fn refuses_newer_schema_without_downgrade() -> Result<()> {
        let dir = tempdir()?;
        let conn = Connection::open(dir.path().join("timetablebot.db"))?;
        conn.pragma_update(None, "application_id", APPLICATION_ID)?;
        conn.pragma_update(None, "user_version", SCHEMA_VERSION + 1)?;
        assert!(Database::open(dir.path().into()).await.is_err());
        assert_eq!(
            conn.pragma_query_value(None, "user_version", |r| r.get::<_, i32>(0))?,
            SCHEMA_VERSION + 1
        );
        Ok(())
    }
}
