"""Run explicitly after cargo build, separately from the Python app test suites."""

import json
import os
from pathlib import Path
import subprocess
from xml.etree import ElementTree
from zipfile import ZipFile

from icalendar import Calendar
import pytest

from integration.export_checks import cells, events

HERE = Path(__file__).resolve().parent
BOT = HERE.parent / "target/debug/timetablebot"
EXPECTED = json.loads((HERE / "expected.json").read_text(encoding="utf-8"))
TEACHER = "Петров П.П."
GROUP = "А101"
DATE = "2024-02-07"
SOURCE = (HERE / "lessons.csv").read_text(encoding="utf-8")


@pytest.fixture
def run(tmp_path):
    def command(*args):
        return subprocess.check_output(
            [BOT, *args], cwd=tmp_path, text=True,
            env={**os.environ, "TIMETABLE_DATA_DIR": str(tmp_path), "TIMETABLE_LOG_LEVEL": "warn"},
        ).strip()

    source = tmp_path / "input.csv"
    source.write_text(SOURCE, encoding="windows-1251")
    command("import", "base", "6", source)
    return command


def calendar(path):
    raw = Path(path).read_bytes()
    assert raw.endswith(b"END:VCALENDAR\r\n")
    for line in raw.split(b"\r\n"):
        assert len(line) <= 75
        line.decode("utf-8")
    cal = Calendar.from_ical(raw)
    assert str(cal["X-WR-TIMEZONE"]) == "Europe/Moscow"
    assert len(cal.walk("VTIMEZONE")) == 1
    return cal


def test_teacher_exports(run):
    single = run("excel", "teacher", TEACHER, "current", DATE)
    assert cells(single) == EXPECTED["excel"]
    full = run("excel", "teacher", TEACHER, "all")
    with ZipFile(full) as book:
        sheets = ElementTree.fromstring(book.read("xl/workbook.xml")).findall(".//{*}sheet")
        assert [s.get("name") for s in sheets] == ["Февраль 2024", "Март 2024"]
        sheet = ElementTree.fromstring(book.read("xl/worksheets/sheet1.xml"))
        assert float(sheet.findtext(".//{*}c[@r='I6']/{*}v")) == 5
    assert cells(full) == EXPECTED["excel"]
    march = cells(run("excel", "teacher", TEACHER, "next", DATE))
    assert cells(full, 2) == march
    assert march["I3"] == 2 and march["I4"] == "=SUM(I3:I3)"
    cal = calendar(run("ical", "teacher", TEACHER))
    assert events(cal) == EXPECTED["calendar"]


def test_group_and_subscriptions(run):
    user = ("user", "telegram", "123")
    run(*user, "subscribe", f"{TEACHER} {GROUP}")
    teacher, group = run(*user, "excel", "all").splitlines()
    assert cells(teacher) == EXPECTED["excel"]
    assert cells(group)["H4"] == "Иванова И.И., Петров П.П."
    assert cells(group)["I4"] == 2
    assert len(run(*user, "excel", "next", DATE).splitlines()) == 1
    teacher, group = run(*user, "ical").splitlines()
    assert events(calendar(teacher)) == EXPECTED["calendar"]
    lessons = events(calendar(group))
    assert len(lessons) == 3
    assert lessons[1][2].endswith("ауд. 20 ауд. 21")
    assert lessons[1][3].endswith("Преподаватели: Петров П.П. Иванова И.И.")


def test_update_and_cancel(run, tmp_path):
    def by_start():
        cal = calendar(run("ical", "group", GROUP))
        return {event.decoded("DTSTART").isoformat(): str(event["UID"]) for event in cal.walk("VEVENT")}

    original = by_start()
    assert len(set(original.values())) == 3
    assert original == by_start()
    updated = SOURCE.replace("7-02-2024;2;1", "13-02-2024;4;1").replace("Алгебра", "Физика")
    updated = "\n".join(line for line in updated.splitlines() if "12-02" not in line)
    source = tmp_path / "updated.csv"
    source.write_text(updated, encoding="windows-1251")
    run("import", "changed", "5", source)
    new = by_start()
    assert "2024-02-12T12:30:00+03:00" not in new
    assert "2024-02-13T14:40:00+03:00" in new
    assert new["2024-02-05T09:00:00+03:00"] == original["2024-02-05T09:00:00+03:00"]
    assert cells(run("excel", "teacher", TEACHER, "current", DATE))["E3"] == "Физика"
    source.write_text("\n".join(line for line in SOURCE.splitlines() if not line.startswith("А 101")),
                      encoding="windows-1251")
    run("import", "gone", "2", source)
    assert by_start() == {}
    with pytest.raises(subprocess.CalledProcessError):
        run("excel", "group", GROUP, "all")


def test_untrusted_text_and_long_utf8_lines(run, tmp_path):
    name = "../Тест"
    subject = "=1+2"
    topic = "Тема, с точкой; и \\ " + "длинное слово " * 12 + "\nEND:VEVENT"
    source = tmp_path / "quoted.csv"
    source.write_text(
        SOURCE.splitlines()[0] + "\n"
        + f'{GROUP};5-02-2024;6;0;{name};ЛК;"{topic}";{subject}; ауд. 12\n',
        encoding="windows-1251",
    )
    run("import", "quoted", "1", source)
    path = Path(run("excel", "teacher", name, "all"))
    assert path.parent == tmp_path / "exports" / "2"
    with ZipFile(path) as book:
        sheet = ElementTree.fromstring(book.read("xl/worksheets/sheet1.xml"))
        assert sheet.find(".//{*}c[@r='E3']/{*}f") is None
    assert cells(path)["E3"] == subject
    cal = calendar(run("ical", "teacher", name))
    event, = events(cal)
    assert event[1] == "2024-02-05T19:35:00+03:00"
    assert topic in event[2] and topic in event[3]
