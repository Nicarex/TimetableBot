"""One local socket request. Only subscriptions in the live database are eligible."""
import fcntl
import json
import os
import sqlite3
import subprocess
import sys
import tempfile
from contextlib import closing
from pathlib import Path
from urllib.parse import quote

if __package__:
    from . import refresh
else:
    sys.path.insert(0, str(Path(__file__).resolve().parent))
    import refresh

BASE = "https://raw.githubusercontent.com/Nicarex/timetablebot-files/main/calendars/"


def url(name):
    if not name.strip() or any(c in name for c in "/\\\0\r\n"):
        raise ValueError("invalid name")
    return BASE + quote(name, safe="") + ".ics"


def lookup(registry):
    return {("group" if group else "teacher", group or teacher): link
            for group, teacher, link in registry.execute(
                "SELECT group_id,teacher,calendar_url FROM calendars")}


def render(db, missing, output):
    root = refresh.ROOT
    with tempfile.TemporaryDirectory(dir=root / "staging") as tmp:
        work = Path(tmp)
        snapshot = work / "timetablebot.db"
        with closing(sqlite3.connect(snapshot)) as frozen:
            db.backup(frozen)
        os.chown(snapshot, 10001, 10001)
        os.chown(work, 10001, 10001)
        run = subprocess.run([
            "docker", "run", "--rm", "-i", "--network", "none", "--read-only",
            "--cap-drop=ALL", "--user", "10001:10001", "--security-opt", "no-new-privileges",
            "-v", f"{work}:/data", (root / "ops/image").read_text().strip(), "ical-batch"
        ], input=json.dumps(missing), text=True, stdout=subprocess.PIPE, check=True, timeout=30)
        paths = json.loads(run.stdout)
        if len(paths) != len(missing):
            raise ValueError("incomplete export")
        for (_, name), path in zip(missing, paths):
            source = (work / Path(path).relative_to("/data")).resolve()
            if not source.is_relative_to(work) or not source.is_file():
                raise ValueError("unexpected path")
            target = output / (name + ".ics")
            if not target.exists():
                tmpfile = output / ".next"
                tmpfile.write_bytes(source.read_bytes())
                tmpfile.replace(target)


def register(db, registry, targets):
    root = refresh.ROOT
    with (root / "ops/calendar.lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        known = lookup(registry)
        missing = [key for key in targets if key not in known]
        if not missing:
            return known
        names = {name for _, name in missing}
        if len(names) != len(missing) or names.intersection(name for _, name in known):
            raise ValueError("ambiguous calendar path")
        for name in names:
            url(name)
        version = db.execute("SELECT version FROM active").fetchone()[0]
        output = root / "staging" / f"new-{version}"
        output.mkdir(exist_ok=True)
        render(db, missing, output)
        refresh.publish(refresh.token(), None, output, [n + ".ics" for n in names], version)
        with registry:
            for kind, name in missing:
                path = root / "published" / (name + ".ics")
                tmp = path.with_name(".next")
                tmp.write_bytes((output / path.name).read_bytes())
                tmp.chmod(0o444)
                tmp.replace(path)
                registry.execute("INSERT INTO calendars(group_id,teacher,calendar_url) VALUES(?,?,?)",
                                 (name if kind == "group" else None,
                                  name if kind == "teacher" else None, url(name)))
        refresh.report("registered", schedule_version=version, calendars=len(missing))
        return lookup(registry)


def answer(platform, user):
    root = refresh.ROOT
    with closing(sqlite3.connect((root / "data/timetablebot.db").as_uri()+"?mode=ro", uri=True)) as db:
        targets = db.execute("""SELECT s.entity,s.name FROM subscriptions s
            JOIN users u ON u.id=s.user_id WHERE u.platform=? AND u.platform_id=?
            ORDER BY s.entity DESC,s.name""", (platform, user)).fetchall()
        if not targets:
            return ["Нет сохраненных параметров. Добавьте сначала преподавателя или группу."]
        with closing(sqlite3.connect((root / "source/calendars_list.db").as_uri()+"?mode=rw", uri=True)) as registry:
            known = lookup(registry)
            if any(key not in known for key in targets):
                known = register(db, registry, targets)
            lines = []
            for kind, name in targets:
                link = known[kind, name]
                if link != url(name):
                    raise ValueError("unexpected calendar URL")
                label = "Группа" if kind == "group" else "Преподаватель"
                lines.append(f"{label} {name}: {link}")
            lines.append("\nНа всякий случай, напоминаю, что копировать нужно только ссылку, "
                         "которая находится после двоеточия. Копировать ФИО преподавателя или номер группы не следует.")
            return lines


if __name__ == "__main__":
    os.umask(0o077)
    try:
        platform, user = json.loads(sys.stdin.buffer.read(4096))
        print(json.dumps(answer(platform, user)))
    except Exception as exc:
        refresh.report("failed")
        sys.exit("Calendar request failed: " + type(exc).__name__)
