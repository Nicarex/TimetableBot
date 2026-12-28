//! Offline migration from the normalized Python database. Never attach the source
//! to the writable connection or reuse Python's internal user IDs.
use crate::{Database, Store, users::Command};
use anyhow::{Context, Result, ensure};
use chrono::NaiveDate;
use rusqlite::{Connection, OpenFlags, TransactionBehavior, params};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::BufRead,
    path::{Path, PathBuf},
};

type Key = (String, String);
type Profiles = BTreeMap<Key, Profile>;

#[derive(PartialEq, Eq)]
struct Profile {
    notification: i64,
    lesson_time: i64,
    subscriptions: BTreeSet<(String, String)>,
}

fn read(conn: &Connection, python: bool) -> Result<Profiles> {
    let mut ids = BTreeMap::new();
    let mut profiles = Profiles::new();
    let mut users =
        conn.prepare("SELECT id,platform,platform_id,notification,lesson_time FROM users")?;
    let mut rows = users.query([])?;
    while let Some(row) = rows.next()? {
        let id: i64 = row.get(0)?;
        let key: Key = (row.get(1)?, row.get(2)?);
        crate::users::validate_profile(&key.0, &key.1)?;
        ensure!(!key.1.contains('\0'), "invalid platform ID");
        let notification = row.get(3)?;
        let lesson_time = row.get(4)?;
        ensure!(
            matches!(notification, 0 | 1) && matches!(lesson_time, 0 | 1),
            "invalid user flag"
        );
        let profile = Profile {
            notification,
            lesson_time,
            subscriptions: BTreeSet::new(),
        };
        ensure!(
            ids.insert(id, key.clone()).is_none() && profiles.insert(key, profile).is_none(),
            "duplicate profile"
        );
    }
    let sql = if python {
        "SELECT user_id,'group',group_id FROM user_groups UNION ALL
         SELECT user_id,'teacher',teacher FROM user_teachers"
    } else {
        "SELECT user_id,entity,name FROM subscriptions"
    };
    let mut subs = conn.prepare(sql)?;
    let mut rows = subs.query([])?;
    while let Some(row) = rows.next()? {
        let uid: i64 = row.get(0)?;
        let key = ids.get(&uid).context("orphaned subscription")?;
        let entity: String = row.get(1)?;
        let name: String = row.get(2)?;
        ensure!(
            matches!(entity.as_str(), "group" | "teacher")
                && !name.trim().is_empty()
                && !name.contains('\0'),
            "invalid subscription"
        );
        ensure!(
            profiles
                .get_mut(key)
                .unwrap()
                .subscriptions
                .insert((entity, name)),
            "duplicate subscription"
        );
    }
    Ok(profiles)
}

fn source(path: &Path) -> Result<Profiles> {
    let mut conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    conn.pragma_update(None, "trusted_schema", false)?;
    let tx = conn.transaction()?;
    ensure!(
        tx.query_row("PRAGMA quick_check", [], |r| r.get::<_, String>(0))? == "ok",
        "source integrity check failed"
    );
    let count: i64 = tx.query_row(
        "SELECT count(*) FROM sqlite_schema WHERE type='table'
         AND name IN ('users','user_groups','user_teachers')",
        [],
        |r| r.get(0),
    )?;
    ensure!(count == 3, "expected normalized Python user_settings.db");
    let mut legacy = tx.prepare(
        "SELECT 1 FROM sqlite_schema WHERE type='table'
         AND name IN ('email','vk_user','vk_chat','telegram','discord')",
    )?;
    ensure!(!legacy.exists([])?, "mixed Python schemas");
    read(&tx, true)
}

fn compatible(conn: &Connection, profiles: &Profiles) -> Result<bool> {
    let current = read(conn, false)?;
    ensure!(
        current.is_empty() || &current == profiles,
        "destination differs from source, use a separate database"
    );
    Ok(current.is_empty() && !profiles.is_empty())
}

fn apply(conn: &mut Connection, profiles: &Profiles) -> Result<bool> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if !compatible(&tx, profiles)? {
        return Ok(false);
    }
    {
        let mut user = tx.prepare(
            "INSERT INTO users(platform,platform_id,notification,lesson_time) VALUES (?,?,?,?)",
        )?;
        let mut sub =
            tx.prepare("INSERT INTO subscriptions(user_id,entity,name) VALUES (?,?,?)")?;
        for ((platform, id), p) in profiles {
            let uid = user.insert(params![platform, id, p.notification, p.lesson_time])?;
            for (entity, name) in &p.subscriptions {
                sub.execute(params![uid, entity, name])?;
            }
        }
    }
    ensure!(&read(&tx, false)? == profiles, "verification failed");
    tx.commit()?;
    Ok(true)
}

