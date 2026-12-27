"""Stream de-identified timetable snapshots as a compressed tar to stdout."""
import csv
import gzip
import io
import sqlite3
import sys
import tarfile
from contextlib import closing
from pathlib import Path


def export(path):
    with closing(sqlite3.connect(path.resolve().as_uri() + "?mode=ro", uri=True)) as db:
        fields = {r[1] for r in db.execute("PRAGMA table_info(timetable)")}
        group = "Group" if "Group" in fields else "Group-Utf"
        if group not in fields:
            raise ValueError("unrecognized timetable")
        rows = list(db.execute(f'SELECT "{group}", Date, Les, Subg, Name, Subj_type, Themas, Subject, Aud FROM timetable ORDER BY rowid'))
    # Retain lexical order for group and teacher ordering, never export the mapping.
    labels = {0: "Г", 4: "П", 6: "Т", 7: "Д", 8: "А"}
    maps = {}
    for i, prefix in labels.items():
        values = sorted({str(r[i]) for r in rows if r[i] is not None})
        maps[i] = {v: ((" " if i == 8 and v.startswith(" ") else "") + prefix + str(j).zfill(5)
                       if v.strip() else v) for j, v in enumerate(values)}
    out = io.StringIO()
    writer = csv.writer(out, delimiter=";")
    writer.writerow("Group Date Les Subg Name Subj_type Themas Subject Aud".split())
    for row in rows:
        record = list(row)
        for i in labels:
            if row[i] is not None:
                record[i] = maps[i][str(row[i])]
        writer.writerow(record)
    return out.getvalue().encode("cp1251")


if __name__ == "__main__":
    with gzip.GzipFile(fileobj=sys.stdout.buffer, mode="wb", compresslevel=1) as output, tarfile.open(fileobj=output, mode="w|") as tar:
        for path in sorted(Path(sys.argv[1]).glob("timetable_*.db")):
            data = export(path)
            info = tarfile.TarInfo(path.stem + ".csv")
            info.size = len(data)
            info.mode = 0o600
            tar.addfile(info, io.BytesIO(data))
