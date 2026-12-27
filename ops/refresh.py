"""Publish only changed, previously registered calendar paths after an import."""
import argparse
import hashlib
import json
import os
import sqlite3
import subprocess
import sys
from datetime import datetime, timezone
from contextlib import closing
from pathlib import Path
from urllib.request import Request, urlopen

API = "https://api.github.com/repos/Nicarex/timetablebot-files/git/"
ROOT = Path("/opt/nomad/timebot-rust")


def report(result, **fields):
    entry = dict(timestamp=datetime.now(timezone.utc).isoformat(),
                 level="ERROR" if result == "failed" else "INFO",
                 event="calendar_update", message="Calendar publication", result=result, **fields)
    try:
        with (ROOT / "logs/calendar.jsonl").open("a", encoding="utf-8") as log:
            print(json.dumps(entry), file=log)
    except OSError:
        print("Calendar telemetry unavailable", file=sys.stderr)


def api(token, path, body=None, method=None):
    req = Request(API + path, headers={"Authorization": "Bearer " + token,
                  "Content-Type": "application/json", "User-Agent": "TimetableBot"},
                  data=None if body is None else json.dumps(body, ensure_ascii=False).encode(),
                  method=method)
    with urlopen(req, timeout=60) as response:
        return json.load(response)


def file_id(data):
    return hashlib.sha1(f"blob {len(data)}\0".encode() + data).hexdigest()


def registered(db, previous, version):
    changed = set(db.execute("SELECT DISTINCT entity,name FROM schedule_changes WHERE version>? AND version<=?",
                             (previous, version)))
    result = []
    for group, teacher in db.execute("SELECT group_id,teacher FROM registry.calendars"):
        if ("group" if group else "teacher", group or teacher) in changed:
            name = group or teacher
            if not name or "/" in name or "\\" in name:
                raise ValueError("invalid registered path")
            result.append(name + ".ics")
    return result


def publish(token, previous, new, names, version):
    head = api(token, "ref/heads/main")["object"]["sha"]
    tree = api(token, "trees/" + head + "?recursive=1")
    if tree["truncated"]:
        raise RuntimeError("incomplete remote tree")
    remote = {r["path"]: r["sha"] for r in tree["tree"] if r["type"] == "blob"}
    batch = []
    size = 0
    base = tree["sha"]
    for name in sorted(names):
        path = "calendars/" + name
        text = (new / name).read_bytes().decode("utf-8")
        if remote.get(path) == file_id(text.encode()):
            continue
        allowed = {None}
        if previous is not None:
            before = (previous / name).read_bytes()
            allowed = {file_id(before), file_id(before.replace(b"\r\n", b"\n"))}
        if remote.get(path) not in allowed:
            raise RuntimeError("published calendar changed externally")
        batch.append(dict(path=path, type="blob", mode="100644", content=text))
        size += len(text.encode())
        if size >= 3000000:
            base = api(token, "trees", dict(base_tree=base, tree=batch))["sha"]
            batch, size = [], 0
    if batch:
        base = api(token, "trees", dict(base_tree=base, tree=batch))["sha"]
    if base != tree["sha"]:
        commit = api(token, "commits", dict(message=f"Update calendars for timetable {version}",
                     tree=base, parents=[head]))
        api(token, "refs/heads/main", dict(sha=commit["sha"], force=False), "PATCH")


def token():
    creds = subprocess.check_output(["nomad", "var", "get", "-out=json", "nomad/jobs/timebot"],
                                    stderr=subprocess.DEVNULL)
    return json.loads(creds)["Items"]["github_token"]


def refresh(publish_changes):
    os.umask(0o077)
    state = ROOT / "ops/calendar-version"
    previous = int(state.read_text())
    with closing(sqlite3.connect((ROOT / "data/timetablebot.db").as_uri()+"?mode=ro", uri=True)) as db:
        db.execute("BEGIN")
        version = db.execute("SELECT version FROM active").fetchone()[0]
        if version <= previous:
            return
        db.execute("ATTACH DATABASE ? AS registry", ((ROOT / "source/calendars_list.db").as_uri()+"?mode=ro",))
        names = registered(db, previous, version)
        if names:
            snap = ROOT / "staging/schedule.db"
            with closing(sqlite3.connect(snap)) as frozen:
                db.backup(frozen)
            os.chown(snap, 10001, 10001)
    if names:
        destination = ROOT / f"staging/refresh-{version}"
        if not destination.exists():
            subprocess.run(["bash", ROOT / "ops/render.sh", str(version)], check=True, timeout=900)
        if publish_changes:
            old = ROOT / "published"
            publish(token(), old, destination, names, version)
            for name in names:
                tmp = old / ".next"
                tmp.write_bytes((destination / name).read_bytes())
                tmp.chmod(0o444)
                tmp.replace(old / name)
        snap.unlink()
    if publish_changes:
        tmp = state.with_suffix(".tmp")
        tmp.write_text(str(version))
        tmp.replace(state)
        report("processed", schedule_version=version, calendars=len(names))
    print(f"version={version} calendars={len(names)}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--publish", action="store_true")
    publish_changes = parser.parse_args().publish
    try:
        refresh(publish_changes)
    except Exception:
        if publish_changes:
            report("failed")
        raise
