use std::{
    collections::{BTreeSet, HashMap},
    fmt::Write,
    sync::{Arc, OnceLock},
};

use chrono::{Datelike, Days, NaiveDate, Utc};

use crate::lesson::Lesson;

pub fn today() -> NaiveDate {
    // Moscow has used UTC+03 year-round since 2014.
    (Utc::now() + chrono::TimeDelta::hours(3)).date_naive()
}

fn monday(date: NaiveDate) -> NaiveDate {
    date - Days::new(date.weekday().num_days_from_monday().into())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub enum Kind {
    Group,
    Teacher,
}

impl Kind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Group => "group",
            Self::Teacher => "teacher",
        }
    }
}

#[derive(Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct Key(pub Kind, pub String, pub NaiveDate);

fn keys(row: &Lesson) -> impl Iterator<Item = Key> {
    let week = monday(row.day);
    [(Kind::Group, &row.group), (Kind::Teacher, &row.teacher)]
        .into_iter()
        .filter(|(_, name)| !name.is_empty())
        .map(move |(kind, name)| Key(kind, name.clone(), week))
}

// Merge sorted multisets. A move touches both its old and new week.
pub fn changes(old: &[Lesson], new: &[Lesson]) -> BTreeSet<Key> {
    use std::cmp::Ordering;
    let mut left = old.iter().peekable();
    let mut right = new.iter().peekable();
    let mut changed = BTreeSet::new();
    while let (Some(a), Some(b)) = (left.peek(), right.peek()) {
        match a.cmp(b) {
            Ordering::Less => changed.extend(keys(left.next().unwrap())),
            Ordering::Greater => changed.extend(keys(right.next().unwrap())),
            Ordering::Equal => {
                left.next();
                right.next();
            }
        }
    }
    changed.extend(left.chain(right).flat_map(keys));
    changed
}

#[derive(Default)]
struct Week {
    indices: Vec<usize>,
    answers: [OnceLock<Arc<str>>; 2],
}

#[derive(Default)]
pub struct Snapshot {
    pub version: i64,
    pub lessons: Vec<Lesson>,
    weeks: HashMap<Key, Week>,
}

impl Snapshot {
    pub fn build(version: i64, lessons: Vec<Lesson>, date: NaiveDate) -> Self {
        let mut result = Self {
            version,
            lessons,
            weeks: HashMap::new(),
        };
        for (i, row) in result.lessons.iter().enumerate() {
            for key in keys(row) {
                result.weeks.entry(key).or_default().indices.push(i);
            }
        }
        let start = monday(date);
        for (key, week) in &result.weeks {
            if key.2 == start || key.2 == start + Days::new(7) {
                for time in [true, false] {
                    result.cached(key, week, time);
                }
            }
        }
        result
    }

    pub fn answer(
        &self,
        kind: Kind,
        name: &str,
        date: NaiveDate,
        next: bool,
        time: bool,
    ) -> Arc<str> {
        let key = Key(
            kind,
            name.into(),
            monday(date) + Days::new(if next { 7 } else { 0 }),
        );
        match self.weeks.get(&key) {
            Some(week) => self.cached(&key, week, time),
            None => {
                let period = if next {
                    "следующую"
                } else {
                    "текущую"
                };
                format!("{}\nНе найдено занятий на {period} неделю", header(&key)).into()
            }
        }
    }

    fn cached(&self, key: &Key, week: &Week, time: bool) -> Arc<str> {
        week.answers[usize::from(time)]
            .get_or_init(|| {
                let rows = week.indices.iter().map(|&i| &self.lessons[i]);
                render(key, rows, time).into()
            })
            .clone()
    }
}

fn header(key: &Key) -> String {
    let title = match key.0 {
        Kind::Teacher => "Преподаватель",
        Kind::Group => "Группа",
    };
    format!("{title} {}", key.1)
}

const DAYS: [&str; 7] = [
    "ПОНЕДЕЛЬНИК",
    "ВТОРНИК",
    "СРЕДА",
    "ЧЕТВЕРГ",
    "ПЯТНИЦА",
    "СУББОТА",
    "ВОСКРЕСЕНЬЕ",
];
const TIMES: [&str; 6] = [
    "09:00-10:30",
    "10:45-12:15",
    "12:30-14:00",
    "14:40-16:10",
    "16:25-17:55",
    "18:05-19:35",
];

fn render<'a>(key: &Key, rows: impl Iterator<Item = &'a Lesson>, time: bool) -> String {
    let mut out = header(key);
    let mut rows = rows.peekable();
    for (offset, day) in DAYS.iter().enumerate() {
        if offset == 6 && rows.peek().is_none() {
            break;
        }
        let date = key.2 + Days::new(offset as u64);
        if offset != 0 {
            out.push('\n');
        }
        write!(out, "\n{day} - {}", date.format("%d.%m.%Y")).unwrap();
        for (i, interval) in TIMES.iter().enumerate() {
            let slot = i + 1;
            write!(out, "\n{slot}. ").unwrap();
            let matches = |r: &&Lesson| r.day == date && usize::from(r.slot) == slot;
            let Some(first) = rows.next_if(matches) else {
                out.push('-');
                continue;
            };
            if time {
                write!(out, "{interval} ").unwrap();
            }
            write!(out, "({}) ", first.kind).unwrap();
            if !first.topic.is_empty() {
                write!(out, "{} ", first.topic).unwrap();
            }
            out.push_str(&first.subject);
            if key.0 == Kind::Teacher {
                out.push_str(&first.room);
            }
            let mut current = Some(first);
            while let Some(row) = current {
                match key.0 {
                    Kind::Teacher => write!(out, " {} гр.", row.group).unwrap(),
                    Kind::Group => write!(out, "{} {}", row.room, row.teacher).unwrap(),
                }
                current = rows.next_if(matches);
            }
        }
    }
    out
}
