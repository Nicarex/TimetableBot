use super::*;
use crate::{
    queue::{Message, Outcome::*},
    users::Command::*,
};

async fn setup(platforms: &[&str]) -> Result<Fixture> {
    let f = Fixture::new().await?;
    for platform in platforms {
        f.store.user(platform, "1", Subscribe(GROUP.into())).await?;
    }
    // Keep tests independent of runner speed. Rate-limit tests set explicit deadlines.
    sql(&f.store.db, "UPDATE channels SET spacing_ms=0").await?;
    Ok(f)
}

async fn sql(db: &Database, statement: &'static str) -> Result<()> {
    db.run(move |conn| {
        conn.execute_batch(statement)?;
        Ok(())
    })
    .await
}

fn changed() -> String {
    SOURCE.replacen("Алгебра", "Физика", 1)
}

#[tokio::test]
async fn blocked_smtp_does_not_hold_other_channels() -> Result<()> {
    let f = setup(&["email"]).await?;
    f.import("first", 6, &changed()).await?;
    let db = &f.store.db;
    let started = tokio::sync::Notify::new();
    let serve = db.serve_notifications(async |job: &Message| {
        if job.platform == "email" {
            started.notify_one();
            return std::future::pending().await;
        }
        Delivered
    });
    let check = async {
        started.notified().await;
        for platform in ["telegram", "vk_user", "vk_chat", "discord"] {
            f.store.user(platform, "1", Subscribe(GROUP.into())).await?;
        }
        f.import("second", 6, SOURCE).await?;
        loop {
            let status = db.status().await?;
            if status
                == "discord done 2\nemail leased 1\nemail pending 1\ntelegram done 2\nvk done 4\n"
            {
                return Ok(());
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    };
    tokio::select! {
        result = serve => panic!("workers stopped early: {result:?}"),
        result = tokio::time::timeout(std::time::Duration::from_secs(5), check) => result?,
    }
}

#[tokio::test]
async fn atomic_import_deduplicates_and_freezes_content() -> Result<()> {
    let f = setup(&["telegram", "discord"]).await?;
    f.store.user("discord", "1", Notifications(false)).await?;
    f.store.user("telegram", "1", LessonTime(false)).await?;
    let db = &f.store.db;
    sql(
        db,
        "CREATE TRIGGER broken BEFORE INSERT ON deliveries WHEN NEW.part=1
        BEGIN SELECT RAISE(ABORT,'test'); END;",
    )
    .await?;
    assert!(f.import("change", 6, &changed()).await.is_err());
    assert_eq!(f.store.active.load().version, 1);
    assert_eq!(db.status().await?, "empty\n");
    assert!(f.changes().await?.is_empty());
    sql(db, "DROP TRIGGER broken").await?;
    assert!(f.import("change", 6, &changed()).await?);
    assert!(!f.import("change", 6, SOURCE).await?);
    assert!(!f.import("same", 6, &changed()).await?);
    assert_eq!(db.status().await?, "telegram pending 2\n");
    assert!(f.import("back", 6, SOURCE).await?);
    let output = std::sync::Mutex::new(Vec::new());
    db.drain(async |m: &Message| {
        output.lock().unwrap().push(m.body.clone());
        Delivered
    })
    .await?;
    let parts = output.into_inner().unwrap();
    assert_eq!(parts.len(), 4);
    assert_eq!(
        parts[0],
        "➡ Изменения в расписании на текущую неделю для группы А101"
    );
    assert!(parts[1].contains("Физика") && !parts[1].contains("09:00"));
    assert!(parts[1].contains("05.02.2024 · 1-я пара"));
    assert!(parts[1].contains("Было: (ЛК) Алгебра"));
    assert!(parts[1].contains("Стало: (ЛК) Физика"));
    assert!(!parts[1].contains("Анализ"));
    assert!(parts[3].contains("Было: (ЛК) Физика"));
    assert!(parts[3].contains("Стало: (ЛК) Алгебра"));
    assert_eq!(db.status().await?, "telegram done 4\n");
    Ok(())
}

#[tokio::test]
async fn restart_after_interrupted_send_reclaims_only_unconfirmed_part() -> Result<()> {
    let f = setup(&["telegram"]).await?;
    f.import("change", 6, &changed()).await?;
    let db = &f.store.db;
    assert!(db.dispatch_one(async |_| Delivered).await?);
    let abandoned = db.claim(None).await?.unwrap();
    assert!(abandoned.body.contains("Физика"));
    drop(f.store);
    let store = Store::open(Database::open(f.dir.path().into()).await?).await?;
    assert!(!store.import("change".into(), 6, vec![]).await?);
    let db = &store.db;
    assert!(db.claim(None).await?.is_none());
    sql(
        db,
        "UPDATE deliveries SET lease_until=0 WHERE state='leased'",
    )
    .await?;
    let fresh = db.claim(None).await?.unwrap();
    assert_eq!((fresh.id, fresh.attempt), (abandoned.id, 2));
    assert!(!db.finish(abandoned, Delivered).await?);
    assert!(db.finish(fresh, Delivered).await?);
    assert!(db.claim(None).await?.is_none());
    assert_eq!(db.status().await?, "telegram done 2\n");
    Ok(())
}

#[tokio::test]
async fn two_connections_and_opt_out_during_send() -> Result<()> {
    let f = setup(&["telegram"]).await?;
    f.import("change", 6, &changed()).await?;
    let other = Database::open(f.dir.path().into()).await?;
    let db = &f.store.db;
    let (a, b) = tokio::join!(db.claim(None), other.claim(None));
    let jobs: Vec<_> = [a?, b?].into_iter().flatten().collect();
    assert_eq!(jobs.len(), 1);
    sql(
        db,
        "UPDATE deliveries SET lease_until=0 WHERE state='leased'",
    )
    .await?;
    let dispatch = db.dispatch_one(async |_| {
        // Re-enter the same connection while the sender is in flight.
        f.store
            .user("telegram", "1", Notifications(false))
            .await
            .unwrap();
        Delivered
    });
    assert!(tokio::time::timeout(std::time::Duration::from_secs(3), dispatch).await??);
    assert_eq!(db.status().await?, "telegram cancelled 2\n");
    f.store.user("telegram", "1", Notifications(true)).await?;
    assert!(db.claim(None).await?.is_none());
    Ok(())
}

#[tokio::test]
async fn rate_limit_is_persistent_and_shared_only_within_vk() -> Result<()> {
    let f = setup(&["vk_chat", "vk_user", "discord"]).await?;
    f.import("change", 6, &changed()).await?;
    let db = &f.store.db;
    let first = db.claim(None).await?.unwrap();
    assert_eq!(first.platform, "vk_chat");
    db.finish(first, Limited(300)).await?;
    let other = Database::open(f.dir.path().into()).await?;
    let discord = other.claim(None).await?.unwrap();
    assert_eq!(discord.platform, "discord");
    other.finish(discord, Rejected).await?;
    assert!(other.claim(None).await?.is_none());
    assert_eq!(
        db.status().await?,
        "discord cancelled 1\ndiscord failed 1\nvk pending 4\n"
    );
    sql(db, "UPDATE channels SET next_at=0").await?;
    assert_eq!(db.claim(None).await?.unwrap().platform, "vk_user");
    Ok(())
}

#[tokio::test]
async fn retries_have_backoff_and_a_limit() -> Result<()> {
    let f = setup(&["telegram"]).await?;
    f.import("change", 6, &changed()).await?;
    let db = &f.store.db;
    for attempt in 1..=5 {
        let job = db.claim(None).await?.unwrap();
        assert_eq!(job.attempt, attempt);
        assert!(db.finish(job, Retry).await?);
        assert!(db.claim(None).await?.is_none());
        sql(db, "UPDATE deliveries SET due_at=0").await?;
    }
    assert_eq!(
        db.status().await?,
        "telegram cancelled 1\ntelegram failed 1\n"
    );
    Ok(())
}

#[tokio::test]
async fn email_batches_moves_and_cancellations_and_skips_distant_changes() -> Result<()> {
    let f = setup(&["email", "vk_user"]).await?;
    f.store.user("email", "1", Subscribe(NAME.into())).await?;
    let distant = SOURCE.replace("Геометрия", "Другое");
    f.import("later", 6, &distant).await?;
    let db = &f.store.db;
    assert_eq!(db.status().await?, "empty\n");
    let moved = distant.replace("7-02-2024;2;1", "13-02-2024;4;1");
    f.import("move", 6, &moved).await?;
    f.store.user("vk_user", "1", Clear).await?;
    let email = db.claim(None).await?.unwrap();
    assert_eq!(email.platform, "email");
    assert_eq!(email.body.matches("Изменения в расписании").count(), 4);
    assert!(email.body.contains("следующую неделю для группы А101</p>"));
    assert!(email.body.contains("<h2 "));
    assert!(email.body.contains("07.02.2024 · 2-я пара · 10:45-12:15"));
    assert!(email.body.contains("13.02.2024 · 4-я пара"));
    assert!(email.body.contains("Отменено: (ПЗ) Пределы Анализ"));
    assert!(email.body.contains("Добавлено: (ПЗ) Пределы Анализ"));
    assert!(!email.body.contains("Алгебра"));
    db.finish(email, Delivered).await?;
    assert!(db.claim(None).await?.is_none());
    let cancelled = moved
        .lines()
        .filter(|l| !l.contains("12-02") && !l.contains("13-02"))
        .collect::<Vec<_>>()
        .join("\n");
    f.import("cancel", 4, &cancelled).await?;
    let email = db.claim(None).await?.unwrap();
    assert_eq!(email.body.matches("Отменено: ").count(), 4);
    assert!(!email.body.contains("Добавлено: "));
    assert!(!email.body.contains("Стало: "));
    Ok(())
}

#[tokio::test]
async fn notices_respect_slot_visibility_time_and_html_escaping() -> Result<()> {
    let f = setup(&["email", "telegram"]).await?;
    f.store.user("telegram", "1", LessonTime(false)).await?;
    let db = &f.store.db;
    // A subgroup ID change alone has no effect on the displayed group timetable.
    let hidden = SOURCE.replace("2;2;Иванова", "2;3;Иванова");
    assert!(f.import("hidden", 6, &hidden).await?);
    assert_eq!(db.status().await?, "empty\n");
    let changed = hidden.replace("ауд. 21", "ауд. <25 & 26>");
    f.import("room", 6, &changed).await?;
    assert_eq!(db.status().await?, "email pending 1\ntelegram pending 2\n");
    while let Some(job) = db.claim(None).await? {
        if job.platform == "email" {
            assert!(job.body.contains("10:45-12:15"));
            assert!(job.body.contains("ауд. &lt;25 &amp; 26&gt;"));
            assert!(!job.body.contains("<25"));
        } else if !job.body.contains("Изменения в расписании") {
            assert!(!job.body.contains("10:45"));
            assert!(job.body.contains("ауд. 21"));
            assert!(job.body.contains("ауд. <25 & 26>"));
            assert!(!job.body.contains("Алгебра"));
        }
        db.finish(job, Delivered).await?;
    }
    Ok(())
}

#[tokio::test]
async fn crash_in_sender_then_restart_and_replay() -> Result<()> {
    // The child exits inside the fake transport, after the lease commit and before ack.
    const CHILD: &str = "TIMETABLE_TEST_QUEUE_CHILD";
    if std::env::var_os(CHILD).is_some() {
        let db = Database::open(std::env::current_dir()?).await?;
        db.dispatch_one(async |job| {
            assert_eq!(job.attempt, 1);
            assert!(job.body.contains("Изменения"));
            std::process::exit(42)
        })
        .await?;
        anyhow::bail!("no delivery in child")
    }
    let f = setup(&["telegram"]).await?;
    f.import("changed", 6, &changed()).await?;
    drop(f.store);
    let status = std::process::Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "tests::queue::crash_in_sender_then_restart_and_replay",
        ])
        .env(CHILD, "1")
        .current_dir(f.dir.path())
        .status()?;
    assert_eq!(status.code(), Some(42));
    let store = Store::open(Database::open(f.dir.path().into()).await?).await?;
    assert!(!store.import("changed".into(), 6, vec![]).await?);
    assert_eq!(
        store.db.status().await?,
        "telegram leased 1\ntelegram pending 1\n"
    );
    sql(
        &store.db,
        "UPDATE deliveries SET lease_until=0 WHERE state='leased'",
    )
    .await?;
    store
        .db
        .drain(async |job: &Message| {
            assert_eq!(
                job.attempt,
                if job.body.contains("Изменения") {
                    2
                } else {
                    1
                }
            );
            Delivered
        })
        .await?;
    assert_eq!(store.db.status().await?, "telegram done 2\n");
    Ok(())
}

