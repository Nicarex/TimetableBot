use super::*;
use crate::{export::ical, schedule::Kind};
use opentelemetry::trace::FutureExt;
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::Read,
};

type Target = (Kind, String);
type Files = BTreeMap<String, (Option<String>, String)>;
// Journal the exact bytes (including DTSTAMP) before publishing. A retry after
// Git accepted the commit must be idempotent even across a new schedule import.
type Pending = (i64, bool, Vec<(String, String)>, Files);

fn url(name: &str) -> Result<String> {
    ensure!(
        !name.trim().is_empty() && !name.contains(['/', '\\', '\0', '\r', '\n']),
        "invalid calendar name"
    );
    const SAFE: &percent_encoding::AsciiSet = &NON_ALPHANUMERIC
        .remove(b'-')
        .remove(b'.')
        .remove(b'_')
        .remove(b'~');
    Ok(format!(
        "https://raw.githubusercontent.com/Nicarex/timetablebot-files/main/calendars/{}.ics",
        utf8_percent_encode(name, SAFE)
    ))
}

fn known(reg: &Connection) -> Result<BTreeMap<String, Kind>> {
    let mut result = BTreeMap::new();
    let mut query = reg.prepare("SELECT group_id,teacher,calendar_url FROM calendars")?;
    let mut rows = query.query([])?;
    while let Some(row) = rows.next()? {
        let group = row.get::<_, Option<String>>(0)?.filter(|s| !s.is_empty());
        let teacher = row.get::<_, Option<String>>(1)?.filter(|s| !s.is_empty());
        let (kind, name) = match (group, teacher) {
            (Some(g), None) => (Kind::Group, g),
            (None, Some(t)) => (Kind::Teacher, t),
            _ => bail!("ambiguous registry entry"),
        };
        ensure!(
            url(&name)? == row.get::<_, String>(2)?,
            "unexpected calendar URL"
        );
        ensure!(
            result.insert(name, kind).is_none(),
            "duplicate calendar path"
        );
    }
    Ok(result)
}

fn field<'a>(event: &'a str, key: &str) -> Option<&'a str> {
    event.lines().find_map(|s| s.strip_prefix(key))
}

fn slot(event: &str) -> Result<String> {
    if let Some(start) = field(event, "DTSTART;TZID=Europe/Moscow:") {
        return Ok(start.to_string());
    }
    let utc = field(event, "DTSTART:").context("missing Moscow or UTC start")?;
    let time = chrono::NaiveDateTime::parse_from_str(utc, "%Y%m%dT%H%M%SZ")?;
    Ok((time + chrono::Duration::hours(3))
        .format("%Y%m%dT%H%M%S")
        .to_string())
}

fn unfold(text: &str) -> String {
    text.replace("\r\n", "\n")
        .replace("\n ", "")
        .replace("\n\t", "")
}

fn retain(old: &str, new: &str) -> Result<String> {
    let previous = unfold(old);
    ensure!(
        previous.starts_with("BEGIN:VCALENDAR\n") && previous.trim_end().ends_with("END:VCALENDAR"),
        "invalid previous calendar"
    );
    let mut slots = BTreeMap::new();
    for block in previous.split("\nBEGIN:VEVENT\n").skip(1) {
        let event = block
            .split_once("\nEND:VEVENT")
            .context("unterminated event")?
            .0;
        let uid = field(event, "UID:").context("missing UID")?;
        let seq = field(event, "SEQUENCE:").unwrap_or("0").parse::<u64>()?;
        ensure!(!uid.is_empty() && !uid.contains('\r'));
        ensure!(
            slots.insert(slot(event)?, (uid, seq)).is_none(),
            "ambiguous slot"
        );
    }
    let current = unfold(new);
    let mut output = String::new();
    let mut seen = BTreeSet::new();
    let mut lines = current.lines();
    while let Some(line) = lines.next() {
        ical::line(&mut output, line);
        if line != "BEGIN:VEVENT" {
            continue;
        }
        let fields: Vec<_> = lines.by_ref().take_while(|s| *s != "END:VEVENT").collect();
        let event = fields.join("\n");
        let prior = slots.get(&slot(&event)?);
        for value in fields {
            if let Some(uid) = value.strip_prefix("UID:") {
                let id = prior.map_or(uid, |p| p.0);
                ensure!(seen.insert(id.to_owned()), "duplicate event UID");
                ical::line(&mut output, &format!("UID:{id}"));
            } else if let Some(seq) = value.strip_prefix("SEQUENCE:")
                && let Some((_, old)) = prior
            {
                let next = seq
                    .parse::<u64>()?
                    .max(old.checked_add(1).context("sequence overflow")?);
                ical::line(&mut output, &format!("SEQUENCE:{next}"));
            } else {
                ical::line(&mut output, value);
            }
        }
        ical::line(&mut output, "END:VEVENT");
    }
    Ok(output)
}

