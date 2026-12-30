use std::{
    collections::{BTreeSet, HashMap},
    fmt::Write,
    time::Duration,
};

use anyhow::Result;
use chrono::{Days, NaiveDate, Utc};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};

use crate::{
    database::Database,
    schedule::{self, Key, Kind, Snapshot},
};

pub struct Notices(HashMap<(Key, bool), String>);

impl Notices {
    // Prepare both choices before BEGIN. A user can still change their
    // preference or unsubscribe until the transaction selects recipients.
    pub fn prepare(
        old: &Snapshot,
        new: &Snapshot,
        changes: &BTreeSet<Key>,
        at: chrono::NaiveDateTime,
    ) -> Self {
        let start = schedule::monday(at.date());
        let mut texts = HashMap::new();
        for key in changes {
            if key.2 != start && key.2 != start + Days::new(7) {
                continue;
            }
            for time in [false, true] {
                if let Some(text) = new.notification(old, key, time, at) {
                    texts.insert((Key(key.0, key.1.clone(), key.2), time), text);
                }
            }
        }
        Self(texts)
    }
}

pub fn enqueue(
    tx: &Transaction<'_>,
    notices: &Notices,
    version: i64,
    date: NaiveDate,
) -> Result<()> {
    if notices.0.is_empty() {
        return Ok(());
    }
    let monday = schedule::monday(date);
    let mut recipients = tx.prepare(
        "SELECT t.user_id,t.platform,t.lesson_time,c.entity,c.name,c.monday
         FROM schedule_changes c JOIN notification_targets t USING(entity,name)
         WHERE c.version=? AND c.monday IN (?,?)
         ORDER BY t.user_id,c.entity DESC,c.monday,c.name",
    )?;
    let mut rows = recipients.query(params![version, monday, monday + Days::new(7)])?;
    let mut insert =
        tx.prepare("INSERT INTO deliveries(version,user_id,part,channel,body) VALUES (?,?,?,?,?)")?;
    let mut email = String::new();
    let mut user = 0;
    let mut part = 0;
    while let Some(row) = rows.next()? {
        let uid: i64 = row.get(0)?;
        if user != uid {
            if !email.is_empty() {
                insert.execute(params![version, user, 0, "email", schedule::html(&email)])?;
                email.clear();
            }
            user = uid;
            part = 0;
        }
        let platform: String = row.get(1)?;
        let time: bool = row.get(2)?;
        let (kind, target) = match row.get::<_, String>(3)?.as_str() {
            "group" => (Kind::Group, "группы"),
            "teacher" => (Kind::Teacher, "преподавателя"),
            _ => anyhow::bail!("invalid entity"),
        };
        let name: String = row.get(4)?;
        let week: NaiveDate = row.get(5)?;
        let period = if week != monday {
            "следующую"
        } else {
            "текущую"
        };
        let key = Key(kind, name, week);
        let Some(((key, _), answer)) = notices.0.get_key_value(&(key, time)) else {
            continue;
        };
        let title = format!(
            "Изменения в расписании на {period} неделю для {target} {}",
            key.1
        );
        if platform == "email" {
            writeln!(email, "{title}\n{answer}\n")?;
        } else {
            let channel = match platform.as_str() {
                "vk_user" | "vk_chat" => "vk",
                other => other,
            };
            let body = if platform == "discord" {
                answer.to_string()
            } else {
                format!("➡ {answer}")
            };
            for message in [format!("➡ {title}"), body] {
                insert.execute(params![version, user, part, channel, message])?;
                part += 1;
            }
        }
    }
    if !email.is_empty() {
        insert.execute(params![version, user, 0, "email", schedule::html(&email)])?;
    }
    Ok(())
}

pub fn cancel(conn: &Connection, user: i64) -> Result<()> {
    conn.execute(
        "UPDATE deliveries SET state='cancelled',lease_until=NULL
        WHERE user_id=? AND state IN ('pending','leased')",
        [user],
    )?;
    Ok(())
}

const LEASE_MS: i64 = 60_000;
const MAX_ATTEMPTS: i64 = 5;

#[derive(Debug)]
pub struct Message {
    pub id: i64,
    pub attempt: i64,
    version: i64,
    due_at: i64,
    pub platform: String,
    pub recipient: String,
    pub body: String,
}

#[derive(Clone, Copy)]
pub enum Outcome {
    Delivered,
    Retry,
    Limited(u32),
    Rejected,
}

fn now() -> i64 {
    Utc::now().timestamp_millis()
}