#[tokio::test]
async fn upgrade_v3_preserves_subscriptions_without_replaying_history() -> Result<()> {
    let f = setup(&["telegram"]).await?;
    f.import("before", 6, &changed()).await?;
    sql(
        &f.store.db,
        "DROP VIEW channel_heads; DROP TABLE deliveries; DROP TABLE channels;
        PRAGMA user_version=3;",
    )
    .await?;
    drop(f.store);
    let store = Store::open(Database::open(f.dir.path().into()).await?).await?;
    assert_eq!(store.db.status().await?, "empty\n");
    assert_eq!(store.active.load().version, 2);
    let upgraded = Fixture { dir: f.dir, store };
    upgraded.import("after", 6, SOURCE).await?;
    assert_eq!(upgraded.store.db.status().await?, "telegram pending 2\n");
    Ok(())
}

#[tokio::test]
async fn announcement_preview_and_replay() -> Result<()> {
    let f = setup(&["telegram", "vk_user", "discord"]).await?;
    f.store
        .db
        .run(|db| {
            use crate::queue::announce;
            assert_eq!(announce(db, "all", "notice", "text", false)?, 2);
            assert!(!db.prepare("SELECT 1 FROM deliveries")?.exists([])?);
            assert_eq!(announce(db, "all", "notice", "text", true)?, 2);
            assert_eq!(announce(db, "all", "notice", "text", true)?, 0);
            assert_eq!(announce(db, "vk", "next", "text", true)?, 1);
            Ok(())
        })
        .await
}

