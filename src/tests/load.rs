//! Offline mixed workload. No network, external database or sender is used.
use super::*;
use chrono::Days;
use std::{fmt::Write, time::Instant};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "manual release load test"]
async fn import_under_load() -> Result<()> {
    const USERS: i64 = 5_000;
    const GROUPS: i64 = 500;
    const ROWS: usize = GROUPS as usize * 50;
    let dir = tempdir()?;
    let path = dir.path().join("load.csv");
    let today = crate::schedule::today();
    let monday = crate::schedule::monday(today);
    let mut csv = format!("{}\n", SOURCE.lines().next().unwrap());
    for day in 0..10 {
        let date = monday + Days::new(day + 2 * (day / 5));
        for group in 0..GROUPS {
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
    let files = vec![path.display().to_string()];
    let store = Store::open(Database::open(dir.path().into()).await?).await?;
    assert!(
        store
            .import_on("base".into(), ROWS, files.clone(), today)
            .await?
    );
    store
        .db
        .run(|conn| {
            let tx = conn.transaction()?;
            {
                let mut profile = tx.prepare("INSERT INTO users VALUES (?1,'telegram',?1,1,?2)")?;
                let mut subscription =
                    tx.prepare("INSERT INTO subscriptions VALUES (?,'group',?)")?;
                for id in 1..=USERS {
                    profile.execute([id, (id / GROUPS) % 2])?;
                    subscription.execute(rusqlite::params![id, format!("А{}", id % GROUPS)])?;
                }
            }
            tx.commit()?;
            Ok(())
        })
        .await?;
    // Change the first lesson of each group. All profiles must get exactly one pair.
    let mut edited = String::new();
    for (i, line) in csv.lines().enumerate() {
        if i <= GROUPS as usize * 5 && i % 5 == 1 {
            writeln!(edited, "{}", line.replace("ауд. ", "зал "))?;
        } else {
            writeln!(edited, "{line}")?;
        }
    }
    fs::write(&path, WINDOWS_1251.encode(&edited).0)?;
    for (key, changed) in [("changed", true), ("identical", false)] {
        let start = Instant::now();
        let import = store.import_on(key.into(), ROWS, files.clone(), today);
        tokio::pin!(import);
        let mut delays = Vec::new();
        // Keep one SQLite probe outstanding and never cancel it at commit.
        let result = loop {
            let before = Instant::now();
            let probe = store.db.run(|conn| {
                let v: i64 = conn.query_row("SELECT version FROM active", [], |r| r.get(0))?;
                assert!((1..=2).contains(&v));
                Ok(())
            });
            tokio::pin!(probe);
            tokio::select! {
                status = &mut import => {
                    let elapsed = start.elapsed();
                    probe.await?;
                    delays.push(before.elapsed());
                    assert_eq!(status?,changed);
                    break elapsed;
                }
                read = &mut probe => {
                    read?;
                    delays.push(before.elapsed());
                }
            }
        };
        delays.sort_unstable();
        println!(
            "{key}: elapsed={result:?} reads={} max_db_read={:?}",
            delays.len(),
            delays.last().unwrap()
        );
    }
    store.db.run(|conn| {
        let (jobs,users,bytes): (i64,i64,i64) = conn.query_row(
            "SELECT count(*),count(DISTINCT user_id),sum(length(cast(body as blob))) FROM deliveries WHERE version=2 AND state='pending'",
            [],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?)))?;
        assert_eq!((jobs,users),(USERS*2,USERS));
        assert_eq!(conn.query_row("PRAGMA integrity_check",[],|r|r.get::<_,String>(0))?,"ok");
        assert!(!conn.prepare("PRAGMA foreign_key_check")?.exists([])?);
        println!("rows={ROWS} users={users} jobs={jobs} payload_bytes={bytes}");
        Ok(())
    }).await
}
