use std::sync::Arc;

use anyhow::{Result, ensure};
use arc_swap::ArcSwap;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

use crate::{
    database::Database,
    lesson::{self, Lesson},
    schedule::{self, Key, Snapshot},
};

#[derive(Clone)]
pub(crate) struct CsvInbox {
    pub mailbox: String,
    pub validity: u32,
}

impl CsvInbox {
    pub async fn last_uid(self, db: &Database) -> Result<u32> {
        db.run(move |conn| {
            Ok(conn.query_row(
                "SELECT coalesce(max(uid),0) FROM csv_inbox WHERE mailbox=? AND validity=?",
                params![self.mailbox, self.validity],
                |row| row.get(0),
            )?)
        })
        .await
    }
}

pub struct Store {
    pub db: Database,
    pub active: Arc<ArcSwap<Snapshot>>,
    imports: tokio::sync::Mutex<()>,
}

impl Store {
    pub async fn open(db: Database) -> Result<Self> {
        let snapshot = db
            .run(|conn| crate::telemetry::sync("schedule.restore", || restore(conn)))
            .await?;
        Ok(Self {
            db,
            active: Arc::new(ArcSwap::from_pointee(snapshot)),
            imports: tokio::sync::Mutex::new(()),
        })
    }

    pub async fn import(
        &self,
        message: String,
        expected: usize,
        files: Vec<String>,
    ) -> Result<bool> {
        self.import_snapshot(message, Some(expected), files, schedule::now(), None)
            .await
    }

    pub(crate) async fn import_on(
        &self,
        message: String,
        expected: impl Into<Option<usize>>,
        files: Vec<String>,
        date: chrono::NaiveDate,
    ) -> Result<bool> {
        self.import_snapshot(message, expected.into(), files, date.into(), None)
            .await
    }

