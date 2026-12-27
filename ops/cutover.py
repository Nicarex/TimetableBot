"""Offline cutover rehearsal and reverse profile migration. Never starts adapters."""
import argparse
import os
import shutil
import sqlite3
import subprocess
import sys
import tempfile
from contextlib import closing, contextmanager
from pathlib import Path

from ops.operations import DB, reader, verify

ROOT = Path(__file__).resolve().parents[1]
USERS = "user_settings.db"


@contextmanager
def output(path):
    # Publish only a fully verified directory. mkdir also rejects symlinks.
    path.mkdir(mode=0o700)
    try:
        yield
    except BaseException:
        shutil.rmtree(path)
        raise


def copy_db(source, destination):
    with closing(reader(source)) as src, closing(sqlite3.connect(destination)) as dst:
        src.backup(dst, pages=256)
        dst.execute("PRAGMA journal_mode=DELETE")
        if (dst.execute("PRAGMA integrity_check").fetchall() != [("ok",)]
                or dst.execute("PRAGMA foreign_key_check").fetchone()):
            raise ValueError("invalid input snapshot")


def bot(binary, data, *args):
    return subprocess.check_output(
        [binary, *args], env=dict(os.environ, TIMETABLE_DATA_DIR=str(data)),
        text=True, timeout=600,
    ).strip()


def confirm(binary, data, users):
    summary = bot(binary, data, "migrate-users", users)
    if not summary.startswith("unchanged "):
        raise ValueError("profile verification failed")
    print(summary)


def prepare(binary, source, target, date, rows, files):
    with output(target), tempfile.TemporaryDirectory(dir=target) as scratch:
        users = target / USERS
        copy_db(source, users)
        inputs = []
        for i, path in enumerate(files):
            dest = Path(scratch) / f"{i}.csv"
            shutil.copyfile(path, dest)
            inputs.append(dest)
        subprocess.run(
            [sys.executable, ROOT / "shadow.py", "--binary", binary, users, date,
             str(rows), *inputs], check=True,
        )
        data = target / "data"
        bot(binary, data, "import", "cutover-initial", str(rows), *inputs)
        bot(binary, data, "migrate-users", users, "--apply")
        confirm(binary, data, users)
        verify(data / DB)
        with closing(reader(data / DB)) as db:
            if db.execute("SELECT 1 FROM deliveries").fetchone():
                raise ValueError("nonempty initial queue")


def rollback(binary, baseline, rust, target):
    # The baseline is the frozen Python database from prepare. Preserve IDs and
    # Python-only tables. Never merge into a live Python or Rust database.
    with output(target), tempfile.TemporaryDirectory(dir=target) as scratch:
        data = Path(scratch).resolve()
        copy_db(rust, data / DB)
        verify(data / DB)
        users = target / USERS
        copy_db(baseline, users)
        with closing(sqlite3.connect(users.resolve().as_uri() + "?mode=rw", uri=True)) as db:
            db.execute("PRAGMA foreign_keys=ON")
            db.execute("PRAGMA trusted_schema=OFF")
            db.execute("ATTACH DATABASE ? AS rust", ((data / DB).as_uri() + "?mode=ro",))
            if db.execute("""SELECT 1 FROM rust.deliveries
                             WHERE state IN ('pending','leased','failed')""").fetchone():
                raise ValueError("reconcile outstanding deliveries before rollback")
            if db.execute("""SELECT 1 FROM main.users p WHERE NOT EXISTS (
                 SELECT 1 FROM rust.users r WHERE r.platform=p.platform
                 AND r.platform_id=p.platform_id)""").fetchone():
                raise ValueError("baseline contains profiles absent from Rust")
            with db:
                db.execute("""INSERT INTO main.users(platform,platform_id,notification,lesson_time)
                    SELECT platform,platform_id,notification,lesson_time FROM rust.users WHERE true
                    ON CONFLICT(platform,platform_id) DO UPDATE SET
                    notification=excluded.notification,lesson_time=excluded.lesson_time""")
                for table, field, kind in (("user_groups", "group_id", "group"),
                                           ("user_teachers", "teacher", "teacher")):
                    db.execute(f"DELETE FROM main.{table}")
                    db.execute(f"""INSERT INTO main.{table}(user_id,{field})
                        SELECT p.id,s.name FROM rust.subscriptions s
                        JOIN rust.users r ON r.id=s.user_id
                        JOIN main.users p ON p.platform=r.platform AND p.platform_id=r.platform_id
                        WHERE s.entity=?""", (kind,))
                if db.execute("PRAGMA main.foreign_key_check").fetchone():
                    raise ValueError("invalid restored subscriptions")
        confirm(binary, data, users)


def main():
    os.umask(0o077)
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, default=ROOT / "target/release/timetablebot")
    commands = parser.add_subparsers(dest="command", required=True)
    stage = commands.add_parser("prepare")
    stage.add_argument("source", type=Path)
    stage.add_argument("target", type=Path)
    stage.add_argument("date")
    stage.add_argument("rows", type=int)
    stage.add_argument("files", nargs="+", type=Path)
    back = commands.add_parser("rollback")
    back.add_argument("baseline", type=Path)
    back.add_argument("rust", type=Path)
    back.add_argument("target", type=Path)
    args = parser.parse_args()
    args.binary = args.binary.resolve(strict=True)
    command = vars(args).pop("command")
    (prepare if command == "prepare" else rollback)(**vars(args))


if __name__ == "__main__":
    main()
