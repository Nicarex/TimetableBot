"""Run 'agent' on the Nomad host via a restricted SSH key. Other commands run off-site."""
import json
import os
import shutil
import smtplib
import sqlite3
import ssl
import subprocess
import sys
import tempfile
import time
from contextlib import closing
from email.message import EmailMessage
from pathlib import Path
from urllib.request import ProxyHandler, build_opener

DB = "timetablebot.db"
DATA = Path("/opt/nomad/timebot-rust/data")
SSH = ["ssh", "-oBatchMode=yes", "-oStrictHostKeyChecking=yes", "-oConnectTimeout=10",
       "-oServerAliveInterval=15", "-oServerAliveCountMax=3", "timebot-backup"]


def reader(path):
    return sqlite3.connect(path.resolve().as_uri() + "?mode=ro", uri=True)


def verify(path):
    with closing(reader(path)) as db:
        if (db.execute("PRAGMA application_id").fetchone() != (0x54544254,)
                or db.execute("PRAGMA user_version").fetchone() != (4,)
                or db.execute("PRAGMA integrity_check").fetchall() != [("ok",)]
                or db.execute("PRAGMA foreign_key_check").fetchone()):
            raise ValueError("invalid SQLite file or schema")
        if not db.execute("""
            SELECT 1 FROM versions v JOIN active a ON v.id=a.version
            WHERE v.row_count=(SELECT count(*) FROM lessons WHERE version=v.id)
        """).fetchone():
            raise ValueError("incomplete snapshot")
        for table in ("users", "subscriptions", "deliveries", "receipts", "channels"):
            db.execute(f"SELECT 1 FROM {table} LIMIT 1")


def snapshot(source, output):
    with tempfile.TemporaryDirectory() as tmp:
        path = Path(tmp) / DB
        with closing(reader(source)) as src, closing(sqlite3.connect(path)) as dst:
            src.backup(dst, pages=256)
            dst.execute("PRAGMA journal_mode=DELETE")
        verify(path)
        with path.open("rb") as stream:
            shutil.copyfileobj(stream, output)


def receive(directory):
    directory.mkdir(mode=0o700, parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=directory) as tmp:
        path = Path(tmp) / DB
        with path.open("xb") as output:
            subprocess.run(SSH + ["snapshot"], stdout=output, check=True, timeout=900)
            output.flush()
            os.fsync(output.fileno())
        verify(path)
        os.link(path, directory / time.strftime("%Y%m%dT%H%M%SZ.db", time.gmtime()))


def restore(source, directory):
    # Never overwrite a database or pair a backup with existing WAL/SHM files.
    verify(source)
    directory.mkdir(mode=0o700)
    try:
        with (directory / DB).open("xb") as output:
            snapshot(source, output)
            output.flush()
            os.fsync(output.fileno())
        verify(directory / DB)
    except Exception:
        shutil.rmtree(directory)
        raise


def status():
    result = {}
    try:
        with build_opener(ProxyHandler({})).open("http://127.0.0.1:18447/ready", timeout=4) as r:
            result["age"] = int(r.read(32))
    except (OSError, ValueError):
        pass
    deployments = json.loads(subprocess.check_output(
        ["nomad", "job", "deployments", "-json", "timebot-rust"], timeout=10))
    result["failed"] = [d["ID"] for d in deployments or [] if d["Status"] == "failed"]
    print(json.dumps(result))


def notify(body):
    msg = EmailMessage()
    msg["From"] = os.environ["MAIL_USERNAME"]
    msg["To"] = os.environ["ALERT_TO"]
    msg["Subject"] = "TimetableBot / Nomad"
    msg.set_content(body)
    with smtplib.SMTP_SSL(os.environ["SMTP_HOST"], 465, timeout=20,
                          context=ssl.create_default_context()) as server:
        server.login(msg["From"], os.environ["MAIL_PASSWORD"])
        server.send_message(msg)


def monitor(directory):
    directory.mkdir(mode=0o700, parents=True, exist_ok=True)
    now = int(time.time())
    state = directory / "monitor.json"
    old = json.loads(state.read_text()) if state.exists() else {}
    try:
        info = json.loads(subprocess.check_output(SSH + ["status"], timeout=30))
    except (OSError, subprocess.SubprocessError, ValueError):
        info = {}
    alerts = []
    down = None if "age" in info else old.get("down") or now
    if down and now - down >= 300:
        alerts.append("Нет ответа проверки готовности или агента более 5 минут")
    if info.get("age", 0) > 10 * 86400:
        alerts.append("Расписание не менялось более 10 суток")
    latest = max((p.stat().st_mtime for p in directory.glob("*.db")), default=0)
    if now - latest > 26 * 3600:
        alerts.append("Нет свежей резервной копии за 26 часов")
    failed = info.get("failed", old.get("failed", []))
    new = set(failed) - set(old.get("failed", []))
    messages = []
    if new:
        messages.append("Сбой развёртывания Nomad " + ", ".join(sorted(new)))
    if alerts != old.get("alerts", []):
        messages.extend(alerts or ["Проверки снова проходят"])
    if messages:
        notify("\n".join(messages))
    tmp = state.with_suffix(".tmp")
    tmp.write_text(json.dumps(dict(alerts=alerts, down=down, failed=failed)))
    tmp.replace(state)


if __name__ == "__main__":
    os.umask(0o077)
    args = sys.argv[1:]
    if args == ["agent"]:
        command = os.getenv("SSH_ORIGINAL_COMMAND")
        if command == "snapshot":
            snapshot(DATA / DB, sys.stdout.buffer)
        elif command == "status":
            status()
        else:
            sys.exit(2)
    elif len(args) == 2 and args[0] == "backup":
        receive(Path(args[1]))
    elif len(args) == 3 and args[0] == "restore":
        restore(Path(args[1]), Path(args[2]))
    elif len(args) == 2 and args[0] == "monitor":
        monitor(Path(args[1]))
    else:
        sys.exit("agent | backup DIR | restore FILE NEW_DIR | monitor DIR")
