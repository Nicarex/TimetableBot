use super::{Lesson, slots};
use crate::schedule::{Kind, TIMES};
use chrono::Utc;

// Fold at 75 octets including the continuation space, never inside a UTF-8 character.
pub(crate) fn line(out: &mut String, text: &str) {
    let mut width = 0;
    for c in text.chars() {
        if width + c.len_utf8() > 75 {
            out.push_str("\r\n ");
            width = 1;
        }
        out.push(c);
        width += c.len_utf8();
    }
    out.push_str("\r\n");
}

fn property(out: &mut String, key: &str, value: &str) {
    let text = value
        .replace('\\', "\\\\")
        .replace("\r\n", "\n")
        .replace(['\r', '\n'], "\\n")
        .replace(',', "\\,")
        .replace(';', "\\;");
    line(out, &format!("{key}:{text}"));
}

pub(crate) fn render(kind: Kind, name: &str, rows: &[&Lesson], version: i64) -> String {
    let mut out = String::new();
    let stamp = Utc::now().format("%Y%m%dT%H%M%SZ").to_string();
    for field in [
        "BEGIN:VCALENDAR",
        "VERSION:2.0",
        "PRODID:-//Nicarex//TimetableBot//RU",
        "CALSCALE:GREGORIAN",
        "METHOD:PUBLISH",
        "X-WR-TIMEZONE:Europe/Moscow",
        "REFRESH-INTERVAL;VALUE=DURATION:PT6H",
        "X-PUBLISHED-TTL:PT6H",
    ] {
        line(&mut out, field);
    }
    property(&mut out, "X-WR-CALNAME", name);
    let entity = match kind {
        Kind::Teacher => "преподавателя",
        Kind::Group => "группы",
    };
    property(
        &mut out,
        "X-WR-CALDESC",
        &format!("Расписание занятий для {entity} {name}"),
    );
    for field in [
        "BEGIN:VTIMEZONE",
        "TZID:Europe/Moscow",
        "BEGIN:STANDARD",
        "DTSTART:20141026T020000",
        "TZOFFSETFROM:+0400",
        "TZOFFSETTO:+0300",
        "TZNAME:MSK",
        "END:STANDARD",
        "END:VTIMEZONE",
    ] {
        line(&mut out, field);
    }
    for slot in slots(rows) {
        let first = slot[0];
        let date = first.day.format("%Y%m%d");
        let (start, end) = TIMES[first.slot as usize - 1].split_once('-').unwrap();
        line(&mut out, "BEGIN:VEVENT");
        property(
            &mut out,
            "UID",
            &format!("{}-{date}-{}-{name}@timetablebot", kind.label(), first.slot),
        );
        line(&mut out, &format!("SEQUENCE:{version}"));
        line(&mut out, &format!("DTSTAMP:{stamp}"));
        for (field, time) in [("DTSTART", start), ("DTEND", end)] {
            line(
                &mut out,
                &format!(
                    "{field};TZID=Europe/Moscow:{date}T{}00",
                    time.replace(':', "")
                ),
            );
        }
        line(&mut out, "TRANSP:OPAQUE");
        let mut summary = if first.kind.is_empty() {
            String::new()
        } else {
            format!("({}) ", first.kind)
        };
        let mut desc = if first.kind.is_empty() {
            String::new()
        } else {
            format!("Тип занятия: {}\n", first.kind)
        };
        if !first.topic.is_empty() {
            summary.push_str(&format!("{} ", first.topic));
            desc.push_str(&format!("Тема: {}\n", first.topic));
        }
        summary.push_str(&first.subject);
        desc.push_str(&format!("Предмет: {}\n", first.subject));
        match kind {
            Kind::Teacher => {
                summary.push_str(&first.room);
                let mut groups: Vec<_> = slot.iter().map(|r| r.group.as_str()).collect();
                groups.dedup();
                for group in &groups {
                    summary.push_str(&format!(" {group} гр."));
                }
                desc.push_str(&format!(
                    "Аудитория:{}\nГруппы: {}",
                    first.room,
                    groups.join(" ")
                ));
            }
            Kind::Group => {
                let mut teachers = Vec::new();
                let mut rooms = Vec::new();
                for row in slot {
                    if !rooms.contains(&row.room.as_str()) {
                        rooms.push(row.room.as_str());
                    }
                    if !teachers.contains(&row.teacher.as_str()) {
                        teachers.push(row.teacher.as_str());
                    }
                }
                let rooms = rooms.concat();
                summary.push_str(&rooms);
                desc.push_str(&format!(
                    "Аудитории:{rooms}\nПреподаватели: {}",
                    teachers.join(" ")
                ));
            }
        }
        property(&mut out, "SUMMARY", &summary);
        property(&mut out, "DESCRIPTION", &desc);
        line(&mut out, "END:VEVENT");
    }
    line(&mut out, "END:VCALENDAR");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folding_preserves_utf8_and_escapes_property_boundaries() {
        let mut output = String::new();
        let topic = "Ж".repeat(90);
        property(
            &mut output,
            "SUMMARY",
            &format!("{topic},;\\\r\nBEGIN:VEVENT"),
        );
        assert!(output.split("\r\n").all(|line| line.len() <= 75));
        assert_eq!(
            output.replace("\r\n ", ""),
            format!("SUMMARY:{topic}\\,\\;\\\\\\nBEGIN:VEVENT\r\n")
        );
    }
}