const NEXT_MESSAGE: &str = "
    SELECT d.id,d.attempts,u.platform,u.platform_id,d.body,d.version,d.due_at
    FROM channel_heads h JOIN deliveries d ON d.id=h.id
    JOIN users u ON u.id=d.user_id
    WHERE h.ready_at<=?1 AND (?2 IS NULL OR d.channel=?2)
    ORDER BY h.ready_at,d.id LIMIT 1";

impl Database {
    pub async fn claim(&self, channel: Option<&'static str>) -> Result<Option<Message>> {
        self.run(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let at = now();
            tx.execute(
                "UPDATE deliveries SET lease_until=NULL,
                    state=CASE WHEN attempts>=? THEN 'failed' ELSE 'pending' END
                 WHERE state='leased' AND lease_until<=?",
                params![MAX_ATTEMPTS, at],
            )?;
            let message = tx.query_row(
                NEXT_MESSAGE,
                params![at, channel],
                |r| Ok(Message {
                    id: r.get(0)?,
                    attempt: r.get::<_, i64>(1)? + 1,
                    platform: r.get(2)?,
                    recipient: r.get(3)?,
                    body: r.get(4)?,
                    version:r.get(5)?,due_at:r.get(6)?,
                }),
            ).optional()?;
            if let Some(job) = &message {
                tx.execute(
                    "UPDATE deliveries SET state='leased', attempts=attempts+1, lease_until=? WHERE id=?",
                    params![at + LEASE_MS, job.id],
                )?;
                tx.execute(
                    "UPDATE channels SET next_at=?+spacing_ms
                     WHERE name=(SELECT channel FROM deliveries WHERE id=?)",
                    params![at, job.id],
                )?;
            }
            crate::telemetry::sync("sqlite.commit",||tx.commit())?;
            Ok(message)
        }).await
    }

    pub async fn finish(&self, job: Message, outcome: Outcome) -> Result<bool> {
        self.run(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let at = now();
            let (state, due) = match outcome {
                Outcome::Delivered => ("done", 0),
                Outcome::Rejected => ("failed", 0),
                Outcome::Retry | Outcome::Limited(_) if job.attempt >= MAX_ATTEMPTS => {
                    ("failed", 0)
                }
                Outcome::Retry => ("pending", at + 1000 * (1_i64 << (job.attempt - 1))),
                Outcome::Limited(seconds) => ("pending", at + i64::from(seconds.max(1)) * 1000),
            };
            // Attempt number is the fencing token, including after process restart.
            let changed = tx.execute(
                "UPDATE deliveries SET state=?, due_at=?, lease_until=NULL
                WHERE id=? AND attempts=? AND state='leased' AND lease_until>?",
                params![state, due, job.id, job.attempt, at],
            )?;
            if changed == 1
                && let Outcome::Limited(seconds) = outcome
            {
                tx.execute(
                    "UPDATE channels SET next_at=max(next_at,?)
                    WHERE name=(SELECT channel FROM deliveries WHERE id=?)",
                    params![at + i64::from(seconds.max(1)) * 1000, job.id],
                )?;
            }
            crate::telemetry::sync("sqlite.commit", || tx.commit())?;
            if changed == 1 {
                if state == "done" {
                    tracing::info!(
                        event = "notification",
                        delivery_id = job.id,
                        platform = job.platform,
                        chat_id = job.recipient,
                        attempt = job.attempt,
                        result = state,
                        "Notification sent"
                    );
                } else {
                    tracing::warn!(
                        event = "notification",
                        delivery_id = job.id,
                        platform = job.platform,
                        chat_id = job.recipient,
                        attempt = job.attempt,
                        result = state,
                        "Notification not delivered"
                    );
                }
            }
            Ok(changed == 1)
        })
        .await
    }

    pub async fn dispatch_one<F>(&self, send: F) -> Result<bool>
    where
        F: AsyncFnOnce(&Message) -> Outcome,
    {
        self.dispatch_for(None, send).await
    }

    // One in-flight delivery per channel. VK chats and direct messages share a quota.
    pub async fn serve_notifications<F>(&self, send: F) -> Result<()>
    where
        F: AsyncFn(&Message) -> Outcome,
    {
        let worker = async |channel: &'static str| -> Result<()> {
            loop {
                if !self.dispatch_for(Some(channel), &send).await? {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            }
        };
        tokio::try_join!(
            worker("email"),
            worker("telegram"),
            worker("vk"),
            worker("discord")
        )?;
        Ok(())
    }

    async fn dispatch_for<F>(&self, channel: Option<&'static str>, send: F) -> Result<bool>
    where
        F: AsyncFnOnce(&Message) -> Outcome,
    {
        let started = std::time::SystemTime::now();
        let Some(job) = self
            .claim(channel)
            .await
            .inspect_err(|_| crate::telemetry::poll_error("notification.claim", started))?
        else {
            return Ok(false);
        };
        let claimed = std::time::SystemTime::now();
        use opentelemetry::trace::{FutureExt, TraceContextExt};
        async {
            let claim = crate::telemetry::elapsed("notification.claim", started);
            claim.span().end_with_timestamp(claimed);
            crate::telemetry::number("schedule_version", job.version);
            crate::telemetry::number("delivery_id", job.id);
            crate::telemetry::number("attempt", job.attempt);
            crate::telemetry::number("queue.overdue_ms", now().saturating_sub(job.due_at).max(0));
            crate::telemetry::tag("platform", &job.platform);
            // No SQLite transaction or connection guard survives across this await.
            let outcome = tokio::time::timeout(Duration::from_secs(30), send(&job)).await;
            crate::telemetry::tag(
                "result",
                match outcome {
                    Err(_) => "timeout",
                    Ok(Outcome::Delivered) => "sent",
                    Ok(Outcome::Retry) => "retry",
                    Ok(Outcome::Limited(_)) => "limited",
                    Ok(Outcome::Rejected) => "rejected",
                },
            );
            let result = outcome.unwrap_or(Outcome::Retry);
            if !matches!(result, Outcome::Delivered) {
                crate::telemetry::failed();
            }
            if !self
                .finish(job, result)
                .await
                .inspect_err(|_| crate::telemetry::failed())?
            {
                crate::telemetry::failed();
                tracing::warn!("Delivery lease expired or was cancelled");
            }
            Ok(true)
        }
        .with_context(crate::telemetry::elapsed("notification.deliver", started))
        .await
    }

    pub async fn drain<F>(&self, send: F) -> Result<()>
    where
        F: AsyncFn(&Message) -> Outcome,
    {
        loop {
            if self.dispatch_one(&send).await? {
                continue;
            }
            let wake = self
                .run(|conn| {
                    Ok(conn.query_row(
                        "SELECT min(at) FROM (
                            SELECT ready_at AS at FROM channel_heads
                            UNION ALL
                            SELECT min(lease_until) FROM deliveries WHERE state='leased'
                        )",
                        [],
                        |row| row.get::<_, Option<i64>>(0),
                    )?)
                })
                .await?;
            let Some(at) = wake else { return Ok(()) };
            tokio::time::sleep(Duration::from_millis((at - now()).clamp(1, 1000) as u64)).await;
        }
    }

    pub async fn status(&self) -> Result<String> {
        self.run(|conn| {
            let mut query = conn.prepare(
                "SELECT channel,state,count(*) FROM deliveries
                GROUP BY channel,state ORDER BY channel,state",
            )?;
            let mut rows = query.query([])?;
            let mut output = String::new();
            while let Some(row) = rows.next()? {
                writeln!(
                    output,
                    "{} {} {}",
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?
                )?;
            }
            if output.is_empty() {
                output.push_str("empty\n");
            }
            Ok(output)
        })
        .await
    }
}

