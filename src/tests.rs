use crate::{
    Database, Store,
    schedule::Kind::{Group, Teacher},
};
use anyhow::Result;
use chrono::NaiveDate;
use encoding_rs::WINDOWS_1251;
use std::{fs, sync::Arc};
use tempfile::{TempDir, tempdir};

const SOURCE: &str = include_str!("../integration/lessons.csv");
const NAME: &str = "Петров П.П.";
const GROUP: &str = "А101";

fn date() -> NaiveDate {
    "2024-02-07".parse().unwrap()
}

struct Fixture {
    dir: TempDir,
    store: Store,
}
impl Fixture {
    async fn empty() -> Result<Self> {
        let dir = tempdir()?;
        let store = Store::open(Database::open(dir.path().into()).await?).await?;
        Ok(Self { dir, store })
    }

    async fn new() -> Result<Self> {
        let f = Self::empty().await?;
        assert!(f.import("initial", 6, SOURCE).await?);
        Ok(f)
    }

    async fn import(&self, id: &str, count: usize, text: &str) -> Result<bool> {
        let path = self.dir.path().join("input.csv");
        let (encoded, _, errors) = WINDOWS_1251.encode(text);
        assert!(!errors);
        fs::write(&path, encoded)?;
        self.store
            .import_on(
                id.into(),
                count,
                vec![path.to_str().unwrap().into()],
                crate::schedule::monday(date()),
            )
            .await
    }

    async fn changes(&self) -> Result<Vec<(String, String, String)>> {
        self.store
            .db
            .run(|conn| {
                let mut query =
                    conn.prepare("SELECT entity,name,monday FROM schedule_changes ORDER BY 1,2,3")?;
                Ok(query
                    .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                    .collect::<rusqlite::Result<_>>()?)
            })
            .await
    }
}

#[tokio::test]
async fn python_answers_after_restart_and_week_rollover() -> Result<()> {
    let f = Fixture::new().await?;
    let reopened = Store::open(Database::open(f.dir.path().into()).await?).await?;
    let snapshot = reopened.active.load();
    let expected: serde_json::Value =
        serde_json::from_str(include_str!("../integration/expected.json"))?;
    let mut hidden = String::new();
    for (kind, name, key) in [(Teacher, NAME, "teacher"), (Group, GROUP, "group_id")] {
        for (next, week) in [(false, "current"), (true, "next")] {
            let text = snapshot.answer(kind, name, date(), next, true);
            assert_eq!(
                text.as_ref(),
                expected[format!("{key}_{week}")].as_str().unwrap()
            );
            assert!(Arc::ptr_eq(
                &text,
                &snapshot.answer(kind, name, date(), next, true)
            ));
        }
        let monday = "2024-02-12".parse()?;
        assert_eq!(
            snapshot.answer(kind, name, monday, false, true),
            snapshot.answer(kind, name, date(), true, true)
        );
        hidden.push_str(&format!(
            "Cut\n{}\n",
            snapshot.answer(kind, name, date(), true, false)
        ));
    }
    assert_eq!(hidden, expected["settings"][5]);
    Ok(())
}

#[tokio::test]
async fn cancellation_and_replay() -> Result<()> {
    let f = Fixture::new().await?;
    let old = f.store.active.load_full();
    let cancelled = SOURCE
        .lines()
        .filter(|l| !l.contains("12-02"))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(f.import("cancel", 5, &cancelled).await?);
    assert!(!f.import("initial", 6, SOURCE).await?);
    assert!(!f.import("same", 5, &cancelled).await?);
    let new = f.store.active.load();
    assert_eq!(new.version, 2);
    assert!(
        old.answer(Group, GROUP, date(), true, true)
            .contains("Алгебра")
    );
    for (kind, name) in [(Teacher, NAME), (Group, GROUP)] {
        assert!(
            new.answer(kind, name, date(), true, true)
                .ends_with("Не найдено занятий на следующую неделю")
        );
    }
    assert_eq!(
        f.changes().await?,
        vec![
            ("group".into(), GROUP.into(), "2024-02-12".into()),
            ("teacher".into(), NAME.into(), "2024-02-12".into())
        ]
    );
    Ok(())
}

