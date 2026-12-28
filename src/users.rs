use anyhow::{Result, ensure};
use chrono::{Months, NaiveDate};
use rusqlite::{Connection, OptionalExtension, params};

use crate::{
    schedule::{Kind, Snapshot},
    store::Store,
};

pub enum Command {
    Subscribe(String),
    Settings,
    Notifications(bool),
    LessonTime(bool),
    Clear,
    Week(NaiveDate, bool),
    Workload(NaiveDate, bool),
}

#[derive(Default)]
struct Targets {
    teachers: Vec<String>,
    groups: Vec<String>,
}

impl Targets {
    fn push(&mut self, kind: Kind, name: String) {
        match kind {
            Kind::Teacher => self.teachers.push(name),
            Kind::Group => self.groups.push(name),
        }
    }

    fn describe(&self, teacher: &str, group: &str) -> String {
        let mut lines = Vec::new();
        if !self.teachers.is_empty() {
            lines.push(format!("{teacher}: {}", self.teachers.join(" ")));
        }
        if !self.groups.is_empty() {
            lines.push(format!("{group}: {}", self.groups.join(" ")));
        }
        lines.join("\n")
    }

    fn load(conn: &Connection, id: i64) -> Result<Self> {
        let mut targets = Self::default();
        let mut query =
            conn.prepare("SELECT entity,name FROM subscriptions WHERE user_id=? ORDER BY name")?;
        let mut rows = query.query([id])?;
        while let Some(row) = rows.next()? {
            let kind = match row.get::<_, String>(0)?.as_str() {
                "teacher" => Kind::Teacher,
                "group" => Kind::Group,
                _ => anyhow::bail!("invalid subscription type"),
            };
            targets.push(kind, row.get(1)?);
        }
        Ok(targets)
    }
}

pub(crate) fn validate_profile(platform: &str, id: &str) -> Result<()> {
    ensure!(
        matches!(
            platform,
            "telegram" | "vk_chat" | "vk_user" | "email" | "discord"
        ),
        "unknown platform"
    );
    ensure!(!id.trim().is_empty(), "empty platform ID");
    Ok(())
}

pub fn subscriptions(conn: &Connection, platform: &str, id: &str) -> Result<Vec<(Kind, String)>> {
    validate_profile(platform, id)?;
    let uid = conn
        .query_row(
            "SELECT id FROM users WHERE platform=? AND platform_id=?",
            [platform, id],
            |row| row.get(0),
        )
        .optional()?;
    let Some(uid) = uid else {
        return Ok(Vec::new());
    };
    let targets = Targets::load(conn, uid)?;
    Ok(targets
        .teachers
        .into_iter()
        .map(|name| (Kind::Teacher, name))
        .chain(targets.groups.into_iter().map(|name| (Kind::Group, name)))
        .collect())
}

impl Store {
    // None corresponds to an unrecognized search, leaving fallback text to the adapter.
    pub async fn user(&self, platform: &str, id: &str, command: Command) -> Result<Option<String>> {
        validate_profile(platform, id)?;
        let platform = platform.to_owned();
        let id = id.to_owned();
        let active = self.active.clone();
        self.db
            .run(move |conn| {
                let tx = crate::telemetry::sync("sqlite.begin", || conn.transaction())?;
                let snapshot = active.load();
                crate::telemetry::number("schedule_version", snapshot.version);
                let operation = match &command {
                    Command::Week(..) => "schedule.render",
                    Command::Workload(..) => "workload.render",
                    Command::Subscribe(_) => "subscriptions.add",
                    Command::Clear => "subscriptions.clear",
                    Command::Settings => "settings.read",
                    _ => "settings.update",
                };
                let reply = crate::telemetry::sync(operation, || match command {
                    Command::Subscribe(request) => {
                        subscribe(&tx, &snapshot, &platform, &id, &request)
                    }
                    _ => handle(&tx, &snapshot, &platform, &id, command).map(Some),
                })?;
                crate::telemetry::sync("sqlite.commit", || tx.commit())?;
                Ok(reply)
            })
            .await
    }
}

fn subscribe(
    conn: &Connection,
    snapshot: &Snapshot,
    platform: &str,
    id: &str,
    request: &str,
) -> Result<Option<String>> {
    let length = request.chars().count();
    if length <= 2 {
        return Ok(None);
    }
    ensure!(snapshot.version > 0, "no active schedule");
    let matches: Vec<_> = snapshot
        .names
        .iter()
        .filter(|(_, name)| request.contains(name))
        .collect();
    if matches.is_empty() {
        let fragment: String = request
            .chars()
            .take(if length > 6 { length - 4 } else { length })
            .collect();
        let pattern = format!("%{fragment}%");
        let mut query = conn.prepare(
            "SELECT name FROM (
                SELECT 0 AS kind, group_id AS name FROM lessons WHERE version=?1 AND group_id LIKE ?2
                UNION
                SELECT 1, teacher FROM lessons WHERE version=?1 AND teacher != '' AND teacher LIKE ?2
             ) ORDER BY kind, name"
        )?;
        let mut suggestions = String::new();
        let mut rows = query.query(params![snapshot.version, pattern])?;
        while let Some(row) = rows.next()? {
            suggestions.push_str(&row.get::<_, String>(0)?);
            suggestions.push('\n');
        }
        return Ok(
            (!suggestions.is_empty()).then(|| format!("Возможно вы имели ввиду:\n{suggestions}"))
        );
    }
    conn.execute(
        "INSERT INTO users(platform,platform_id) VALUES (?,?) ON CONFLICT DO NOTHING",
        [platform, id],
    )?;
    let uid: i64 = conn.query_row(
        "SELECT id FROM users WHERE platform=? AND platform_id=?",
        [platform, id],
        |row| row.get(0),
    )?;
    let mut existing = Targets::default();
    let mut added = Targets::default();
    let mut insert = conn.prepare(
        "INSERT INTO subscriptions(user_id,entity,name) VALUES (?,?,?) ON CONFLICT DO NOTHING",
    )?;
    for (kind, name) in matches {
        let changed = insert.execute(params![uid, kind.label(), name])?;
        let target = if changed == 1 {
            &mut added
        } else {
            &mut existing
        };
        target.push(*kind, name.clone());
    }
    let saved = if platform == "vk_chat" {
        existing.describe("Преподаватели уже сохранены", "Группы уже сохранены")
    } else {
        existing.describe(
            "Для вас уже сохранены преподаватели",
            "Для вас уже сохранены группы",
        )
    };
    let new = added.describe("Добавлены преподаватели", "Добавлены группы");
    Ok(Some(
        [saved, new]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n"),
    ))
}