fn prepare(
    root: &Path,
    db: &Connection,
    reg: &Connection,
    request: Option<&(String, String)>,
) -> Result<(Vec<Target>, Pending)> {
    let read = crate::telemetry::child("calendar.version").attach();
    crate::database::check_current(db)?;
    let version: i64 = db.query_row("SELECT version FROM active", [], |row| row.get(0))?;
    drop(read);
    let mut registry = crate::telemetry::sync("calendar.registry_read", || known(reg))?;
    let selection = crate::telemetry::child("calendar.select").attach();
    let mut selected = vec![];
    let mut targets = vec![];
    if let Some((platform, user)) = request {
        targets = crate::users::subscriptions(db, platform, user)?;
        for (kind, name) in &targets {
            url(name)?;
            match registry.insert(name.clone(), *kind) {
                Some(k) => ensure!(k == *kind, "ambiguous calendar path"),
                None => selected.push((*kind, name.clone())),
            }
        }
    } else {
        let last = fs::read_to_string(root.join("ops/calendar-version"))?
            .trim()
            .parse::<i64>()?;
        ensure!((0..=version).contains(&last), "verify calendar checkpoint");
        let mut query=db.prepare("SELECT DISTINCT entity,name FROM schedule_changes WHERE version>? AND version<=? ORDER BY name")?;
        let mut rows = query.query([last, version])?;
        while let Some(row) = rows.next()? {
            let name: String = row.get(1)?;
            if let Some(kind) = registry.get(&name)
                && kind.label() == row.get::<_, String>(0)?
            {
                selected.push((*kind, name));
            }
        }
    }
    drop(selection);
    let mut files = Files::new();
    if !selected.is_empty() {
        let snapshot = crate::telemetry::sync("schedule.restore", || crate::store::restore(db))?;
        let _span = crate::telemetry::child("calendar.render_batch").attach();
        for (kind, name) in &selected {
            let rows: Vec<_> = snapshot
                .lessons
                .iter()
                .filter(|r| match kind {
                    Kind::Group => r.group == *name,
                    Kind::Teacher => r.teacher == *name,
                })
                .collect();
            let text = ical::render(*kind, name, &rows, version);
            let pair = if request.is_some() {
                (None, text)
            } else {
                let path = root.join("published").join(format!("{name}.ics"));
                ensure!(path.symlink_metadata()?.is_file(), "invalid published file");
                let old = fs::read_to_string(path)?;
                let updated = retain(&old, &text)?;
                (Some(old), updated)
            };
            files.insert(name.clone(), pair);
        }
    }
    let entries = selected
        .into_iter()
        .map(|(k, n)| (k.label().to_string(), n))
        .collect();
    Ok((targets, (version, request.is_some(), entries, files)))
}

fn report(root: &Path, result: &str, version: i64, count: usize) {
    let mut entry = json!({"timestamp":chrono::Utc::now().to_rfc3339(),"level":if result=="failed"{"ERROR"}else{"INFO"},"event":"calendar_update","message":"Calendar publication","result":result,"schedule_version":version,"calendars":count});
    crate::telemetry::correlate(&mut entry);
    if fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(root.join("logs/calendar.jsonl"))
        .and_then(|mut log| writeln!(log, "{entry}"))
        .is_err()
    {
        eprintln!("calendar telemetry unavailable");
    }
}

fn finish(root: &Path, reg: &mut Connection, pending: &Pending) -> Result<()> {
    let (version, links, entries, files) = pending;
    for (name, (_, text)) in files {
        url(name)?;
        atomic(
            &root.join("published").join(format!("{name}.ics")),
            text.as_bytes(),
        )?;
    }
    if *links {
        let tx = reg.transaction()?;
        let existing = known(&tx)?;
        for (kind, name) in entries {
            let k = crate::parse_kind(kind)?;
            if let Some(prior) = existing.get(name) {
                ensure!(k == *prior);
                continue;
            }
            tx.execute(
                "INSERT INTO calendars(group_id,teacher,calendar_url) VALUES(?,?,?)",
                rusqlite::params![
                    (k == Kind::Group).then_some(name),
                    (k == Kind::Teacher).then_some(name),
                    url(name)?
                ],
            )?;
        }
        tx.commit()?;
    } else {
        atomic(
            &root.join("ops/calendar-version"),
            version.to_string().as_bytes(),
        )?;
    }
    report(
        root,
        if *links { "registered" } else { "processed" },
        *version,
        files.len(),
    );
    Ok(())
}

