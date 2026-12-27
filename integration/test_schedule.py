"""Run separately from tests/ so its conftest cannot replace runtime packages."""

import json
import sqlite3
from contextlib import closing
from pathlib import Path
from xml.etree import ElementTree
from zipfile import ZipFile

import pendulum
import pytest
from icalendar import Calendar

HERE = Path(__file__).resolve().parent
TEACHER = "Петров П.П."
GROUP = "А101"


def test_csv_import(schedule):
    with closing(sqlite3.connect(schedule)) as conn:
        rows = conn.execute(
            'SELECT "Group", Les, Subg FROM timetable WHERE "Group" = ? ORDER BY Les, Subg',
            (GROUP,),
        ).fetchall()
    assert rows == [(GROUP, 1, 0), (GROUP, 2, 1), (GROUP, 2, 2), (GROUP, 3, 0)]


@pytest.fixture
def schedule(tmp_path, monkeypatch):
    monkeypatch.chdir(tmp_path)
    now = pendulum.datetime(2024, 2, 7, 12, tz="Europe/Moscow")
    monkeypatch.setattr(pendulum, "now", lambda tz=None: now.in_timezone(tz or "UTC"))
    # Import after chdir and clock setup: logging and calendar setup run on import.
    import other

    monkeypatch.setattr(other, "read_config", lambda **kwargs: None)
    other.create_required_dirs()
    source = tmp_path / "downloads" / "lessons.csv"
    source.write_text((HERE / "lessons.csv").read_text(encoding="utf-8"), encoding="windows-1251")
    assert other.convert_to_sql(str(source.parent))
    db, = (tmp_path / "timetable-dbs").glob("*.db")
    return db


def check(key, actual):
    expected = json.loads((HERE / "expected.json").read_text(encoding="utf-8"))
    assert actual == expected[key]


@pytest.mark.parametrize("field, value", [("teacher", TEACHER), ("group_id", GROUP)])
@pytest.mark.parametrize("week", ["current", "next"])
def test_week(schedule, field, value, week):
    from timetable import timetable

    args = {field: value, "next": "YES" if week == "next" else None}
    result = timetable(**args)
    check(f"{field}_{week}", result)
    assert timetable(**args) == result


def test_settings(schedule):
    import sql_db

    sql_db.create_db_user_settings()
    user = {"telegram": "12345"}
    check("settings", [
        sql_db.search_group_and_teacher_in_request(f"{GROUP} {TEACHER}", **user),
        sql_db.display_saved_settings(**user),
        sql_db.enable_and_disable_notifications(disable="YES", **user),
        sql_db.enable_and_disable_lesson_time(disable="YES", **user),
        sql_db.display_saved_settings(**user),
        sql_db.getting_timetable_for_user(next="YES", **user),
        sql_db.delete_all_saved_groups_and_teachers(**user),
        sql_db.getting_timetable_for_user(**user),
    ])


def test_workload(schedule):
    from timetable import workload

    check("february", workload(teacher=TEACHER))
    check("march", workload(teacher=TEACHER, next="YES"))


def test_excel(schedule):
    from excel import create_excel_with_workload

    with ZipFile(create_excel_with_workload(teacher=TEACHER)) as book:
        strings = [item.findtext("{*}t") for item in ElementTree.fromstring(book.read("xl/sharedStrings.xml"))]
        sheet = ElementTree.fromstring(book.read("xl/worksheets/sheet1.xml"))
        cells = {}
        for cell in sheet.findall(".//{*}c"):
            value = cell.findtext("{*}v")
            if formula := cell.findtext("{*}f"):
                cells[cell.attrib["r"]] = "=" + formula
            elif value is not None:
                cells[cell.attrib["r"]] = strings[int(value)] if cell.get("t") == "s" else float(value)
        check("excel", cells)


def test_calendar(schedule):
    from calendar_timetable import create_calendar_file_with_timetable

    assert create_calendar_file_with_timetable(teacher=TEACHER)
    calendar = Calendar.from_ical((Path("calendars") / f"{TEACHER}.ics").read_bytes())
    assert str(calendar["X-WR-TIMEZONE"]) == "Europe/Moscow"
    check("calendar", sorted([
        event.decoded("DTSTART").isoformat(),
        event.decoded("DTEND").isoformat(),
        str(event["SUMMARY"]),
        str(event["DESCRIPTION"]),
    ] for event in calendar.walk("VEVENT")))