// An announcement occupies an even part after any current schedule pairs.
// A failed heading must never cancel an unrelated announcement.
pub fn announce(
    db: &mut Connection,
    platform: &str,
    id: &str,
    text: &str,
    apply: bool,
) -> Result<usize> {
    anyhow::ensure!(matches!(platform, "all" | "telegram" | "vk" | "email"));
    anyhow::ensure!(!text.trim().is_empty() && !id.trim().is_empty());
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let version: i64 = tx.query_row("SELECT version FROM active", [], |row| row.get(0))?;
    let receipt = format!("announcement:{id}");
    if tx.execute(
        "INSERT OR IGNORE INTO receipts VALUES (?,?)",
        params![receipt, version],
    )? == 0
    {
        return Ok(0);
    }
    let count=tx.execute("INSERT INTO deliveries(version,user_id,part,channel,body)
        SELECT ?1,u.id,COALESCE((SELECT (MAX(part)/2+1)*2 FROM deliveries WHERE version=?1 AND user_id=u.id),0),
        CASE WHEN platform IN ('vk_user','vk_chat') THEN 'vk' ELSE platform END,
        CASE WHEN platform='email' THEN ?2 ELSE ?3 END FROM users u WHERE notification=1
        AND platform!='discord' AND (?4='all' OR platform=?4 OR (?4='vk' AND platform IN ('vk_user','vk_chat')))",
        params![version,schedule::html(text),text,platform])?;
    if apply {
        crate::telemetry::sync("sqlite.commit", || tx.commit())?;
    }
    Ok(count)
}