async fn process(root: &Path, request: Option<(String, String)>, publish: bool) -> Result<()> {
    let lock = crate::telemetry::sync("calendar.lock_open", || {
        fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(root.join("ops/calendar.lock"))
    })?;
    crate::telemetry::sync("calendar.lock", || lock.lock())?;
    let mut reg = crate::telemetry::sync("calendar.registry_open", || -> Result<_> {
        let reg = Connection::open_with_flags(
            root.join("source/calendars_list.db"),
            if publish {
                OpenFlags::SQLITE_OPEN_READ_WRITE
            } else {
                OpenFlags::SQLITE_OPEN_READ_ONLY
            },
        )?;
        reg.pragma_update(None, "trusted_schema", false)?;

        Ok(reg)
    })?;
    let result = process_locked(root, request, publish, &mut reg).await;
    crate::telemetry::measure("calendar.close", || drop((reg, lock)));
    result
}

async fn process_locked(
    root: &Path,
    request: Option<(String, String)>,
    publish: bool,
    reg: &mut Connection,
) -> Result<()> {
    let links = request.is_some();
    let journal = root.join("ops/calendar-pending.json");
    if crate::telemetry::sync("calendar.journal_check", || journal.try_exists())? {
        ensure!(publish, "pending publication exists");
        let pending: Pending =
            crate::telemetry::sync("calendar.journal_read", || -> Result<Pending> {
                Ok(serde_json::from_slice(&fs::read(&journal)?)?)
            })?;
        github::publish(pending.0, &pending.3).await?;
        crate::telemetry::sync("calendar.recover", || finish(root, reg, &pending))?;
        fs::remove_file(&journal)?;
    }
    let (targets, pending) = {
        let mut db = crate::telemetry::sync("calendar.database_open", || {
            reader(&root.join("data").join(DB))
        })?;
        let tx = crate::telemetry::sync("sqlite.begin", || db.transaction())?;
        let result = crate::telemetry::sync("calendar.prepare", || {
            prepare(root, &tx, reg, request.as_ref())
        });
        let close = crate::telemetry::child("calendar.database_close").attach();
        drop(tx);
        drop(db);
        drop(close);
        result?
    };
    crate::telemetry::number("schedule_version", pending.0);
    crate::telemetry::number("calendars", pending.3.len() as i64);
    if !links
        && crate::telemetry::sync("calendar.checkpoint", || {
            fs::read_to_string(root.join("ops/calendar-version"))
        })?
        .trim()
            == pending.0.to_string()
    {
        return Ok(());
    }
    if publish && (!links || !pending.3.is_empty()) {
        if !pending.3.is_empty() {
            crate::telemetry::sync("calendar.journal_write", || {
                atomic(&journal, &serde_json::to_vec(&pending)?)
            })?;
            github::publish(pending.0, &pending.3).await?;
        }
        crate::telemetry::sync("calendar.commit", || finish(root, reg, &pending))?;
        if !pending.3.is_empty() {
            fs::remove_file(journal)?;
        }
    }
    let _output = crate::telemetry::child("calendar.output").attach();
    if links {
        let mut lines = vec![];
        for (kind, name) in targets {
            let label = if kind == Kind::Group {
                "Группа"
            } else {
                "Преподаватель"
            };
            lines.push(format!("{label} {name}: {}", url(&name)?));
        }
        lines.push(if lines.is_empty(){"Нет сохраненных параметров. Добавьте сначала преподавателя или группу."}else{"\nНа всякий случай, напоминаю, что копировать нужно только ссылку, которая находится после двоеточия. Копировать ФИО преподавателя или номер группы не следует."}.into());
        println!("{}", serde_json::to_string(&lines)?);
    } else {
        println!("version={} calendars={}", pending.0, pending.3.len());
    }
    Ok(())
}

