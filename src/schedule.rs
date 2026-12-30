use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fmt::Write,
    sync::{Arc, OnceLock},
};

use chrono::{Datelike, Days, NaiveDate, Utc};

use crate::lesson::Lesson;

pub fn now() -> chrono::NaiveDateTime {
    // Moscow has used UTC+03 year-round since 2014.
    (Utc::now() + chrono::TimeDelta::hours(3)).naive_utc()
}

pub fn today() -> NaiveDate {
    now().date()
}

pub fn monday(date: NaiveDate) -> NaiveDate {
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
    workload: Vec<usize>,
    answers: [OnceLock<Arc<str>>; 2],
}

#[derive(Default)]
pub struct Snapshot {
    pub version: i64,
    pub lessons: Vec<Lesson>,
    order: Vec<usize>,
    weeks: HashMap<Key, Week>,
    pub names: BTreeSet<(Kind, String)>,
}

impl Snapshot {
    // The CSV has no semester identifier. Only its inclusive date range
    // replaces old rows. Both inputs are sorted by day, then lesson fields.
    pub fn merge_export(&self, rows: Vec<Lesson>, order: Vec<usize>) -> (Vec<Lesson>, Vec<usize>) {
        let first = rows.first().expect("validated nonempty export").day;
        let last = rows.last().unwrap().day;
        let left = self.lessons.partition_point(|r| r.day < first);
        let right = self.lessons.partition_point(|r| r.day <= last);
        if left == 0 && right == self.lessons.len() {
            return (rows, order);
        }

        // Compact retained source positions to a permutation for active_order.
        // Old and incoming rows never share a day, so only relative order matters.
        let mut removed = vec![false; self.order.len()];
        for &i in &self.order[left..right] {
            removed[i] = true;
        }
        let mut next = rows.len();
        let rank: Vec<_> = removed
            .into_iter()
            .map(|removed| {
                let value = next;
                next += usize::from(!removed);
                value
            })
            .collect();
        let retained = |i: &usize| rank[*i];
        let merged_order = self.order[..left]
            .iter()
            .map(retained)
            .chain(order)
            .chain(self.order[right..].iter().map(retained))
            .collect();
        let mut merged = Vec::with_capacity(next);
        merged.extend_from_slice(&self.lessons[..left]);
        merged.extend(rows);
        merged.extend_from_slice(&self.lessons[right..]);
        (merged, merged_order)
    }

    pub fn build(version: i64, lessons: Vec<Lesson>, order: Vec<usize>, date: NaiveDate) -> Self {
        let mut result = Self {
            version,
            lessons,
            order,
            weeks: HashMap::new(),
            names: BTreeSet::new(),
        };
        for (i, row) in result.lessons.iter().enumerate() {
            for key in keys(row) {
                result.weeks.entry(key).or_default().indices.push(i);
            }
        }
        for (key, week) in &mut result.weeks {
            // Python orders the week by group and subgroup, but workload
            // counts the first source row per teacher, date and lesson slot.
            if key.0 == Kind::Teacher {
                week.workload = week.indices.clone();
                week.workload.sort_unstable_by_key(|&i| {
                    let r = &result.lessons[i];
                    (r.day, r.slot, result.order[i])
                });
            }
            week.indices.sort_unstable_by_key(|&i| {
                let r = &result.lessons[i];
                (r.day, r.slot, &r.group, r.subgroup, result.order[i])
            });
        }
        let start = monday(date);
        for (key, week) in &result.weeks {
            result.names.insert((key.0, key.1.clone()));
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

pub const MONTHS: [&str; 12] = [
    "январь",
    "февраль",
    "март",
    "апрель",
    "май",
    "июнь",
    "июль",
    "август",
    "сентябрь",
    "октябрь",
    "ноябрь",
    "декабрь",
];

pub const DAYS: [&str; 7] = [
    "ПОНЕДЕЛЬНИК",
    "ВТОРНИК",
    "СРЕДА",
    "ЧЕТВЕРГ",
    "ПЯТНИЦА",
    "СУББОТА",
    "ВОСКРЕСЕНЬЕ",
];
pub const TIMES: [&str; 6] = [
    "09:00-10:30",
    "10:45-12:15",
    "12:30-14:00",
    "14:40-16:10",
    "16:25-17:55",
    "18:05-19:35",
];

fn lesson_end(slot: u8) -> chrono::NaiveTime {
    static ENDS: std::sync::LazyLock<[chrono::NaiveTime; 6]> = std::sync::LazyLock::new(|| {
        TIMES.map(|interval| {
            let (_, end) = interval.split_once('-').unwrap();
            chrono::NaiveTime::parse_from_str(end, "%H:%M").unwrap()
        })
    });
    ENDS[usize::from(slot) - 1]
}

// Python stringifies SQL NULL in group replies. Keep this legacy
// representation out of the stored data and teacher lookup index.
fn display(value: &str) -> &str {
    if value.is_empty() { "None" } else { value }
}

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
            write_slot(
                &mut out,
                key.0,
                first,
                std::iter::from_fn(|| rows.next_if(matches)),
            );
        }
    }
    out
}

