import json
import os
import sqlite3
import subprocess
import sys
from contextlib import closing
from pathlib import Path

import pytest

from ops import operations as ops

ROOT = Path(__file__).resolve().parents[1]


def cli(directory, *args):
    return subprocess.check_output(
        [ROOT / "target/debug/timetablebot", *args],
        env=dict(os.environ, TIMETABLE_DATA_DIR=str(directory)),
    )


def test_backup_live_wal_and_restore(tmp_path, monkeypatch):
    live = tmp_path / "live"
    csv = tmp_path / "test.csv"
    csv.write_text((ROOT / "integration/lessons.csv").read_text(), encoding="cp1251")
    cli(live, "import", "test", "6", csv)
    cli(live, "user", "telegram", "123", "subscribe", "А101")
    query = ["week", "group", "А101", "current", "2024-02-07"]
    expected = cli(live, *query)
    backups = tmp_path / "archive"

    def transfer(args, stdout, **kwargs):
        assert args == ops.SSH + ["snapshot"]
        ops.snapshot(live / ops.DB, stdout)

    with closing(sqlite3.connect(live / ops.DB)) as db:
        db.execute("PRAGMA journal_mode=WAL")
        db.execute("""INSERT INTO deliveries(version,user_id,part,channel,body)
                      VALUES(1,1,0,'telegram','demo')""")
        db.commit()
        db.execute("UPDATE deliveries SET body='uncommitted'")
        with monkeypatch.context() as patch:
            patch.setattr(subprocess, "run", transfer)
            ops.receive(backups)
    backup, = backups.glob("*.db")
    target = tmp_path / "restored"
    subprocess.run([sys.executable, ops.__file__, "restore", backup, target], check=True)
    assert cli(target, *query) == expected
    assert "А101" in cli(target, "user", "telegram", "123", "settings").decode()
    with closing(ops.reader(target / ops.DB)) as db:
        assert db.execute("SELECT state,body FROM deliveries").fetchall() == [("pending", "demo")]
    with pytest.raises(FileExistsError):
        ops.restore(backup, live)
    with closing(sqlite3.connect(backup)) as db:
        db.execute("PRAGMA user_version=5")
    with pytest.raises(ValueError):
        ops.restore(backup, tmp_path / "wrong")


def test_failed_transfer_is_not_published(tmp_path, monkeypatch):
    def interrupted(*args, stdout, **kwargs):
        stdout.write(b"partial")
        raise subprocess.TimeoutExpired("ssh", 900)

    monkeypatch.setattr(subprocess, "run", interrupted)
    with pytest.raises(subprocess.TimeoutExpired):
        ops.receive(tmp_path)
    assert not list(tmp_path.iterdir())


def test_alerts(tmp_path, monkeypatch):
    sent = []
    info = {}
    now = 2000000000
    monkeypatch.setattr(ops, "notify", sent.append)
    monkeypatch.setattr(ops.time, "time", lambda: now)
    monkeypatch.setattr(subprocess, "check_output", lambda *a, **kw: json.dumps(info))
    backup = tmp_path / "test.db"
    backup.touch()
    os.utime(backup, (now, now))
    ops.monitor(tmp_path)
    assert not sent
    now += 301
    ops.monitor(tmp_path)
    ops.monitor(tmp_path)
    assert len(sent) == 1 and "5 минут" in sent[0]
    info.update(age=11 * 86400, failed=["bad-release"])
    ops.monitor(tmp_path)
    ops.monitor(tmp_path)
    assert len(sent) == 2 and "10 суток" in sent[-1] and "bad-release" in sent[-1]
    info.update(age=0)
    ops.monitor(tmp_path)
    assert "снова" in sent[-1]
    now += 27 * 3600
    ops.monitor(tmp_path)
    assert "26 часов" in sent[-1]


def test_agent_reports_failed_update_even_after_revert(monkeypatch, capsys):
    import io

    class Probe:
        def open(self, url, timeout):
            assert url == "http://127.0.0.1:18447/ready"
            return io.BytesIO(b"86400")

    monkeypatch.setattr(ops, "build_opener", lambda *args: Probe())
    history = [{"ID": "revert", "Status": "successful"}, {"ID": "bad", "Status": "failed"}]
    monkeypatch.setattr(subprocess, "check_output", lambda *a, **kw: json.dumps(history))
    ops.status()
    assert json.loads(capsys.readouterr().out) == {"age": 86400, "failed": ["bad"]}


def test_missing_archive_and_mail_retry(tmp_path, monkeypatch):
    archive = tmp_path / "new"
    monkeypatch.setattr(subprocess, "check_output", lambda *a, **kw: b'{"age": 0}')
    def fail(body):
        raise OSError("SMTP offline")

    monkeypatch.setattr(ops, "notify", fail)
    with pytest.raises(OSError):
        ops.monitor(archive)
    sent = []
    monkeypatch.setattr(ops, "notify", sent.append)
    ops.monitor(archive)
    assert len(sent) == 1 and "26 часов" in sent[0]


