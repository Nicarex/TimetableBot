"""Compare Python replies with a temporary Rust store. Run as a separate process."""

import argparse
import json
import shutil
import sqlite3
import subprocess
import sys
import tempfile
from contextlib import chdir, closing
from datetime import date
from functools import lru_cache
from pathlib import Path


def references(users, sql_db):
    keywords = {"vk_user": "vk_id_user", "vk_chat": "vk_id_chat"}
    for platform, user_id in users.execute(
        "SELECT platform,platform_id FROM users ORDER BY platform COLLATE BINARY,platform_id COLLATE BINARY"
    ):
        profile = {keywords.get(platform, platform): user_id}
        answers = [sql_db.display_saved_settings(**profile)]
        for render in (sql_db.getting_timetable_for_user, sql_db.getting_workload_for_user):
            answers.extend([render(**profile), render(next="YES", **profile)])
        yield json.dumps([platform, user_id, answers], ensure_ascii=False)


def compare(args):
    # Imports initialize logging, configuration and time-dependent caches.
    # Run them only after switching to a private, empty directory.
    import pendulum
    from logger import logger

    logger.remove()
    now = pendulum.datetime(args.date.year, args.date.month, args.date.day, 12, tz="Europe/Moscow")
    pendulum.now = lambda tz=None: now.in_timezone(tz or "UTC")
    import other

    other.read_config = lambda **kwargs: None
    import sql_db

    # Platform dependencies install new Loguru sinks during import.
    logger.remove()
    logger.disable("")
    other.create_required_dirs()
    snapshot = Path("dbs/user_settings.db")
    with (
        closing(sqlite3.connect(args.source.as_uri() + "?mode=ro", uri=True)) as source,
        closing(sqlite3.connect(snapshot)) as dest,
    ):
        source.backup(dest)
        # Python connection_to_sql requests WAL on every connection. Switch the
        # private copy before either reader acquires a snapshot.
        if dest.execute("PRAGMA journal_mode=WAL").fetchone()[0] != "wal":
            raise RuntimeError("Cannot initialize snapshot")

    files = []
    for index, path in enumerate(args.files):
        copy = Path("downloads") / f"{index}.csv"
        shutil.copyfile(path, copy)
        files.append(copy)
    if not other.convert_to_sql("downloads"):
        raise ValueError("CSV import failed")

    # Only the temporary database is indexed. Preserve insertion order for
    # equal keys in the Python reference queries.
    schedule = next(Path("timetable-dbs").glob("*.db"))
    with closing(sqlite3.connect(schedule)) as db:
        db.execute('CREATE INDEX by_group ON timetable("Group", Date, Les)')
        db.execute('CREATE INDEX by_teacher ON timetable(Name, Date, Les)')
    sql_db.workload = lru_cache(maxsize=2048)(sql_db.workload)

    command = [args.binary, "shadow", snapshot, args.date.isoformat(), str(args.rows), *files]
    with closing(sqlite3.connect(snapshot)) as users, subprocess.Popen(
        command, stdin=subprocess.PIPE, text=True, encoding="utf-8"
    ) as rust:
        try:
            for record in references(users, sql_db):
                rust.stdin.write(record + "\n")
            rust.stdin.close()
        except BrokenPipeError:
            return 2
        return rust.wait()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, default=Path("target/debug/timetablebot"))
    parser.add_argument("source", type=Path)
    parser.add_argument("date", type=date.fromisoformat)
    parser.add_argument("rows", type=int)
    parser.add_argument("files", nargs="+", type=Path)
    args = parser.parse_args()
    args.binary = args.binary.resolve()
    args.source = args.source.resolve()
    args.files = [p.resolve() for p in args.files]
    try:
        with tempfile.TemporaryDirectory() as directory, chdir(directory):
            return compare(args)
    except Exception as exc:
        # Python exceptions can contain addresses, teacher names and CSV rows.
        print(f"Shadow comparison failed ({type(exc).__name__})", file=sys.stderr)
        return 2


if __name__ == "__main__":
    sys.exit(main())
