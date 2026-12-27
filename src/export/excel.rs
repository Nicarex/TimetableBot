use super::{Lesson, slots};
use crate::schedule::{DAYS, Kind, MONTHS, TIMES};
use anyhow::Result;
use chrono::Datelike;
use rust_xlsxwriter::{Format, FormatAlign, FormatBorder, Formula, Workbook, Worksheet};
use std::{collections::BTreeMap, fs::File};

fn titlecase(text: &str) -> String {
    let mut chars = text.chars();
    format!(
        "{}{}",
        chars.next().unwrap().to_uppercase(),
        chars.as_str().to_lowercase()
    )
}

pub(super) fn write(
    file: &mut File,
    kind: Kind,
    name: &str,
    rows: &[&Lesson],
    all: bool,
) -> Result<()> {
    let mut book = Workbook::new();
    for month in
        rows.chunk_by(|a, b| (a.day.year(), a.day.month()) == (b.day.year(), b.day.month()))
    {
        let date = month[0].day;
        let label = format!(
            "{} {}",
            titlecase(MONTHS[date.month0() as usize]),
            date.year()
        );
        let sheet = book.add_worksheet();
        sheet.set_name(if all { &label } else { "Нагрузка" })?;
        write_sheet(sheet, kind, name, &label, month)?;
    }
    book.save_to_writer(file)?;
    Ok(())
}

fn write_sheet(
    sheet: &mut Worksheet,
    kind: Kind,
    name: &str,
    label: &str,
    rows: &[&Lesson],
) -> Result<()> {
    let cell = Format::new()
        .set_border(FormatBorder::Thin)
        .set_font_size(10)
        .set_text_wrap()
        .set_align(FormatAlign::Center)
        .set_align(FormatAlign::VerticalCenter);
    let left = cell.clone().set_align(FormatAlign::Left);
    let bold = cell.clone().set_bold().set_font_size(11);
    let header = bold.clone().set_background_color(0xD5E8F0);
    let title = bold
        .clone()
        .set_background_color(0x2980B9)
        .set_font_color(0xFFFFFF)
        .set_font_size(14);
    let total = bold.set_background_color(0xF0E68C);
    let (entity, others) = match kind {
        Kind::Teacher => ("Преподаватель", "Группы"),
        Kind::Group => ("Группа", "Преподаватель"),
    };
    sheet.merge_range(
        0,
        0,
        0,
        8,
        &format!("{entity}: {name} — Нагрузка за {label}"),
        &title,
    )?;
    sheet
        .set_row_height(0, 28)?
        .set_row_height(1, 32)?
        .set_freeze_panes(2, 0)?;
    let columns = [
        "Дата",
        "День недели",
        "Пара",
        "Время",
        "Предмет",
        "Тип занятия",
        "Аудитория",
        others,
        "Часы",
    ];
    for (col, width) in [14, 16, 7, 15, 32, 15, 15, 28, 9].into_iter().enumerate() {
        sheet.set_column_width(col as u16, width)?;
        sheet.write_string_with_format(1, col as u16, columns[col], &header)?;
    }
    let mut counts = BTreeMap::new();
    let mut hours = 0;
    let mut r = 2;
    for slot in slots(rows) {
        // Excel orders a group's parallel lessons by teacher before subgroup.
        let mut ordered = slot.to_vec();
        let other: fn(&Lesson) -> &str = match kind {
            Kind::Teacher => |lesson| &lesson.group,
            Kind::Group => |lesson| &lesson.teacher,
        };
        ordered.sort_by_key(|row| (other(row), row.subgroup));
        let first = ordered[0];
        let mut names: Vec<_> = ordered.iter().copied().map(other).collect();
        names.dedup();
        let date = first.day;
        let day = titlecase(DAYS[date.weekday().num_days_from_monday() as usize]);
        sheet.write_string_with_format(r, 0, date.format("%d.%m.%Y").to_string(), &cell)?;
        sheet.write_string_with_format(r, 1, day, &cell)?;
        sheet.write_number_with_format(r, 2, first.slot, &cell)?;
        sheet.write_string_with_format(r, 3, TIMES[first.slot as usize - 1], &cell)?;
        sheet.write_string_with_format(r, 4, &first.subject, &left)?;
        sheet.write_string_with_format(r, 5, &first.kind, &cell)?;
        sheet.write_string_with_format(r, 6, &first.room, &cell)?;
        sheet.write_string_with_format(r, 7, names.join(", "), &left)?;
        sheet.write_number_with_format(r, 8, first.hours(), &cell)?;
        let entry = counts.entry(&first.kind).or_insert((0u32, 0u32));
        entry.0 += 1;
        entry.1 += first.hours();
        hours += first.hours();
        r += 1;
    }
    // Zero-based row of the total equals the last data row in Excel notation.
    let last = r;
    let formula = |text: String, value: u32| Formula::new(text).set_result(value.to_string());
    sheet.merge_range(r, 0, r, 7, "ИТОГО", &total)?;
    sheet.write_formula_with_format(r, 8, formula(format!("=SUM(I3:I{last})"), hours), &total)?;
    r += 2;
    sheet.merge_range(r, 0, r, 2, "Итоги по типам занятий", &title)?;
    r += 1;
    for (col, text) in ["Тип занятия", "Кол-во пар", "Часы"].iter().enumerate()
    {
        sheet.write_string_with_format(r, col as u16, *text, &header)?;
    }
    r += 1;
    let start = r + 1;
    for (kind, (count, sum)) in counts {
        let n = r + 1;
        sheet.write_string_with_format(r, 0, kind, &left)?;
        sheet.write_formula_with_format(
            r,
            1,
            formula(format!("=COUNTIF(F$3:F${last},A{n})"), count),
            &cell,
        )?;
        sheet.write_formula_with_format(
            r,
            2,
            formula(format!("=SUMIF(F$3:F${last},A{n},I$3:I${last})"), sum),
            &cell,
        )?;
        r += 1;
    }
    sheet.write_string_with_format(r, 0, "ИТОГО", &total)?;
    sheet.write_formula_with_format(
        r,
        1,
        formula(format!("=SUM(B{start}:B{r})"), last - 2),
        &total,
    )?;
    sheet.write_formula_with_format(
        r,
        2,
        formula(format!("=SUM(C{start}:C{r})"), hours),
        &total,
    )?;
    Ok(())
}