def test_calendar_refresh_only_updates_registered_changes(tmp_path, monkeypatch):
    from ops import refresh

    with closing(sqlite3.connect(":memory:")) as db:
        db.executescript("""
            ATTACH ':memory:' AS registry;
            CREATE TABLE registry.calendars(group_id,teacher);
            CREATE TABLE schedule_changes(entity,name,version);
            INSERT INTO registry.calendars VALUES('А101',NULL),(NULL,'Петров');
            INSERT INTO schedule_changes VALUES ('teacher','Петров',1),
                ('group','А101',2), ('group','Б102',2), ('teacher','Петров',3);
        """)
        assert refresh.registered(db, 1, 2) == ["А101.ics"]
    name = "А101.ics"
    old = tmp_path / "old"
    new = tmp_path / "new"
    old.mkdir()
    new.mkdir()
    (old / name).write_bytes(b"old")
    (new / name).write_bytes(b"new")
    calls = []
    sha = refresh.file_id(b"old")

    def mock_api(token, path, body=None, method=None):
        if path == "ref/heads/main":
            return {"object": {"sha": "parent"}}
        if path == "trees/parent?recursive=1":
            return {"sha": "base", "truncated": False, "tree": [
                {"type": "blob", "path": "calendars/" + name, "sha": sha}]}
        calls.append((path, body, method))
        return {"sha": "updated"}

    monkeypatch.setattr(refresh, "api", mock_api)
    refresh.publish("test", old, new, [name], 2)
    assert [c[0] for c in calls] == ["trees", "commits", "refs/heads/main"]
    assert calls[-1][1]["force"] is False
    calls.clear()
    sha = refresh.file_id(b"new")
    refresh.publish("test", old, new, [name], 2)
    assert not calls
    sha = refresh.file_id(b"edited")
    with pytest.raises(RuntimeError):
        refresh.publish("test", old, new, [name], 2)
    assert not calls


def test_calendar_snapshot_retry_and_checkpoint(tmp_path, monkeypatch):
    from ops import refresh

    monkeypatch.setattr(refresh, "ROOT", tmp_path)
    monkeypatch.setattr(refresh.os, "chown", lambda *args: None)
    monkeypatch.setattr(refresh.os, "umask", lambda *args: None)
    for path in ("ops", "data", "source", "staging", "published", "logs"):
        (tmp_path / path).mkdir()
    state = tmp_path / "ops/calendar-version"
    state.write_text("1")
    with sqlite3.connect(tmp_path / "source/calendars_list.db") as db:
        db.executescript("CREATE TABLE calendars(group_id,teacher); INSERT INTO calendars VALUES ('A',NULL);")
    with sqlite3.connect(tmp_path / "data/timetablebot.db") as db:
        db.executescript("""
            CREATE TABLE active(version);
            INSERT INTO active VALUES (2);
            CREATE TABLE schedule_changes(entity,name,version);
            INSERT INTO schedule_changes VALUES ('group','A',2);
        """)

    def render(args, **kwargs):
        with sqlite3.connect(tmp_path / "staging/schedule.db") as snap:
            assert snap.execute("SELECT version FROM active").fetchone() == (2,)
        destination = tmp_path / "staging/refresh-2"
        destination.mkdir()
        (destination / "A.ics").write_bytes(b"calendar")

    monkeypatch.setattr(refresh.subprocess, "run", render)
    monkeypatch.setattr(refresh.subprocess, "check_output", lambda *a, **kw: b'{"Items":{"github_token":"test"}}')
    attempts = []

    def publish(token, old, destination, names, version):
        attempts.append((names, version))
        if len(attempts) == 1:
            raise RuntimeError("offline")

    monkeypatch.setattr(refresh, "publish", publish)
    refresh.refresh(False)
    with pytest.raises(RuntimeError, match="offline"):
        refresh.refresh(True)
    assert state.read_text() == "1"
    refresh.refresh(True)
    refresh.refresh(True)
    assert attempts == [(["A.ics"], 2)] * 2
    assert state.read_text() == "2"
    assert (tmp_path / "published/A.ics").read_bytes() == b"calendar"


def test_calendar_links_first_request_and_retry(tmp_path, monkeypatch):
    from ops import calendar_links as links
    from ops import refresh

    monkeypatch.setattr(refresh, "ROOT", tmp_path)
    for path in ("ops", "data", "source", "staging", "published", "logs"):
        (tmp_path / path).mkdir()
    with sqlite3.connect(tmp_path / "source/calendars_list.db") as db:
        db.execute("CREATE TABLE calendars(group_id,teacher,calendar_url)")
        db.execute("INSERT INTO calendars VALUES(NULL,?,?)", ("Петров П.П.", links.url("Петров П.П.")))
    with sqlite3.connect(tmp_path / "data/timetablebot.db") as db:
        db.executescript("""
            CREATE TABLE active(version);
            INSERT INTO active VALUES (1);
            CREATE TABLE users(id,platform,platform_id);
            INSERT INTO users VALUES (1,'telegram','123');
            CREATE TABLE subscriptions(user_id,entity,name);
            INSERT INTO subscriptions VALUES (1,'group','А101'),(1,'teacher','Петров П.П.');
        """)
    assert links.answer("vk_user", "123")[0].startswith("Нет сохраненных")
    calls = []

    def render(db, missing, output):
        assert missing == [("group", "А101")]
        (output / "А101.ics").write_bytes(b"ics")

    def publish(token, previous, new, names, version):
        calls.append(names)
        assert previous is None
        if len(calls) == 1:
            raise RuntimeError("offline")

    monkeypatch.setattr(links, "render", render)
    monkeypatch.setattr(refresh, "token", lambda: "offline")
    monkeypatch.setattr(refresh, "publish", publish)
    with pytest.raises(RuntimeError, match="offline"):
        links.answer("telegram", "123")
    lines = links.answer("telegram", "123")
    assert lines[0].startswith("Преподаватель Петров П.П.: " + links.BASE)
    assert "%20" in lines[0]
    assert lines[1] == "Группа А101: " + links.BASE + "%D0%90101.ics"
    assert (tmp_path / "published/А101.ics").read_bytes() == b"ics"
    assert links.answer("telegram", "123") == lines
    assert calls == [["А101.ics"], ["А101.ics"]]
    entry = json.loads((tmp_path / "logs/calendar.jsonl").read_text())
    assert entry["result"] == "registered" and entry["calendars"] == 1
    with pytest.raises(ValueError):
        links.url("../escape")
