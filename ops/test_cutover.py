import os
import sqlite3
import subprocess
import sys
from contextlib import closing
from pathlib import Path

import pytest

from ops.cutover import DB, ROOT, USERS

BINARY = ROOT / "target/debug/timetablebot"


def run(*args, check=True):
    return subprocess.run(
        [sys.executable, "-m", "ops.cutover", "--binary", BINARY, *args],
        cwd=ROOT, check=check, capture_output=True, text=True, timeout=90,
    )


def test_rehearsal_and_return(tmp_path):
    source = tmp_path / "source.db"
    with closing(sqlite3.connect(source)) as db:
        db.executescript("""
            CREATE TABLE users(id INTEGER PRIMARY KEY AUTOINCREMENT, platform TEXT,
                platform_id TEXT, notification INTEGER, lesson_time INTEGER,
                UNIQUE(platform,platform_id));
            CREATE TABLE user_groups(user_id INTEGER REFERENCES users, group_id TEXT);
            CREATE TABLE user_teachers(user_id INTEGER REFERENCES users, teacher TEXT);
            INSERT INTO users VALUES (71,'telegram','123',1,1);
            INSERT INTO user_groups VALUES (71,'А101');
        """)
    before = source.read_bytes()
    csv = tmp_path / "input.csv"
    text = (ROOT / "integration/lessons.csv").read_text()
    csv.write_text(text + "А101;8-02-2024;1;0;;;;Практика; \n", encoding="cp1251")
    stage = tmp_path / "stage"
    assert run("prepare", source, stage, "2024-02-07", "8", csv, check=False).returncode
    assert not stage.exists()
    result = run("prepare", source, stage, "2024-02-07", "7", csv)
    assert "mismatched_profiles=0" in result.stdout
    assert source.read_bytes() == before
    data = stage / "data"
    rust = data / DB
    for args in [("123", "clear"), ("123", "time", "off"),
                 ("456", "subscribe", "Б102 Петров П.П.")]:
        subprocess.run([BINARY, "user", "telegram", *args], check=True,
                       env=dict(os.environ, TIMETABLE_DATA_DIR=str(data)))
    out = tmp_path / "python"
    frozen = (stage / USERS).read_bytes()
    run("rollback", stage / USERS, rust, out)
    assert (stage / USERS).read_bytes() == frozen
    with closing(sqlite3.connect(out / USERS)) as db:
        assert db.execute("SELECT id,lesson_time FROM users WHERE platform_id='123'").fetchone() == (71, 0)
        assert db.execute("SELECT group_id FROM user_groups").fetchall() == [("Б102",)]
        assert db.execute("SELECT teacher FROM user_teachers").fetchall() == [("Петров П.П.",)]
    assert run("rollback", stage / USERS, rust, out, check=False).returncode
    with closing(sqlite3.connect(rust)) as db:
        db.execute("""INSERT INTO deliveries(version,user_id,part,channel,body)
                      VALUES(1,1,0,'telegram','test')""")
        db.commit()
    blocked = tmp_path / "blocked"
    assert run("rollback", stage / USERS, rust, blocked, check=False).returncode
    assert not blocked.exists()


def test_calendar_urls_and_uids(tmp_path):
    from urllib.parse import quote

    from icalendar import Calendar
    from constants import GITHUB_CALENDARS_BASE_URL
    from ops.calendars import rebuild, targets

    mapping = tmp_path / "list.db"
    previous = tmp_path / "previous"
    previous.mkdir()
    with closing(sqlite3.connect(mapping)) as db:
        db.execute("CREATE TABLE calendars(group_id,teacher,calendar_url)")
        for group, teacher in [("А101", None), (None, "Петров П.П."), ("Архив", None)]:
            filename = (group or teacher) + ".ics"
            url = GITHUB_CALENDARS_BASE_URL + quote(filename)
            db.execute("INSERT INTO calendars VALUES (?,?,?)", (group, teacher, url))
            (previous / filename).write_text(
                "BEGIN:VCALENDAR\nVERSION:2.0\nBEGIN:VEVENT\nUID:previous\n"
                "DTSTART:20240205T060000Z\nSEQUENCE:5\nEND:VEVENT\nEND:VCALENDAR\n")
        db.commit()
    csv = tmp_path / "input.csv"
    csv.write_text((ROOT / "integration/lessons.csv").read_text(), encoding="cp1251")
    subprocess.run([BINARY, "import", "test", "6", csv], check=True,
                   env=dict(os.environ, TIMETABLE_DATA_DIR=str(tmp_path)))
    target = tmp_path / "new"
    rebuild(BINARY, tmp_path / DB, mapping, previous, target)
    assert sorted(p.name for p in target.iterdir()) == sorted(p.name for p in previous.iterdir())
    for name in ("А101", "Петров П.П."):
        events = Calendar.from_ical((target / (name + ".ics")).read_bytes()).walk("VEVENT")
        assert events[0]["UID"] == "previous"
        assert int(events[0]["SEQUENCE"]) == 6
    assert not Calendar.from_ical((target / "Архив.ics").read_bytes()).walk("VEVENT")
    with closing(sqlite3.connect(mapping)) as db:
        db.execute("INSERT INTO calendars VALUES ('../other',NULL,'https://example.invalid')")
        db.commit()
    with pytest.raises(ValueError):
        targets(mapping)


def test_archive_old_group_column(tmp_path):
    import json
    from ops.archive_export import export

    source = tmp_path / "archive.db"
    with closing(sqlite3.connect(source)) as db:
        db.executescript("""
        CREATE TABLE timetable("Group-Utf",Date,Les,Subg,Name,Subj_type,Themas,Subject,Aud);
        INSERT INTO timetable VALUES('Demo','5-02-2024',1,0,'Example','ПЗ',NULL,'Demo',' зал');
        """)
    path = tmp_path / "archive.csv"
    path.write_bytes(export(source))
    assert b"Example" not in path.read_bytes()
    proc = subprocess.run([sys.executable, "-m", "ops.history", "--binary", BINARY,
                           "--jobs", "1", path], cwd=ROOT, capture_output=True, check=True)
    report = json.loads(proc.stdout)
    assert report["checked"] == [2, 2, 1]
    assert report["different"] == [0, 0, 0]