// Isolate the process-global provider from tests running on other threads.
#[tokio::test]
async fn trace_lifecycle() -> Result<()> {
    use crate::telemetry;
    use opentelemetry::trace::Status;
    use opentelemetry_sdk::trace::{SdkTracerProvider, SpanData, SpanExporter};
    use std::sync::Mutex;
    if std::env::var_os("TIMETABLE_TRACE_CHILD").is_none() {
        let run = std::process::Command::new(std::env::current_exe()?)
            .args(["--exact", "tests::queue::trace_lifecycle", "--nocapture"])
            .env("TIMETABLE_TRACE_CHILD", "1")
            .output()?;
        assert!(
            run.status.success(),
            "{}",
            String::from_utf8_lossy(&run.stderr)
        );
        assert!(String::from_utf8_lossy(&run.stdout).contains("1 passed"));
        return Ok(());
    }
    #[derive(Debug, Clone, Default)]
    struct Capture(Arc<Mutex<Vec<SpanData>>>);
    impl SpanExporter for Capture {
        async fn export(&self, batch: Vec<SpanData>) -> opentelemetry_sdk::error::OTelSdkResult {
            self.0.lock().unwrap().extend(batch);
            Ok(())
        }
    }
    let capture = Capture::default();
    let provider = SdkTracerProvider::builder()
        .with_simple_exporter(capture.clone())
        .build();
    opentelemetry::global::set_tracer_provider(provider);
    let f = setup(&["telegram"]).await?;
    let db = &f.store.db;
    capture.0.lock().unwrap().clear();
    assert!(!db.dispatch_one(async |_| Delivered).await?);
    assert!(capture.0.lock().unwrap().is_empty());
    assert!(
        telemetry::request("bad.import", f.import("sensitive-id", 7, &changed()))
            .await
            .is_err()
    );
    telemetry::request("schedule.import", f.import("sensitive-id", 6, &changed())).await?;
    assert!(db.dispatch_one(async |_| Retry).await?);
    let future = std::future::pending::<Result<()>>();
    assert!(
        tokio::time::timeout(
            std::time::Duration::from_millis(5),
            telemetry::request("cancelled", future)
        )
        .await
        .is_err()
    );
    let spans = capture.0.lock().unwrap();
    let by_name = |name: &str| spans.iter().find(|s| s.name == name).unwrap();
    let parent = by_name("schedule.import");
    for name in [
        "tokio.dispatch",
        "tokio.resume",
        "sqlite.begin",
        "sqlite.commit",
        "csv.parse",
        "schedule.compare",
    ] {
        assert!(
            spans.iter().any(|s| s.name == name
                && s.span_context.trace_id() == parent.span_context.trace_id()
                && s.start_time <= s.end_time),
            "missing import step {name}"
        );
    }
    let enqueue = by_name("notifications.enqueue");
    assert_eq!(
        enqueue.span_context.trace_id(),
        parent.span_context.trace_id()
    );
    assert!(
        spans
            .iter()
            .any(|s| s.name == "sqlite.execute"
                && s.span_context.span_id() == enqueue.parent_span_id)
    );
    let delivery = by_name("notification.deliver");
    assert_ne!(
        delivery.span_context.trace_id(),
        parent.span_context.trace_id()
    );
    assert_eq!(
        by_name("notification.claim").parent_span_id,
        delivery.span_context.span_id()
    );
    for name in [
        "csv.parse",
        "bad.import",
        "notification.deliver",
        "cancelled",
    ] {
        assert!(
            matches!(by_name(name).status, Status::Error { .. }),
            "{name}"
        );
    }
    for key in [
        "attempt",
        "delivery_id",
        "schedule_version",
        "queue.overdue_ms",
    ] {
        assert!(delivery.attributes.iter().any(|a| a.key.as_str() == key));
    }
    for private in [NAME, GROUP, "sensitive-id", "Алгебра"] {
        assert!(!format!("{spans:?}").contains(private));
    }
    Ok(())
}

