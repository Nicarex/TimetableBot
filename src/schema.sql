CREATE TABLE versions (
    id INTEGER PRIMARY KEY,
    created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
    row_count INTEGER NOT NULL CHECK(row_count > 0)
);
CREATE TABLE lessons (
    version INTEGER NOT NULL REFERENCES versions,
    ordinal INTEGER NOT NULL,
    day TEXT NOT NULL,
    slot INTEGER NOT NULL CHECK(slot BETWEEN 1 AND 6),
    group_id TEXT NOT NULL,
    subgroup INTEGER NOT NULL,
    teacher TEXT NOT NULL,
    kind TEXT NOT NULL,
    topic TEXT NOT NULL,
    subject TEXT NOT NULL,
    room TEXT NOT NULL,
    PRIMARY KEY(version, ordinal)
) WITHOUT ROWID;
CREATE TABLE active (
    singleton INTEGER PRIMARY KEY CHECK(singleton = 1),
    version INTEGER NOT NULL REFERENCES versions
);
CREATE TABLE receipts (
    message_id TEXT PRIMARY KEY NOT NULL,
    version INTEGER NOT NULL REFERENCES versions
);
-- One change per affected weekly schedule, before subscription expansion.
CREATE TABLE schedule_changes (
    version INTEGER NOT NULL REFERENCES versions,
    entity TEXT NOT NULL CHECK(entity IN ('group','teacher')),
    name TEXT NOT NULL,
    monday TEXT NOT NULL,
    PRIMARY KEY(version, entity, name, monday)
) WITHOUT ROWID;
