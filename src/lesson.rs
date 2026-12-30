use std::{collections::HashSet, fs, path::Path};

use anyhow::{Context, Result, ensure};
use chrono::{Datelike, NaiveDate};
use encoding_rs::WINDOWS_1251;

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub struct Lesson {
    pub day: NaiveDate,
    pub slot: u8,
    pub group: String,
    pub subgroup: u32,
    pub teacher: String,
    pub kind: String,
    pub topic: String,
    pub subject: String,
    pub room: String,
}

pub fn read(files: &[String], expected: Option<usize>) -> Result<(Vec<Lesson>, Vec<usize>)> {
    ensure!(expected != Some(0) && !files.is_empty(), "empty export");
    let mut rows = Vec::new();
    for file in files {
        let start = rows.len();
        append(Path::new(file), &mut rows).with_context(|| format!("invalid CSV: {file}"))?;
        ensure!(rows.len() > start, "empty CSV: {file}");
    }
    if let Some(expected) = expected {
        ensure!(
            rows.len() == expected,
            "expected {expected} records, got {}",
            rows.len()
        );
    }
    // Keep a canonical multiset for diffing and the Python tie-break order for rendering.
    let mut indexed: Vec<_> = rows.into_iter().enumerate().collect();
    indexed.sort_by(|a, b| a.1.cmp(&b.1));
    Ok(indexed.into_iter().map(|(index, row)| (row, index)).unzip())
}

fn append(path: &Path, rows: &mut Vec<Lesson>) -> Result<()> {
    let bytes = fs::read(path)?;
    let (text, malformed) = WINDOWS_1251.decode_without_bom_handling(&bytes);
    ensure!(
        !malformed && !bytes.contains(&0x98) && !bytes.contains(&0),
        "invalid Windows-1251"
    );
    ensure!(
        bytes.is_ascii() || std::str::from_utf8(&bytes).is_err(),
        "expected Windows-1251, got UTF-8"
    );
    // csv accepts EOF inside a quoted field. Escaped quotes occur in pairs.
    ensure!(
        bytes
            .iter()
            .filter(|&&b| b == b'"')
            .count()
            .is_multiple_of(2),
        "unclosed quote"
    );
    let mut reader = csv::ReaderBuilder::new()
        .delimiter(b';')
        .from_reader(text.as_bytes());
    let headers = reader.headers()?;
    ensure!(
        headers.iter().collect::<HashSet<_>>().len() == headers.len(),
        "duplicate column"
    );
    let columns = [
        "Group",
        "Date",
        "Les",
        "Subg",
        "Name",
        "Subj_type",
        "Themas",
        "Subject",
        "Aud",
    ];
    let mut indices = [0; 9];
    for (index, column) in indices.iter_mut().zip(columns) {
        *index = headers
            .iter()
            .position(|v| v == column)
            .with_context(|| format!("missing {column}"))?;
    }
    for (n, record) in reader.records().enumerate() {
        let record = record?;
        let fields = indices.map(|i| &record[i]);
        rows.push(parse(fields).with_context(|| format!("record {}", n + 1))?);
    }
    Ok(())
}

fn parse(fields: [&str; 9]) -> Result<Lesson> {
    let [
        group,
        date,
        slot,
        subgroup,
        teacher,
        kind,
        topic,
        subject,
        room,
    ] = fields;
    ensure!(
        !group.trim().is_empty()
            && !subject.trim().is_empty()
            && (!kind.trim().is_empty()
                || (kind.is_empty() && [teacher, topic, room].iter().all(|v| v.trim().is_empty()))),
        "missing lesson field"
    );
    let day = NaiveDate::parse_from_str(date, "%d-%m-%Y")?;
    ensure!((1..=9999).contains(&day.year()), "invalid year");
    let slot = slot.parse()?;
    ensure!((1..=6).contains(&slot), "invalid lesson number");
    Ok(Lesson {
        day,
        slot,
        group: group.replace(' ', ""),
        subgroup: if subgroup.is_empty() {
            0
        } else {
            subgroup.parse()?
        },
        teacher: if teacher.trim().is_empty() {
            String::new()
        } else {
            teacher.into()
        },
        kind: kind.into(),
        topic: topic.into(),
        subject: subject.into(),
        room: room.into(),
    })
}

impl Lesson {
    pub fn hours(&self) -> u32 {
        match self.kind.as_str() {
            "ГК" | "Консультация" | "Проверка" => 1,
            _ => 2,
        }
    }
}
