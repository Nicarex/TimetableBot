mod excel;
pub(crate) mod ical;

use crate::{lesson::Lesson, schedule::Kind, store::Store};
use anyhow::{Result, ensure};
use chrono::{Datelike, NaiveDate};
use opentelemetry::trace::FutureExt;
use std::{collections::HashMap, fs, io::Write, path::PathBuf};
use tempfile::NamedTempFile;
use tokio::sync::Semaphore;

static REPORTS: Semaphore = Semaphore::const_new(2);

#[derive(Clone, Copy)]
pub enum Report {
    Excel(Option<NaiveDate>),
    Calendar,
}

pub enum Selection {
    One(Kind, String),
    Batch(Vec<(Kind, String)>),
    Subscriptions(String, String),
}

impl Store {
    pub async fn export(
        &self,
        root: PathBuf,
        selection: Selection,
        report: Report,
    ) -> Result<Vec<PathBuf>> {
        let permit = REPORTS
            .acquire()
            .with_context(crate::telemetry::child("report.wait"))
            .await?;
        let active = self.active.clone();
        let (snapshot, targets) = match selection {
            Selection::Batch(targets) => (active.load_full(), targets),
            Selection::One(kind, name) => {
                ensure!(!name.trim().is_empty(), "empty schedule name");
                (active.load_full(), vec![(kind, name)])
            }
            Selection::Subscriptions(platform, id) => {
                self.db
                    .run(move |conn| {
                        let targets = crate::users::subscriptions(conn, &platform, &id)?;
                        Ok((active.load_full(), targets))
                    })
                    .await?
            }
        };
        ensure!(snapshot.version > 0, "no active schedule");
        ensure!(
            !targets.is_empty(),
            "Нет сохраненных групп или преподавателей"
        );
        crate::telemetry::blocking("report.generate", move || {
            crate::telemetry::tag(
                "format",
                match report {
                    Report::Excel(_) => "xlsx",
                    Report::Calendar => "ics",
                },
            );
            crate::telemetry::number("targets", targets.len() as i64);
            crate::telemetry::number("schedule_version", snapshot.version);
            // Keep the permit until the blocking work ends, even if the caller disconnects.
            let _permit = permit;
            let select = crate::telemetry::child("report.select_rows").attach();
            let dir = root.join("exports").join(snapshot.version.to_string());
            fs::create_dir_all(&dir)?;
            let mut paths = Vec::new();
            // One pass over the sorted snapshot for the entire subscription list.
            let mut selected: HashMap<_, Vec<&Lesson>> = targets
                .iter()
                .map(|(kind, name)| ((*kind, name.as_str()), Vec::new()))
                .collect();
            for row in &snapshot.lessons {
                if let Report::Excel(Some(month)) = report
                    && (row.day.year(), row.day.month()) != (month.year(), month.month())
                {
                    continue;
                }
                for key in [
                    (Kind::Group, row.group.as_str()),
                    (Kind::Teacher, row.teacher.as_str()),
                ] {
                    if let Some(rows) = selected.get_mut(&key) {
                        rows.push(row);
                    }
                }
            }
            drop(select);
            let render = crate::telemetry::child(match report {
                Report::Excel(_) => "excel.write_batch",
                Report::Calendar => "ical.write_batch",
            })
            .attach();
            for (kind, name) in &targets {
                let kind = *kind;
                let rows = &selected[&(kind, name.as_str())];
                if rows.is_empty() && matches!(report, Report::Excel(_)) {
                    continue;
                }
                let mut tmp = NamedTempFile::new_in(&dir)?;
                let suffix = match report {
                    Report::Excel(month) => {
                        excel::write(tmp.as_file_mut(), kind, name, rows, month.is_none())?;
                        match month {
                            Some(date) => format!("{}.xlsx", date.format("%Y-%m")),
                            None => "all.xlsx".into(),
                        }
                    }
                    Report::Calendar => {
                        let calendar = ical::render(kind, name, rows, snapshot.version);
                        tmp.write_all(calendar.as_bytes())?;
                        "calendar.ics".into()
                    }
                };
                let path = dir.join(format!("{}-{}-{suffix}", kind.label(), filename(name)));
                tmp.persist(&path)?;
                paths.push(path);
            }
            drop(render);
            ensure!(
                !paths.is_empty(),
                "Не найдено занятий за запрошенный период"
            );
            crate::telemetry::number("files", paths.len() as i64);
            Ok(paths)
        })
        .await
    }
}

fn filename(name: &str) -> String {
    use std::fmt::Write;
    let mut result = String::new();
    for ch in name.chars() {
        if ch.is_alphanumeric() || matches!(ch, '-' | '_' | '.' | ' ') {
            result.push(ch);
        } else {
            write!(result, "%{:x}%", ch as u32).unwrap();
        }
    }
    result
}

fn slots<'a>(rows: &'a [&'a Lesson]) -> impl Iterator<Item = &'a [&'a Lesson]> {
    rows.chunk_by(|a, b| (a.day, a.slot) == (b.day, b.slot))
}