// Compare exactly the visible lesson text, including shared lectures and subgroups.
// Never parse rendered answers: a CSV field may itself contain a line break.
fn write_slot<'a>(
    out: &mut String,
    kind: Kind,
    first: &'a Lesson,
    rest: impl Iterator<Item = &'a Lesson>,
) {
    write!(out, "({}) ", display(&first.kind)).unwrap();
    if !first.topic.is_empty() {
        write!(out, "{} ", first.topic).unwrap();
    }
    out.push_str(&first.subject);
    if kind == Kind::Teacher {
        out.push_str(&first.room);
    }
    for row in std::iter::once(first).chain(rest) {
        match kind {
            Kind::Teacher => write!(out, " {} гр.", row.group).unwrap(),
            Kind::Group => write!(out, "{} {}", row.room, display(&row.teacher)).unwrap(),
        }
    }
}

impl Snapshot {
    pub fn notification(
        &self,
        old: &Self,
        key: &Key,
        time: bool,
        at: chrono::NaiveDateTime,
    ) -> Option<String> {
        let mut slots = BTreeMap::new();
        for (side, snapshot) in [old, self].into_iter().enumerate() {
            let Some(week) = snapshot.weeks.get(key) else {
                continue;
            };
            let lesson = |&i: &usize| &snapshot.lessons[i];
            let slot = |i: &usize| (lesson(i).day, lesson(i).slot);
            for indices in week.indices.chunk_by(|a, b| slot(a) == slot(b)) {
                let mut text = String::new();
                write_slot(
                    &mut text,
                    key.0,
                    lesson(&indices[0]),
                    indices[1..].iter().map(lesson),
                );
                slots.entry(slot(&indices[0])).or_insert([None, None])[side] = Some(text);
            }
        }
        let mut out = String::new();
        for ((day, slot), [before, after]) in slots {
            if day < at.date() || before == after {
                continue;
            }
            let interval = TIMES[usize::from(slot) - 1];
            if day == at.date() && at.time() >= lesson_end(slot) {
                continue;
            }
            if out.is_empty() {
                out = header(key);
            }
            write!(out, "\n\n{} · {slot}-я пара", day.format("%d.%m.%Y")).unwrap();
            if time {
                write!(out, " · {interval}").unwrap();
            }
            match (before, after) {
                (Some(a), Some(b)) => write!(out, "\nБыло: {a}\nСтало: {b}"),
                (Some(a), None) => write!(out, "\nОтменено: {a}"),
                (None, Some(b)) => write!(out, "\nДобавлено: {b}"),
                _ => unreachable!(),
            }
            .unwrap();
        }
        (!out.is_empty()).then_some(out)
    }
}

impl Snapshot {
    pub fn workload(&self, teacher: &str, month: NaiveDate) -> String {
        let first = month.with_day(1).unwrap();
        let mut week = monday(first);
        let mut hours = 0;
        let mut counts: Vec<(&str, usize)> = Vec::new();
        let mut last = None;
        // A shared lecture counts once even if several groups attend.
        while week <= first || week.month() == month.month() {
            if let Some(rows) = self.weeks.get(&Key(Kind::Teacher, teacher.into(), week)) {
                for &index in &rows.workload {
                    let row = &self.lessons[index];
                    if row.day.month() != month.month() || last == Some((row.day, row.slot)) {
                        continue;
                    }
                    last = Some((row.day, row.slot));
                    hours += row.hours();
                    if let Some((_, count)) = counts.iter_mut().find(|(kind, _)| *kind == row.kind)
                    {
                        *count += 1;
                    } else {
                        counts.push((&row.kind, 1));
                    }
                }
            }
            week += chrono::TimeDelta::weeks(1);
        }
        let mut text = format!(
            "Преподаватель {teacher}\nИтого за {} - {hours} ч. занятий",
            MONTHS[month.month0() as usize]
        );
        if hours > 0 {
            text.push_str("\nТипы занятий:");
            for (kind, count) in counts {
                write!(text, "\n{kind} - {count}").unwrap();
            }
        }
        text
    }
}

pub fn html(text: &str) -> String {
    let mut result = String::new();
    for line in text.split('\n').map(str::trim) {
        if line.is_empty() {
            result.push_str("<br>");
            continue;
        }
        let (tag, style) = if line.starts_with("Группа ") || line.starts_with("Преподаватель ")
        {
            (
                "h2",
                "color: #2c3e50; border-bottom: 2px solid #3498db; padding-bottom: 5px; margin-top: 25px;",
            )
        } else if line.starts_with("Изменения в расписании ") {
            ("p", "")
        } else if ["Было: ", "Стало: ", "Отменено: ", "Добавлено: "]
            .iter()
            .any(|label| line.starts_with(label))
        {
            ("div", "padding: 3px 10px; color: #2c3e50;")
        } else if DAYS.iter().any(|d| line.starts_with(d)) {
            (
                "h3",
                "color: #2980b9; margin: 15px 0 5px 0; background-color: #eaf2f8; padding: 5px 10px; border-radius: 4px;",
            )
        } else if line.starts_with(|c: char| c.is_ascii_digit()) {
            if line.ends_with(". -") {
                ("div", "padding: 3px 10px; color: #bbb;")
            } else {
                (
                    "div",
                    "padding: 4px 10px; border-left: 3px solid #3498db; margin: 2px 0; background-color: #fafafa;",
                )
            }
        } else {
            ("p", "color: #999; font-style: italic;")
        };
        let escaped = line
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;");
        if style.is_empty() {
            write!(result, "<{tag}>{escaped}</{tag}>").unwrap();
        } else {
            write!(result, r#"<{tag} style="{style}">{escaped}</{tag}>"#).unwrap();
        }
    }
    result
}