const NO_WEEK: &str = "Нет сохраненных групп или преподавателей для отправки расписания";
const NO_LOAD: &str = "Нет сохраненных преподавателей для отправки учебной нагрузки";

fn handle(
    conn: &Connection,
    snapshot: &Snapshot,
    platform: &str,
    id: &str,
    command: Command,
) -> Result<String> {
    use Command::*;
    let user = conn
        .query_row(
            "SELECT id,notification,lesson_time FROM users WHERE platform=? AND platform_id=?",
            [platform, id],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, bool>(1)?,
                    row.get::<_, bool>(2)?,
                ))
            },
        )
        .optional()?;
    let Some((uid, notify, time)) = user else {
        let message = match command {
            Settings => "Для вас нет сохраненных параметров".into(),
            Clear => concat!(
                "Невозможно удалить, так как для вас нет сохраненых параметров. ",
                "Добавьте сначала группу или преподавателя"
            )
            .into(),
            Week(..) => NO_WEEK.into(),
            Workload(..) => NO_LOAD.into(),
            Notifications(_) | LessonTime(_) => {
                let setting = if matches!(command, Notifications(_)) {
                    "уведомлений"
                } else {
                    "отображения времени занятий"
                };
                format!(
                    "Невозможно изменить настройки {setting}, так как для вас не найдено \
                     сохраненных параметров. Добавьте сначала группу или преподавателя"
                )
            }
            Subscribe(_) => unreachable!(),
        };
        return Ok(message);
    };
    let notification = |v| {
        if v {
            "включены"
        } else {
            "отключены"
        }
    };
    let display = |v| {
        if v {
            "включено"
        } else {
            "отключено"
        }
    };
    let status = |same| if same { "уже" } else { "успешно" };
    match command {
        Notifications(on) => {
            if !on {
                crate::queue::cancel(conn, uid)?;
            }
            conn.execute(
                "UPDATE users SET notification=? WHERE id=?",
                params![on, uid],
            )?;
            Ok(format!(
                "Уведомления {} {}",
                status(on == notify),
                notification(on)
            ))
        }
        LessonTime(on) => {
            conn.execute(
                "UPDATE users SET lesson_time=? WHERE id=?",
                params![on, uid],
            )?;
            Ok(format!(
                "Отображение времени занятий {} {}",
                status(on == time),
                display(on)
            ))
        }
        Clear => {
            crate::queue::cancel(conn, uid)?;
            let count = conn.execute("DELETE FROM subscriptions WHERE user_id=?", [uid])?;
            Ok(if count == 0 {
                "Нет сохраненных групп или преподавателей для удаления"
            } else {
                "Сохраненные группы и преподаватели успешно удалены"
            }
            .into())
        }
        Settings => {
            let targets = Targets::load(conn, uid)?;
            let mut lines = Vec::new();
            if !targets.groups.is_empty() {
                lines.push(format!("Сохранены группы: {}", targets.groups.join(" ")));
            }
            if !targets.teachers.is_empty() {
                lines.push(format!(
                    "Сохранены преподаватели: {}",
                    targets.teachers.join(" ")
                ));
            }
            if lines.is_empty() {
                lines.push("Нет сохраненных групп и преподавателей".into());
            }
            lines.push(format!("Уведомления {}", notification(notify)));
            lines.push(format!("Отображение времени занятий {}", display(time)));
            Ok(lines.join("\n"))
        }
        Week(date, next) | Workload(date, next) => {
            let targets = Targets::load(conn, uid)?;
            let workload = matches!(command, Workload(..));
            let mut result = String::new();
            let mut append = |text: &str| {
                if platform != "email" {
                    result.push_str("Cut\n");
                }
                result.push_str(text);
                result.push('\n');
            };
            if workload {
                let month = if next { date + Months::new(1) } else { date };
                for teacher in targets.teachers {
                    append(&snapshot.workload(&teacher, month));
                }
            } else {
                for (kind, names) in [
                    (Kind::Teacher, targets.teachers),
                    (Kind::Group, targets.groups),
                ] {
                    for name in names {
                        append(&snapshot.answer(kind, &name, date, next, time));
                    }
                }
            }
            if result.is_empty() {
                return Ok(if workload { NO_LOAD } else { NO_WEEK }.into());
            }
            if platform == "email" && !workload {
                result = crate::schedule::html(&result);
            }
            Ok(result)
        }
        Subscribe(_) => unreachable!(),
    }
}
