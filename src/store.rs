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
}

impl Store {
    pub async fn open(db: Database) -> Result<Self> {
        let snapshot = db
            .run(|conn| crate::telemetry::sync("schedule.restore", || restore(conn)))
            .await?;
        Ok(Self {
            db,
            active: Arc::new(ArcSwap::from_pointee(snapshot)),
        })
    }

    pub async fn import(
        &self,
        message: String,
        expected: usize,
        files: Vec<String>,
    ) -> Result<bool> {
        self.import_on(message, expected, files, schedule::today())
            .await
    }

    pub(crate) async fn import_on(
        &self,
        message: String,
        expected: impl Into<Option<usize>>,
        files: Vec<String>,
        date: chrono::NaiveDate,
    ) -> Result<bool> {
        self.import_snapshot(message, expected.into(), files, date, None)
            .await
    }

    pub(crate) async fn import_snapshot(
        &self,
        message: String,
        expected: Option<usize>,
        files: Vec<String>,
        date: chrono::NaiveDate,
        source: Option<(CsvInbox, u32)>,
    ) -> Result<bool> {
        ensure!(!message.trim().is_empty(), "empty message ID");
        let active = self.active.clone();
        // Database::run serializes imports through publication, even on task cancellation.
        self.db
            .run(move |conn| {
                let tx = crate::telemetry::sync("sqlite.begin",||conn.transaction_with_behavior(TransactionBehavior::Immediate))?;
                let check = crate::telemetry::child("import.check").attach();
                let previous = active.load();
                ensure!(
                    active_id(&tx)? == previous.version,
                    "storage changed externally, restart required"
                );
                if tx
                    .prepare("SELECT 1 FROM receipts WHERE message_id=?")?
                    .exists([&message])?
                {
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
                let (rows, order) = match crate::telemetry::sync("csv.parse", || lesson::read(&files, expected)) {
                    Ok(data) => data,
                    Err(error) => {
                        crate::telemetry::measure("sqlite.rollback", || drop(tx));
                        return Err(error);
                    }
                };
                if crate::telemetry::measure("schedule.compare",||rows == previous.lessons) {
                    tx.execute(
                        "INSERT INTO receipts VALUES (?,?)",
                        params![message, previous.version],
                    )?;
                    crate::telemetry::sync("sqlite.commit",||tx.commit())?;
                    return Ok(false);
                }
                let id = crate::telemetry::sync("schedule.save",||save(&tx,&rows))?;
                crate::telemetry::number("schedule_version",id);
                if previous.version != 0 {
                    let _span = crate::telemetry::child("schedule.diff").attach();
                    let mut insert = tx.prepare("INSERT INTO schedule_changes VALUES (?,?,?,?)")?;
                    for Key(kind, name, week) in schedule::changes(&previous.lessons, &rows) {
                        insert.execute(params![id, kind.label(), name, week])?;
                    }
                }
                let order_span=crate::telemetry::child("schedule.order_save").attach();
                // An additive table keeps schema 4 readable by earlier binaries.
                tx.execute_batch(
                    "CREATE TABLE IF NOT EXISTS active_order (
                    version INTEGER PRIMARY KEY REFERENCES versions, positions TEXT NOT NULL);
                    DELETE FROM active_order;",
                )?;
                tx.execute(
                    "INSERT INTO active_order VALUES(?,?)",
                    params![id, serde_json::to_string(&order)?],
                )?;
                drop(order_span);
                let snapshot = {let _span = crate::telemetry::child("schedule.index").attach(); Snapshot::build(id, rows, order, date)};
                {
                    crate::telemetry::sync("notifications.enqueue",||crate::queue::enqueue(&tx, &previous, &snapshot, date))?;
                }
                let publish = crate::telemetry::child("schedule.activate").attach();
                tx.execute("INSERT INTO receipts VALUES (?,?)", params![message, id])?;
                tx.execute("INSERT OR REPLACE INTO active VALUES (1,?)", [id])?;
                drop(publish);
                crate::telemetry::sync("sqlite.commit",||tx.commit())?;
                crate::telemetry::measure("schedule.publish",||active.store(Arc::new(snapshot)));
                let _summary = crate::telemetry::child("notifications.summary").attach();
                // Reporting must not turn a committed import into a failed one.
                if let Ok(mut query) = conn.prepare(
                    "SELECT channel,count(*),count(DISTINCT user_id) FROM deliveries WHERE version=? GROUP BY channel"
                ) && let Ok(rows) = query.query_map([id], |r| Ok((r.get::<_,String>(0)?,r.get::<_,i64>(1)?,r.get::<_,i64>(2)?))) {
                    for (platform, messages, recipients) in rows.flatten() {
                        tracing::info!(event="notifications_queued", schedule_version=id, platform, messages, recipients, "Notifications queued");
                    }
                }
                Ok(true)
            })
            .await
    }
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