    pub(crate) async fn import_snapshot(
        &self,
        message: String,
        expected: Option<usize>,
        files: Vec<String>,
        at: chrono::NaiveDateTime,
        source: Option<(CsvInbox, u32)>,
    ) -> Result<bool> {
        ensure!(!message.trim().is_empty(), "empty message ID");
        // Serialize only imports. Readers and subscription changes remain free
        // to use the database throughout CSV validation and indexing.
        let _import = self.imports.lock().await;
        let active = self.active.clone();
        let preflight_message = message.clone();
        let preflight_source = source.clone();
        let Some(previous) = self
            .db
            .run(move |conn| {
                // Load under the connection lock in case an earlier cancelled
                // caller left a blocking commit/publication still in progress.
                let previous = active.load_full();
                ensure!(
                    active_id(conn)? == previous.version,
                    "storage changed externally, restart required"
                );
                if recorded(conn, &preflight_message)? {
                    return Ok(None);
                }
                if let Some((inbox, uid)) = preflight_source
                    && conn
                        .prepare(
                            "SELECT 1 FROM csv_inbox WHERE mailbox=? AND validity=? AND uid>=?",
                        )?
                        .exists(params![inbox.mailbox, inbox.validity, uid])?
                {
                    return Ok(None);
                }
                Ok(Some(previous))
            })
            .await?
        else {
            return Ok(false);
        };

        let date = at.date();
        let (previous, prepared) = crate::telemetry::blocking("schedule.prepare", move || {
            let (rows, order) =
                crate::telemetry::sync("csv.parse", || lesson::read(&files, expected))?;
            let (rows, order) = previous.merge_export(rows, order);
            if crate::telemetry::measure("schedule.compare", || rows == previous.lessons) {
                return Ok((previous, None));
            }
            let changes = if previous.version == 0 {
                Default::default()
            } else {
                crate::telemetry::measure("schedule.diff", || {
                    schedule::changes(&previous.lessons, &rows)
                })
            };
            let positions = serde_json::to_string(&order)?;
            // SQLite assigns the actual version in save(), before enqueue.
            let snapshot = crate::telemetry::measure("schedule.index", || {
                Snapshot::build(0, rows, order, date)
            });
            let notices = crate::telemetry::measure("notifications.prepare", || {
                crate::queue::Notices::prepare(&previous, &snapshot, &changes, at)
            });
            Ok((previous, Some((snapshot, positions, changes, notices))))
        })
        .await?;

        let active = self.active.clone();
        self.db
            .run(move |conn| {
                let tx = crate::telemetry::sync("sqlite.begin", || {
                    conn.transaction_with_behavior(TransactionBehavior::Immediate)
                })?;
                let check = crate::telemetry::child("import.check").attach();
                ensure!(
                    active_id(&tx)? == previous.version
                        && active.load().version == previous.version,
                    "storage changed externally, restart required"
                );
                if recorded(&tx, &message)? {
                    return Ok(false);
                }
                // Advance only for a new Message-ID. Validation failures roll back
                // the cursor, while an identical full export still supersedes older mail.
                if let Some((inbox, uid)) = source {
                    let advanced = tx.execute(
                        "INSERT INTO csv_inbox(mailbox,validity,uid) VALUES (?,?,?)
                         ON CONFLICT(mailbox,validity) DO UPDATE SET uid=excluded.uid
                         WHERE excluded.uid > csv_inbox.uid",
                        params![inbox.mailbox, inbox.validity, uid],
                    )?;
                    if advanced == 0 {
                        return Ok(false);
                    }
                }
                drop(check);
                let Some((mut snapshot, positions, changes, notices)) = prepared else {
                    tx.execute(
                        "INSERT INTO receipts VALUES (?,?)",
                        params![message, previous.version],
                    )?;
                    crate::telemetry::sync("sqlite.commit", || tx.commit())?;
                    return Ok(false);
                };
                let id = crate::telemetry::sync("schedule.save", || save(&tx, &snapshot.lessons))?;
                snapshot.version = id;
                crate::telemetry::number("schedule_version", id);
                if !changes.is_empty() {
                    let _span = crate::telemetry::child("schedule.changes_save").attach();
                    let mut insert = tx.prepare("INSERT INTO schedule_changes VALUES (?,?,?,?)")?;
                    for Key(kind, name, week) in changes {
                        insert.execute(params![id, kind.label(), name, week])?;
                    }
                }
                let order_span = crate::telemetry::child("schedule.order_save").attach();
                // An additive table keeps schema 4 readable by earlier binaries.
                tx.execute_batch(
                    "CREATE TABLE IF NOT EXISTS active_order (
                    version INTEGER PRIMARY KEY REFERENCES versions, positions TEXT NOT NULL);
                    DELETE FROM active_order;",
                )?;
                tx.execute(
                    "INSERT INTO active_order VALUES(?,?)",
                    params![id, positions],
                )?;
                drop(order_span);
                crate::telemetry::sync("notifications.enqueue", || {
                    crate::queue::enqueue(&tx, &notices, id, date)
                })?;
                let publish = crate::telemetry::child("schedule.activate").attach();
                tx.execute("INSERT INTO receipts VALUES (?,?)", params![message, id])?;
                tx.execute("INSERT OR REPLACE INTO active VALUES (1,?)", [id])?;
                drop(publish);
                crate::telemetry::sync("sqlite.commit", || tx.commit())?;
                crate::telemetry::measure("schedule.publish", || active.store(Arc::new(snapshot)));
                log_summary(conn, id);
                Ok(true)
            })
            .await
    }
}

fn log_summary(conn: &Connection, id: i64) {
    let _summary = crate::telemetry::child("notifications.summary").attach();
    // Reporting must not turn a committed import into a failed one.
    let Ok(mut query) = conn.prepare(
        "SELECT channel,count(*),count(DISTINCT user_id) FROM deliveries WHERE version=? GROUP BY channel",
    ) else {
        return;
    };
    if let Ok(rows) = query.query_map([id], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, i64>(2)?,
        ))
    }) {
        for (platform, messages, recipients) in rows.flatten() {
            tracing::info!(
                event = "notifications_queued",
                schedule_version = id,
                platform,
                messages,
                recipients,
                "Notifications queued"
            );
        }
    }
}

fn recorded(conn: &Connection, message: &str) -> Result<bool> {
    Ok(conn
        .prepare("SELECT 1 FROM receipts WHERE message_id=?")?
        .exists([message])?)
}

