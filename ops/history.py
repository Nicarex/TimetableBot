"""Compare all occupied weeks and teacher months in archive_export.py CSVs."""
import argparse
import csv
import json
import os
import sqlite3
import subprocess
import sys
import tempfile
from concurrent.futures import ProcessPoolExecutor
from contextlib import chdir, closing
from datetime import datetime, timedelta
from functools import lru_cache
from pathlib import Path


class ReferenceDB(sqlite3.Connection):
    def close(self):
        # The legacy renderer closes every connection. Reuse this private
        # in-memory database for all queries within one snapshot.
        pass


def references(rows):
    import pendulum
    import timetable as legacy
    from logger import logger

    logger.remove()
    logger.disable("")
    db = sqlite3.connect(":memory:", factory=ReferenceDB)
    db.execute('CREATE TABLE timetable("Group" TEXT, Date TEXT, Les INTEGER, Subg INTEGER, Name TEXT, Subj_type TEXT, Themas TEXT, Subject TEXT, Aud TEXT)')
    db.executemany("INSERT INTO timetable VALUES (?,?,?,?,?,?,?,?,?)", rows)
    db.execute('CREATE INDEX by_group ON timetable("Group", Date, Les)')
    db.execute('CREATE INDEX by_teacher ON timetable(Name, Date, Les)')
    # Skip file cache via the built-in previous-schedule mode. Both selectors
    # refer to the same frozen snapshot.
    legacy.connection_to_sql = lambda *a, **kw: db
    legacy.get_latest_file = lambda *a: "."
    legacy.iglob = lambda *a: (".", ".")
    dates = {}
    weeks = set()
    months = set()
    for group, value, _, _, teacher, *_ in rows:
        if value not in dates:
            day = datetime.strptime(value, "%d-%m-%Y").date()
            dates[value] = (day - timedelta(days=day.weekday()), day.replace(day=1))
        monday, month = dates[value]
        weeks.add((monday, "group", group))
        if teacher:
            weeks.add((monday, "teacher", teacher))
            months.add((month, teacher))
    original = legacy.date_request
    try:
        legacy.date_request = lru_cache(maxsize=32)(original)
        current = None
        for day, kind, name in sorted(weeks):
            if current != day:
                current = day
                now = pendulum.datetime(day.year, day.month, day.day, 12, tz="Europe/Moscow")
                pendulum.now = lambda tz=None: now
                legacy.date_request.cache_clear()
            args = {"group_id" if kind == "group" else "teacher": name}
            yield [kind, name, day.isoformat(), *[
                legacy.timetable(**args, lesson_time=flag, use_previous_timetable_db="YES")
                for flag in (None, "NO")]]
        for day, teacher in sorted(months):
            now = pendulum.datetime(day.year, day.month, 1, 12, tz="Europe/Moscow")
            yield ["month", teacher, day.isoformat(), legacy.workload(teacher), ""]
    finally:
        legacy.date_request = original
        sqlite3.Connection.close(db)


def compare(pair):
    binary, path = pair
    with tempfile.TemporaryDirectory() as root, chdir(root):
        with path.open(encoding="cp1251", newline="") as stream:
            records = csv.reader(stream, delimiter=";")
            if next(records) != "Group Date Les Subg Name Subj_type Themas Subject Aud".split():
                raise ValueError("unexpected archive columns")
            rows = [[x or None for x in r] for r in records]
        # Legacy SQLite can contain NULL mandatory fields that live CSV import
        # deliberately rejects. Test their rendered Python text separately.
        partial = [r for r in rows if not r[7] or (not r[5] and any(
            (r[i] or "").strip() for i in (4, 6, 8)))]
        source = path
        if partial:
            source = Path(root) / "legacy.csv"
            with source.open("w", encoding="cp1251", newline="") as stream:
                writer = csv.writer(stream, delimiter=";")
                writer.writerow("Group Date Les Subg Name Subj_type Themas Subject Aud".split())
                for row in rows:
                    record = row.copy()
                    if not record[7]:
                        record[7] = "None"
                    if not record[5] and any((record[i] or "").strip() for i in (4, 6, 8)):
                        record[5] = "None"
                    writer.writerow(record)
        with subprocess.Popen([binary, "compare-archive", source, str(len(rows))],
                              text=True, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                              env=dict(os.environ, TOKIO_WORKER_THREADS="1")) as proc:
            try:
                for reference in references(rows):
                    proc.stdin.write(json.dumps(reference, ensure_ascii=False) + "\n")
                proc.stdin.close()
            except BrokenPipeError:
                proc.stdin = None
            result = proc.stdout.read()
            if proc.wait():
                return dict(snapshot=path.stem, rows=len(rows), error="Rust import or comparison")
            return dict(snapshot=path.stem, rows=len(rows), legacy_nulls=len(partial), **json.loads(result))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, default=Path("target/release/timetablebot"))
    parser.add_argument("--jobs", type=int, default=2)
    parser.add_argument("files", nargs="+", type=Path)
    args = parser.parse_args()
    binary = args.binary.resolve(strict=True)
    failed = False
    with ProcessPoolExecutor(args.jobs) as pool:
        for report in pool.map(compare, [(binary, f.resolve()) for f in args.files]):
            print(json.dumps(report), flush=True)
            failed |= "error" in report or any(report["different"])
    sys.exit(int(failed))
