"""Run after cargo build, in the full Python integration environment."""

import os
import sqlite3
import subprocess
import sys
from contextlib import closing
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]


def test_python_shadow(tmp_path, monkeypatch):
    monkeypatch.chdir(tmp_path)
    import other

    monkeypatch.setattr(other, "read_config", lambda **kwargs: None)
    other.create_required_dirs()
    import sql_db

    sql_db.create_db_user_settings()
    source = tmp_path / "dbs/user_settings.db"
    with closing(sqlite3.connect(source)) as db:
        # A standalone backup can use rollback journaling even if the live DB uses WAL.
        db.execute("PRAGMA journal_mode=DELETE")
        for i, platform in enumerate(["telegram", "vk_user", "vk_chat", "discord", "email"], 1):
            user = "demo@example.org" if platform == "email" else "543210"
            db.execute("INSERT INTO users VALUES (?,?,?,?,?)", (i, platform, user, i % 2, i % 2))
            if platform != "discord":
                db.execute("INSERT INTO user_groups VALUES (?, 'А101')", (i,))
                db.execute("INSERT INTO user_teachers VALUES (?, 'Петров П.П.')", (i,))
        db.commit()
    csv = tmp_path / "lessons.csv"
    csv.write_text((ROOT / "integration/lessons.csv").read_text(encoding="utf-8"), encoding="cp1251")
    before = source.read_bytes()
    target = tmp_path / "must-not-exist"
    result = subprocess.run(
        [sys.executable, ROOT / "shadow.py", "--binary", ROOT / "target/debug/timetablebot",
         source, "2024-02-07", "6", csv],
        env={**os.environ, "TIMETABLE_DATA_DIR": str(target)}, capture_output=True, text=True,
        timeout=60,
    )
    assert result.returncode == 0, (result.stdout, result.stderr)
    assert "profiles=5 comparisons=25 mismatched_profiles=0" in result.stdout
    assert not target.exists()
    assert source.read_bytes() == before
    for private in ["543210", "demo@example.org", "А101", "Петров"]:
        assert private not in result.stdout + result.stderr
