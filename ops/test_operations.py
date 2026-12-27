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