fn save(conn: &Connection, rows: &[Lesson]) -> Result<i64> {
    conn.execute(
        "INSERT INTO versions(row_count) VALUES (?)",
        [i64::try_from(rows.len())?],
    )?;
    let id = conn.last_insert_rowid();
    let mut insert = conn.prepare("INSERT INTO lessons VALUES (?,?,?,?,?,?,?,?,?,?,?)")?;
    for (i, r) in rows.iter().enumerate() {
        insert.execute(params![
            id,
            i64::try_from(i)?,
            r.day,
            r.slot,
            r.group,
            r.subgroup,
            r.teacher,
            r.kind,
            r.topic,
            r.subject,
            r.room
        ])?;
    }
    Ok(id)
}

fn active_id(conn: &Connection) -> Result<i64> {
    Ok(conn
        .query_row("SELECT version FROM active WHERE singleton=1", [], |row| {
            row.get(0)
        })
        .optional()?
        .unwrap_or(0))
}

pub(crate) fn restore(conn: &Connection) -> Result<Snapshot> {
    let read = crate::telemetry::child("schedule.rows").attach();
    let id = active_id(conn)?;
    if id == 0 {
        return Ok(Snapshot::default());
    }
    let expected: i64 =
        conn.query_row("SELECT row_count FROM versions WHERE id=?", [id], |row| {
            row.get(0)
        })?;
    let mut select = conn.prepare(
        "SELECT day,slot,group_id,subgroup,teacher,kind,topic,subject,room
        FROM lessons WHERE version=? ORDER BY ordinal",
    )?;
    let rows = select
        .query_map([id], |r| {
            Ok(Lesson {
                day: r.get(0)?,
                slot: r.get(1)?,
                group: r.get(2)?,
                subgroup: r.get(3)?,
                teacher: r.get(4)?,
                kind: r.get(5)?,
                topic: r.get(6)?,
                subject: r.get(7)?,
                room: r.get(8)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    ensure!(
        rows.len() == usize::try_from(expected)? && rows.is_sorted(),
        "invalid active snapshot"
    );
    drop(read);
    let ordering = crate::telemetry::child("schedule.order_load").attach();
    let saved: Option<String> = if conn.table_exists(None, "active_order")? {
        conn.query_row(
            "SELECT positions FROM active_order WHERE version=?",
            [id],
            |r| r.get(0),
        )
        .optional()?
    } else {
        None
    };
    let order = if let Some(json) = saved {
        let order: Vec<usize> = serde_json::from_str(&json)?;
        let mut seen = vec![false; rows.len()];
        ensure!(
            order.len() == rows.len()
                && order
                    .iter()
                    .all(|&i| i < seen.len() && !std::mem::replace(&mut seen[i], true)),
            "invalid lesson order"
        );
        order
    } else {
        (0..rows.len()).collect()
    };
    drop(ordering);
    Ok(crate::telemetry::measure("schedule.index", || {
        Snapshot::build(id, rows, order, schedule::today())
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn concurrent_imports_compare_against_the_last_commit() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::open(Database::open(dir.path().into()).await?).await?;
        let csv = include_str!("../integration/lessons.csv");
        let files = |name: &str, text: &str| -> Result<Vec<String>> {
            let path = dir.path().join(name);
            std::fs::write(&path, encoding_rs::WINDOWS_1251.encode(text).0)?;
            Ok(vec![path.display().to_string()])
        };
        let original = files("first.csv", csv)?;
        let changed = files("second.csv", &csv.replace("ауд. 21", "ауд. 22"))?;
        let (one, two) = tokio::join!(
            store.import("one".into(), 6, original),
            store.import("two".into(), 6, changed)
        );
        assert!(one? && two?);
        assert_eq!(store.active.load().version, 2);
        // A replay must not require the original temporary attachments.
        assert!(!store.import("one".into(), 6, vec![]).await?);
        store
            .db
            .run(|conn| {
                assert_eq!(active_id(conn)?, 2);
                let count: i64 = conn.query_row(
                    "SELECT count(*) FROM schedule_changes WHERE version=2",
                    [],
                    |row| row.get(0),
                )?;
                // One group and one teacher changed regardless of import order.
                assert_eq!(count, 2);
                Ok(())
            })
            .await
    }
}