pub async fn migrate(root: PathBuf, path: PathBuf, write: bool) -> Result<()> {
    let profiles = crate::telemetry::blocking("migration.read", move || source(&path)).await?;
    let groups = profiles
        .values()
        .flat_map(|p| &p.subscriptions)
        .filter(|(kind, _)| kind == "group")
        .count();
    let teachers = profiles
        .values()
        .map(|p| p.subscriptions.len())
        .sum::<usize>()
        - groups;
    let count = profiles.len();
    let changed = if write {
        Database::open(root)
            .await?
            .run(move |conn| apply(conn, &profiles))
            .await?
    } else {
        crate::telemetry::blocking("migration.check", move || -> Result<bool> {
            let target = root.join("timetablebot.db");
            if !target.try_exists()? {
                return Ok(!profiles.is_empty());
            }
            let mut conn = Connection::open_with_flags(target, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
            let tx = conn.transaction()?;
            crate::database::check_current(&tx)?;
            compatible(&tx, &profiles)
        })
        .await?
    };
    let status = match (changed, write) {
        (false, _) => "unchanged",
        (true, false) => "would-import",
        (true, true) => "imported",
    };
    println!("{status} users={count} groups={groups} teachers={teachers}");
    Ok(())
}

// The Python reference process streams one record per profile in platform/ID
// order. Missing, duplicated and extra reference rows must never pass silently.
pub async fn shadow(
    path: PathBuf,
    date: NaiveDate,
    count: usize,
    files: Vec<String>,
) -> Result<()> {
    let dir = tempfile::tempdir()?;
    let store = Store::open(Database::open(dir.path().into()).await?).await?;
    store.import_on("shadow".into(), count, files, date).await?;
    let profiles = store
        .db
        .run(move |conn| {
            let profiles = source(&path)?;
            ensure!(!profiles.is_empty(), "no profiles to compare");
            apply(conn, &profiles)?;
            ensure!(
                !conn.prepare("SELECT 1 FROM deliveries")?.exists([])?,
                "unexpected deliveries"
            );
            Ok(profiles)
        })
        .await?;
    let mut input = std::io::stdin().lock().lines();
    let mut differences = [0usize; 5];
    let mut mismatched = 0;
    for (platform, id) in profiles.keys() {
        let line = input.next().context("missing Python reference")??;
        let (p, i, answers): (String, String, [String; 5]) =
            serde_json::from_str(&line).map_err(|_| anyhow::anyhow!("invalid Python reference"))?;
        ensure!((&p, &i) == (platform, id), "unexpected reference order");
        let mut different = false;
        for (index, command) in [
            Command::Settings,
            Command::Week(date, false),
            Command::Week(date, true),
            Command::Workload(date, false),
            Command::Workload(date, true),
        ]
        .into_iter()
        .enumerate()
        {
            let actual = store
                .user(platform, id, command)
                .await?
                .context("missing Rust reply")?;
            if actual != answers[index] {
                differences[index] += 1;
                different = true;
            }
        }
        mismatched += usize::from(different);
    }
    ensure!(input.next().is_none(), "extra Python reference");
    let [settings, week, next_week, workload, next_workload] = differences;
    println!(
        "profiles={} comparisons={} mismatched_profiles={mismatched} settings={settings} week={week} next_week={next_week} workload={workload} next_workload={next_workload}",
        profiles.len(),
        profiles.len() * 5
    );
    ensure!(mismatched == 0, "shadow mismatch");
    Ok(())
}

// Offline only. Compare one reference per non-empty entity/week and teacher/month.
pub fn archive(path: &str, count: usize) -> Result<()> {
    use crate::schedule::{Kind, Snapshot};
    let (rows, order) = crate::lesson::read(&[path.into()], Some(count))?;
    let snapshot = Snapshot::build(1, rows, order, crate::schedule::today());
    let mut checked = [0usize; 3];
    let mut differences = [0usize; 3];
    for line in std::io::stdin().lock().lines() {
        let (kind, name, date, with_time, without): (String, String, String, String, String) =
            serde_json::from_str(&line?).context("invalid archive reference")?;
        let date = date.parse::<NaiveDate>()?;
        let mut compare = |i: usize, actual: &str, expected: &str| {
            checked[i] += 1;
            differences[i] += usize::from(actual != expected);
        };
        match kind.as_str() {
            "group" | "teacher" => {
                let entity = if kind == "group" {
                    Kind::Group
                } else {
                    Kind::Teacher
                };
                let index = usize::from(entity == Kind::Teacher);
                for (time, expected) in [(true, with_time), (false, without)] {
                    compare(
                        index,
                        &snapshot.answer(entity, &name, date, false, time),
                        &expected,
                    );
                }
            }
            "month" => compare(2, &snapshot.workload(&name, date), &with_time),
            _ => anyhow::bail!("unknown reference kind"),
        }
    }
    ensure!(checked[0] > 0, "missing group references");
    println!(
        "{}",
        serde_json::json!({"checked":checked,"different":differences})
    );
    Ok(())
}

pub(crate) fn confirm_rollback(db: &Connection, path: &Path) -> Result<()> {
    ensure!(
        read(db, false)? == source(path)?,
        "restored profiles differ"
    );
    Ok(())
}