#[tokio::test]
async fn move_subgroup_between_weeks() -> Result<()> {
    let f = Fixture::new().await?;
    let moved = SOURCE.replace("7-02-2024;2;1", "13-02-2024;4;1");
    assert!(f.import("move", 6, &moved).await?);
    let new = f.store.active.load();
    let group = new.answer(Group, GROUP, date(), false, true);
    assert!(group.contains("Иванова") && !group.contains("Пределы"));
    assert!(
        !new.answer(Teacher, NAME, date(), false, true)
            .contains("Пределы")
    );
    for (kind, name) in [(Teacher, NAME), (Group, GROUP)] {
        assert!(
            new.answer(kind, name, date(), true, true)
                .contains("4. 14:40-16:10 (ПЗ) Пределы")
        );
    }
    let mut expected = Vec::new();
    for (kind, name) in [("group", GROUP), ("teacher", NAME)] {
        for week in ["2024-02-05", "2024-02-12"] {
            expected.push((kind.into(), name.into(), week.into()));
        }
    }
    assert_eq!(f.changes().await?, expected);
    Ok(())
}

#[tokio::test]
async fn unordered_multiset_preserves_duplicates() -> Result<()> {
    let f = Fixture::new().await?;
    let mut lines: Vec<_> = SOURCE.lines().collect();
    lines[1..].reverse();
    assert!(!f.import("reverse", 6, &lines.join("\n")).await?);
    lines.push(lines[1]);
    assert!(f.import("extra", 7, &lines.join("\n")).await?);
    assert!(f.import("restore", 6, SOURCE).await?);
    assert_eq!(f.changes().await?.len(), 4);
    assert_eq!(f.store.active.load().version, 3);
    Ok(())
}

#[tokio::test]
async fn failures_keep_previous_version_and_allow_retry() -> Result<()> {
    let f = Fixture::new().await?;
    for bad in [
        SOURCE.replace("Subg", "Other"),
        SOURCE.replace("5-02", "31-02"),
        SOURCE.replace(";1;0;", ";7;0;"),
        SOURCE.replace("ауд. 11", "\"unfinished"),
        SOURCE.lines().take(6).collect::<Vec<_>>().join("\n"),
        String::new(),
    ] {
        assert!(f.import("retry", 6, &bad).await.is_err());
    }
    let file = f.dir.path().join("utf8.csv");
    fs::write(&file, SOURCE)?;
    assert!(
        f.store
            .import("retry".into(), 6, vec![file.to_str().unwrap().into()])
            .await
            .is_err()
    );
    f.store.db.run(|conn|{
        conn.execute_batch("CREATE TRIGGER fail BEFORE INSERT ON active BEGIN SELECT RAISE(ABORT,'test'); END;")?;
        Ok(())
    }).await?;
    let changed = SOURCE.replace("Алгебра", "Физика");
    assert!(f.import("retry", 6, &changed).await.is_err());
    assert_eq!(f.store.active.load().version, 1);
    assert!(f.changes().await?.is_empty());
    let restored = Store::open(Database::open(f.dir.path().into()).await?).await?;
    assert_eq!(restored.active.load().version, 1);
    f.store
        .db
        .run(|conn| {
            conn.execute_batch("DROP TRIGGER fail")?;
            Ok(())
        })
        .await?;
    assert!(f.import("retry", 6, &changed).await?);
    assert_eq!(f.store.active.load().version, 2);
    Ok(())
}

#[tokio::test]
async fn upgrade_v1_and_import_multiple_files() -> Result<()> {
    let dir = tempdir()?;
    let conn = rusqlite::Connection::open(dir.path().join("timetablebot.db"))?;
    conn.execute_batch("PRAGMA application_id=0x54544254; PRAGMA user_version=1;")?;
    let store = Store::open(Database::open(dir.path().into()).await?).await?;
    let mut files = Vec::new();
    for (n, day) in ["10", "11"].iter().enumerate() {
        let path = dir.path().join(format!("{n}.csv"));
        let csv = format!(
            "Date;Group;Les;Subg;Name;Subj_type;Themas;Subject;Aud;CafID\r\n{day}-02-2024;A 1;6;;Smith;L;;\"A;B\"; room;123\r\n"
        );
        fs::write(&path, csv)?;
        files.push(path.to_str().unwrap().into());
    }
    assert!(store.import("split".into(), 2, files).await?);
    let text = store.active.load().answer(Group, "A1", date(), false, true);
    assert!(text.contains("ВОСКРЕСЕНЬЕ - 11.02.2024"));
    assert_eq!(text.matches("6. 18:05-19:35 (L) A;B room Smith").count(), 2);
    Ok(())
}

