"""Rebuild existing subscription files from a frozen Rust snapshot, without publishing."""
import argparse
import json
import os
import subprocess
import tempfile
from contextlib import closing
from pathlib import Path
from urllib.parse import unquote

from icalendar import Calendar

from constants import GITHUB_CALENDARS_BASE_URL
from ops.cutover import DB, ROOT, copy_db, output, reader, verify


def targets(mapping):
    result = {}
    with closing(reader(mapping)) as db:
        for group, teacher, url in db.execute("SELECT group_id,teacher,calendar_url FROM calendars"):
            name = group or teacher
            if (bool(group) == bool(teacher) or not name.strip()
                    or any(ch in name for ch in "/\\\0\r\n")):
                raise ValueError("invalid legacy calendar name")
            filename = name + ".ics"
            if (not url or not url.startswith(GITHUB_CALENDARS_BASE_URL)
                    or "?" in url or "#" in url
                    or unquote(url[len(GITHUB_CALENDARS_BASE_URL):], errors="strict") != filename
                    or filename in result):
                raise ValueError("invalid or duplicate calendar URL")
            result[filename] = ("group" if group else "teacher", name)
    if not result:
        raise ValueError("empty calendar registry")
    return result


def retain_uids(previous, current):
    # Python UIDs included the publication time. Reuse the last published
    # identity for the same slot instead of duplicating events on cutover.
    slots = {}
    for event in previous.walk("VEVENT"):
        start = event.decoded("DTSTART")
        if start in slots and slots[start]["UID"] != event["UID"]:
            raise ValueError("ambiguous legacy calendar slot")
        slots[start] = event
    seen = set()
    for event in current.walk("VEVENT"):
        old = slots.get(event.decoded("DTSTART"))
        if old is not None:
            event["UID"] = old["UID"]
            event["SEQUENCE"] = max(int(event["SEQUENCE"]), int(old.get("SEQUENCE", 0)) + 1)
        uid = str(event["UID"])
        if not uid or uid in seen:
            raise ValueError("duplicate or empty UID")
        seen.add(uid)
    return len(seen)


def rebuild(binary, rust, mapping, previous, target):
    registry = targets(mapping)
    with output(target), tempfile.TemporaryDirectory() as scratch:
        data = Path(scratch).resolve()
        copy_db(rust, data / DB)
        verify(data / DB)
        result = subprocess.run(
            [binary, "ical-batch"], check=True, input=json.dumps(list(registry.values())),
            text=True, stdout=subprocess.PIPE, env=dict(os.environ, TIMETABLE_DATA_DIR=str(data)),
        )
        events = empty = 0
        for filename, path in zip(registry, json.loads(result.stdout), strict=True):
            original = previous / filename
            if original.is_symlink() or not original.is_file():
                raise ValueError("missing original calendar")
            current = Calendar.from_ical(Path(path).read_bytes())
            count = retain_uids(Calendar.from_ical(original.read_bytes()), current)
            events += count
            empty += int(count == 0)
            with (target / filename).open("xb") as stream:
                stream.write(current.to_ical())
        print(f"calendars={len(registry)} events={events} empty={empty}")


if __name__ == "__main__":
    os.umask(0o077)
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, default=ROOT / "target/release/timetablebot")
    for arg in ("rust", "mapping", "previous", "target"):
        parser.add_argument(arg, type=Path)
    rebuild(**vars(parser.parse_args()))
