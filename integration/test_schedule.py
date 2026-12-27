"""Run separately from tests/ so its conftest cannot replace runtime packages."""

import sqlite3
from contextlib import closing
from unittest.mock import patch

import pendulum


def test_csv_to_group_schedule(tmp_path, monkeypatch):
    monkeypatch.chdir(tmp_path)
    # The application opens its log relative to the working directory on import.
    from other import convert_to_sql, create_required_dirs
    from timetable import timetable

    create_required_dirs()
    source = tmp_path / "downloads" / "lessons.csv"
    source.write_text(
        "Group;Date;Les;Subg;Name;Subj_type;Themas;Subject;Aud\n"
        "А 101;5-02-2024;1;0;Петров П.П.;ЛК;;Алгебра; ауд. 12\n",
        encoding="windows-1251",
    )
    now = pendulum.datetime(2024, 2, 7, 12, tz="Europe/Moscow")
    with patch.object(pendulum, "now", return_value=now):
        assert convert_to_sql(str(source.parent))
        db, = (tmp_path / "timetable-dbs").glob("*.db")
        with closing(sqlite3.connect(db)) as conn:
            assert conn.execute('SELECT "Group", Les FROM timetable').fetchall() == [
                ("А101", 1)
            ]
        result = timetable(group_id="А101")
        assert result.startswith("Группа А101\n")
        assert "05.02.2024" in result
        assert "1. 09:00-10:30 (ЛК) Алгебра ауд. 12 Петров П.П." in result
        assert timetable(group_id="А101") == result