pub(super) async fn run(root: &Path, links: bool, publish: bool) -> Result<()> {
    let started = std::time::SystemTime::now();
    if publish
        && fs::read_to_string(root.join("ops/state"))
            .inspect_err(|_| crate::telemetry::poll_error("calendar.state", started))?
            .trim()
            != "live"
    {
        return Ok(());
    }
    let (request, headers) = if links {
        let decode = || -> Result<_> {
            let mut input = vec![];
            io::stdin().take(4097).read_to_end(&mut input)?;
            ensure!(input.len() <= 4096);
            // Accept the two-field format during rolling upgrades.
            if let Ok((platform, id, carrier)) =
                serde_json::from_slice::<(String, String, _)>(&input)
            {
                Ok((Some((platform, id)), carrier))
            } else {
                Ok((
                    Some(serde_json::from_slice(&input)?),
                    std::collections::HashMap::new(),
                ))
            }
        };
        decode().inspect_err(|_| crate::telemetry::poll_error("calendar.decode", started))?
    } else {
        (None, std::collections::HashMap::new())
    };
    crate::telemetry::request(
        if links {
            "calendar.lookup"
        } else {
            "calendar.refresh"
        },
        async {
            let result = process(root, request, publish).await;
            if publish && result.is_err() {
                report(root, "failed", 0, 0);
            }
            result
        },
    )
    .with_context(crate::telemetry::extract(&headers))
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn legacy_ids_survive_timezone_and_folding() -> Result<()> {
        let old = "BEGIN:VCALENDAR\nBEGIN:VEVENT\nUID:legacy\n -123\nDTSTART:20240205T060000Z\nSEQUENCE:9\nEND:VEVENT\nEND:VCALENDAR\n";
        let new = "BEGIN:VCALENDAR\nBEGIN:VEVENT\nUID:auto\nDTSTART;TZID=Europe/Moscow:20240205T090000\nSEQUENCE:2\nEND:VEVENT\nEND:VCALENDAR\n";
        let result = retain(old, new)?;
        assert!(result.contains("UID:legacy-123\r\n"));
        assert!(result.contains("SEQUENCE:10\r\n"));
        assert!(retain(old, &new.replace("090000", "100000"))?.contains("UID:auto"));
        assert!(url("../a").is_err());
        assert!(url("П. П.")?.ends_with("%D0%9F.%20%D0%9F..ics"));
        Ok(())
    }

    #[tokio::test]
    async fn registration_retry_and_incremental_refresh() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        for dir in ["published", "ops", "source", "logs"] {
            fs::create_dir(root.join(dir))?;
        }
        let store = crate::Store::open(crate::Database::open(root.join("data")).await?).await?;
        let csv = root.join("input.csv");
        let source = include_str!("../../integration/lessons.csv");
        let import = async |id: &str, source: &str| -> Result<()> {
            fs::write(&csv, encoding_rs::WINDOWS_1251.encode(source).0)?;
            store
                .import(id.into(), 6, vec![csv.display().to_string()])
                .await?;
            Ok(())
        };
        import("one", source).await?;
        store
            .user(
                "telegram",
                "123",
                crate::users::Command::Subscribe("А101 Петров П.П.".into()),
            )
            .await?;
        let db = reader(&root.join("data").join(DB))?;
        let mut reg = Connection::open(root.join("source/calendars_list.db"))?;
        reg.execute_batch("CREATE TABLE calendars(group_id,teacher,calendar_url)")?;
        let request = ("telegram".into(), "123".into());
        let (_, first) = prepare(root, &db, &reg, Some(&request))?;
        assert_eq!(first.3.len(), 2);
        let retry = serde_json::from_slice(&serde_json::to_vec(&first)?)?;
        finish(root, &mut reg, &first)?;
        finish(root, &mut reg, &retry)?;
        assert!(prepare(root, &db, &reg, Some(&request))?.1.3.is_empty());
        fs::write(root.join("ops/calendar-version"), "1")?;
        import("two", &source.replace("Геометрия", "Физика")).await?;
        process(root, None, false).await?;
        assert_eq!(fs::read_to_string(root.join("ops/calendar-version"))?, "1");
        let (_, next) = prepare(root, &db, &reg, None)?;
        assert_eq!(next.3.len(), 1);
        assert!(next.3["Петров П.П."].1.contains("Физика"));
        finish(root, &mut reg, &next)?;
        assert_eq!(fs::read_to_string(root.join("ops/calendar-version"))?, "2");
        assert!(prepare(root, &db, &reg, None)?.1.3.is_empty());
        Ok(())
    }
}