#[tokio::test]
#[ignore = "manual release benchmark"]
async fn benchmark_schedule() -> Result<()> {
    use chrono::{Datelike, Days};
    use std::{fmt::Write, hint::black_box, time::Instant};
    let dir = tempdir()?;
    let path = dir.path().join("benchmark.csv");
    let today = crate::schedule::today();
    let monday = today - Days::new(today.weekday().num_days_from_monday().into());
    let mut csv = format!("{}\n", SOURCE.lines().next().unwrap());
    for day in 0..10 {
        let date = monday + Days::new(day + 2 * (day / 5));
        for group in 0..200 {
            for slot in 1..=5 {
                writeln!(
                    csv,
                    "А{group};{};{slot};0;Тест {group};ЛК;;Алгебра; ауд. {group}",
                    date.format("%-d-%m-%Y")
                )?;
            }
        }
    }
    fs::write(&path, WINDOWS_1251.encode(&csv).0)?;

    let files = vec![path.to_str().unwrap().into()];
    let store = Store::open(Database::open(dir.path().into()).await?).await?;
    let start = Instant::now();
    assert!(store.import("one".into(), 10000, files.clone()).await?);
    let import = start.elapsed();
    let start = Instant::now();
    assert!(!store.import("two".into(), 10000, files.clone()).await?);
    let compare = start.elapsed();
    let changed = csv.replacen("Алгебра", "Физика", 100);
    fs::write(&path, WINDOWS_1251.encode(&changed).0)?;
    drop(csv);
    drop(changed);
    let start = Instant::now();
    assert!(store.import("three".into(), 10000, files).await?);
    let update = start.elapsed();
    drop(store);
    let start = Instant::now();
    let store = Store::open(Database::open(dir.path().into()).await?).await?;
    let restore = start.elapsed();
    let start = Instant::now();
    for _ in 0..100_000 {
        black_box(
            store
                .active
                .load()
                .answer(Group, "А100", today, false, true),
        );
    }
    let cached = start.elapsed() / 100_000;
    println!(
        "import={import:?} compare={compare:?} update={update:?} restore={restore:?} cached={cached:?}"
    );
    if let Ok(status) = fs::read_to_string("/proc/self/status")
        && let Some(line) = status.lines().find(|line| line.starts_with("VmHWM:"))
    {
        println!("{line}");
    }
    Ok(())
}

mod users;

mod queue;

#[tokio::test]
async fn concurrent_reports_are_published_as_complete_files() -> Result<()> {
    use crate::export::{Report, Selection};
    let f = Fixture::new().await?;
    let request = || {
        f.store.export(
            f.dir.path().into(),
            Selection::One(Teacher, NAME.into()),
            Report::Excel(None),
        )
    };
    let (a, b, c) = tokio::try_join!(request(), request(), request())?;
    assert_eq!(a, b);
    assert_eq!(b, c);
    let path = &a[0];
    assert!(fs::read(path)?.starts_with(b"PK"));
    assert_eq!(fs::read_dir(path.parent().unwrap())?.count(), 1);
    Ok(())
}

#[tokio::test]
async fn unnamed_group_events_are_preserved_without_fake_teachers() -> Result<()> {
    let f = Fixture::empty().await?;
    let header = SOURCE.lines().next().unwrap();
    let input = format!(
        "{header}\nА101;5-02-2024;1;0;;;;Практика; \nА101;5-02-2024;2;0; ;Экз.; ;Анализ; зал\n"
    );
    f.import("events", 2, &input).await?;
    let snapshot = f.store.active.load();
    assert_eq!(snapshot.lessons.len(), 2);
    assert!(snapshot.lessons.iter().all(|l| l.teacher.is_empty()));
    let answer = snapshot.answer(Group, GROUP, date(), false, false);
    assert!(answer.contains("Практика") && answer.contains("Анализ"));
    let invalid = input.replace(";;;;", ";Иванов;;;");
    assert!(f.import("invalid", 2, &invalid).await.is_err());
    Ok(())
}

#[tokio::test]
async fn source_order_breaks_ties_across_restarts() -> Result<()> {
    let f = Fixture::empty().await?;
    let header = SOURCE.lines().next().unwrap();
    let input = format!(
        "{header}\nБ102;5-02-2024;1;0;Петров П.П.;ГК;;Б; зал\nА101;5-02-2024;1;0;Петров П.П.;ЛК;;А; зал\nА101;5-02-2024;1;0;Иванов;ПЗ;;В; зал\n"
    );
    f.import("parallel", 3, &input).await?;
    // Import a different period and verify retained tie-breaks after reopening.
    let later = format!("{header}\nБ102;1-03-2024;2;0;Другой;ЛК;;Тест; зал");
    f.import("later", 1, &later).await?;
    let reopened = Store::open(Database::open(f.dir.path().into()).await?).await?;
    let snapshot = reopened.active.load();
    assert!(
        snapshot
            .answer(Group, GROUP, date(), false, true)
            .contains("Петров П.П. зал Иванов")
    );
    assert!(
        snapshot
            .answer(Teacher, NAME, date(), false, true)
            .contains("А101 гр. Б102 гр.")
    );
    assert!(snapshot.workload(NAME, date()).contains("ГК - 1"));
    Ok(())
}

mod exports;

mod load;