#[tokio::test]
async fn shared_lecture_moved_to_sunday_is_one_change_per_slot() -> Result<()> {
    let f = setup(&[]).await?;
    f.store.user("discord", "1", Subscribe(NAME.into())).await?;
    let moved = SOURCE.replace("5-02-2024;1;", "11-02-2024;6;");
    // A different group still has a lesson on Monday, so the export covers the old slot.
    let moved = format!("{moved}\nВ103;5-02-2024;2;0;Другой;ЛК;;Тест; зал");
    f.import("sunday", 7, &moved).await?;
    let db = &f.store.db;
    assert_eq!(db.status().await?, "discord pending 2\n");
    assert!(db.dispatch_one(async |_| Delivered).await?);
    let body = db.claim(None).await?.unwrap().body;
    assert_eq!(
        body,
        "Преподаватель Петров П.П.\n\n05.02.2024 · 1-я пара · 09:00-10:30\nОтменено: (ЛК) Алгебра ауд. 12 А101 гр. Б102 гр.\n\n11.02.2024 · 6-я пара · 18:05-19:35\nДобавлено: (ЛК) Алгебра ауд. 12 А101 гр. Б102 гр."
    );
    Ok(())
}

#[tokio::test]
async fn semester_rollover_preserves_december_and_replaces_overlapping_january() -> Result<()> {
    let f = Fixture::empty().await?;
    let header = SOURCE.lines().next().unwrap();
    let old = format!(
        "{header}\nА101;28-12-2026;1;0;Тест;ЛК;;Экзамен; зал\nА101;30-12-2026;4;0;Тест;ПЗ;;Практика; зал\nА101;11-01-2027;1;0;Тест;ЛК;;Старое; зал"
    );
    let new = format!(
        "{header}\nА101;11-01-2027;1;0;Тест;ЛК;;Новое; зал\nА101;30-07-2027;2;0;Тест;ЛК;;Конец; зал"
    );
    let at = NaiveDate::from_ymd_opt(2026, 12, 30)
        .unwrap()
        .and_hms_opt(13, 21, 0)
        .unwrap();
    let path = f.dir.path().join("input.csv");
    let files = vec![path.display().to_string()];
    fs::write(&path, WINDOWS_1251.encode(&old).0)?;
    f.store
        .import_snapshot("old".into(), Some(3), files.clone(), at, None)
        .await?;
    f.store
        .user("telegram", "1", Subscribe(GROUP.into()))
        .await?;
    f.store.user("email", "1", Subscribe("Тест".into())).await?;
    fs::write(&path, WINDOWS_1251.encode(&new).0)?;
    assert!(
        f.store
            .import_snapshot("new".into(), Some(2), files.clone(), at, None)
            .await?
    );
    assert_eq!(f.store.db.status().await?, "empty\n");
    assert!(
        f.changes()
            .await?
            .iter()
            .all(|(_, _, week)| week.as_str() >= "2027-01-11")
    );
    let reopened = Store::open(Database::open(f.dir.path().into()).await?).await?;
    assert!(
        !reopened
            .import_snapshot("again".into(), Some(2), files, at, None)
            .await?
    );
    let s = reopened.active.load();
    assert_eq!(s.lessons.len(), 4);
    let week = s.answer(Group, GROUP, at.date(), false, true);
    assert!(week.contains("Экзамен") && week.contains("Практика"));
    assert_eq!(s.lessons[2].subject, "Новое");
    Ok(())
}

