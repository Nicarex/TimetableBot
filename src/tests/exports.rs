use super::*;
use crate::export::{Report, Selection};
use calamine::{Data, Reader, Xlsx, open_workbook};
use serde_json::{Value, json};
use std::path::Path;

fn cells(path: &Path, index: usize) -> Result<Value> {
    let mut book: Xlsx<_> = open_workbook(path)?;
    let name = &book.sheet_names()[index];
    let values = book.worksheet_range(name)?;
    let formulas = book.worksheet_formula(name)?;
    let mut out = json!({});
    for (r, c, value) in values.used_cells() {
        let key = format!("{}{}", (b'A' + c as u8) as char, r + 1);
        let formula = formulas
            .get_value((r as u32, c as u32))
            .filter(|s| !s.is_empty());
        out[key] = if let Some(f) = formula {
            json!(format!("={f}"))
        } else {
            match value {
                Data::Float(v) => json!(v),
                Data::Int(v) => json!(*v as f64),
                other => json!(other.to_string()),
            }
        };
    }
    Ok(out)
}

fn events(path: &Path) -> Result<Value> {
    let text = fs::read_to_string(path)?;
    assert!(text.ends_with("END:VCALENDAR\r\n"));
    assert!(text.split("\r\n").all(|l| l.len() <= 75));
    assert_eq!(text.matches("BEGIN:VTIMEZONE").count(), 1);
    let unfolded = text.replace("\r\n ", "");
    let mut result = vec![];
    for block in unfolded.split("BEGIN:VEVENT\r\n").skip(1) {
        let get = |key: &str| {
            block
                .lines()
                .find_map(|line| line.strip_prefix(key))
                .unwrap()
        };
        let time = |key: &str| {
            chrono::NaiveDateTime::parse_from_str(get(key), "%Y%m%dT%H%M%S")
                .unwrap()
                .format("%Y-%m-%dT%H:%M:%S+03:00")
                .to_string()
        };
        result.push(json!([
            time("DTSTART;TZID=Europe/Moscow:"),
            time("DTEND;TZID=Europe/Moscow:"),
            get("SUMMARY:"),
            get("DESCRIPTION:").replace("\\n", "\n")
        ]));
    }
    Ok(json!(result))
}

#[tokio::test]
async fn workbook_and_calendar_goldens() -> Result<()> {
    let f = Fixture::new().await?;
    let expected: Value = serde_json::from_str(include_str!("../../integration/expected.json"))?;
    f.store
        .user(
            "telegram",
            "123",
            crate::users::Command::Subscribe(format!("{NAME} {GROUP}")),
        )
        .await?;
    let export = |report| {
        f.store.export(
            f.dir.path().into(),
            Selection::Subscriptions("telegram".into(), "123".into()),
            report,
        )
    };
    let paths = export(Report::Excel(None)).await?;
    assert_eq!(paths.len(), 2);
    let mut book: Xlsx<_> = open_workbook(&paths[0])?;
    assert_eq!(book.sheet_names(), ["Февраль 2024", "Март 2024"]);
    assert_eq!(
        book.worksheet_range("Февраль 2024")?[(5, 8)].to_string(),
        "5"
    );
    assert_eq!(cells(&paths[0], 0)?, expected["excel"]);
    assert_eq!(cells(&paths[1], 0)?["H4"], "Иванова И.И., Петров П.П.");
    let march = export(Report::Excel(Some("2024-03-01".parse()?))).await?;
    assert_eq!(march.len(), 1);
    assert_eq!(cells(&paths[0], 1)?, cells(&march[0], 0)?);
    let paths = export(Report::Calendar).await?;
    assert_eq!(events(&paths[0])?, expected["calendar"]);
    let group = events(&paths[1])?;
    assert_eq!(group.as_array().unwrap().len(), 3);
    assert!(
        group[1][3]
            .as_str()
            .unwrap()
            .ends_with("Преподаватели: Петров П.П. Иванова И.И.")
    );
    Ok(())
}

#[tokio::test]
async fn untrusted_names_and_formulas() -> Result<()> {
    let f = Fixture::new().await?;
    let source = format!(
        "{}\n{GROUP};5-02-2024;6;0;../Тест;ЛК;\"{}\nEND:VEVENT\";=1+2; ауд. 12\n",
        SOURCE.lines().next().unwrap(),
        "тема ".repeat(50)
    );
    f.import("quoted", 1, &source).await?;
    let export = |report| {
        f.store.export(
            f.dir.path().into(),
            Selection::One(Teacher, "../Тест".into()),
            report,
        )
    };
    let paths = export(Report::Excel(None)).await?;
    assert_eq!(paths[0].parent().unwrap(), f.dir.path().join("exports/2"));
    assert_eq!(cells(&paths[0], 0)?["E3"], "=1+2");
    let events = events(&export(Report::Calendar).await?[0])?;
    assert_eq!(events[0][1], "2024-02-05T19:35:00+03:00");
    assert!(events[0][3].as_str().unwrap().contains("\nEND:VEVENT"));
    Ok(())
}