#[tokio::test]
async fn past_slots_are_updated_without_notifying_even_at_exact_end() -> Result<()> {
    let f = setup(&["email"]).await?;
    let path = f.dir.path().join("input.csv");
    let files = vec![path.display().to_string()];
    let at = date().and_hms_opt(12, 15, 0).unwrap();
    let updated = changed().replace("Анализ", "История");
    fs::write(&path, WINDOWS_1251.encode(&updated).0)?;
    assert!(
        f.store
            .import_snapshot("past".into(), Some(6), files.clone(), at, None)
            .await?
    );
    assert_eq!(f.store.db.status().await?, "empty\n");
    assert!(
        f.store
            .active
            .load()
            .answer(Group, GROUP, date(), false, true)
            .contains("История")
    );
    let updated = updated
        .replace("История", "Информатика")
        .replace("12-02-2024;3", "12-02-2024;4");
    fs::write(&path, WINDOWS_1251.encode(&updated).0)?;
    f.store
        .import_snapshot("mixed".into(), Some(6), files, at, None)
        .await?;
    let body = f.store.db.claim(None).await?.unwrap().body;
    assert!(!body.contains("07.02.2024"));
    assert!(
        body.contains("12.02.2024") && body.contains("Отменено:") && body.contains("Добавлено:")
    );
    Ok(())
}

#[tokio::test]
async fn middle_day_replacement_keeps_both_edges_and_notifies_before_end() -> Result<()> {
    let f = setup(&["email"]).await?;
    let path = f.dir.path().join("input.csv");
    let input = format!(
        "{}\nА101;7-02-2024;2;0;Тест;ПЗ;;История; зал",
        SOURCE.lines().next().unwrap()
    );
    fs::write(&path, WINDOWS_1251.encode(&input).0)?;
    let at = date().and_hms_opt(12, 14, 59).unwrap();
    f.store
        .import_snapshot(
            "middle".into(),
            Some(1),
            vec![path.display().to_string()],
            at,
            None,
        )
        .await?;
    let body = f.store.db.claim(None).await?.unwrap().body;
    assert!(body.contains("07.02.2024") && body.contains("История"));
    assert!(!body.contains("Отменено:"));
    let reopened = Store::open(Database::open(f.dir.path().into()).await?).await?;
    let s = reopened.active.load();
    assert_eq!(s.lessons.len(), 5);
    assert!(
        s.answer(Group, GROUP, date(), true, true)
            .contains("Алгебра")
    );
    Ok(())
}
