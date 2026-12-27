-- Absolute times are Unix milliseconds. VK chats and direct messages share a channel.
CREATE TABLE channels (
    name TEXT PRIMARY KEY NOT NULL,
    next_at INTEGER NOT NULL DEFAULT 0,
    spacing_ms INTEGER NOT NULL CHECK(spacing_ms >= 0)
);
INSERT INTO channels(name,spacing_ms) VALUES
    ('telegram',50), ('vk',400), ('discord',250), ('email',1000);

CREATE TABLE deliveries (
    id INTEGER PRIMARY KEY,
    version INTEGER NOT NULL REFERENCES versions,
    user_id INTEGER NOT NULL REFERENCES users ON DELETE CASCADE,
    part INTEGER NOT NULL CHECK(part >= 0),
    channel TEXT NOT NULL REFERENCES channels,
    body TEXT NOT NULL,
    state TEXT NOT NULL DEFAULT 'pending'
        CHECK(state IN ('pending','leased','done','failed','cancelled')),
    attempts INTEGER NOT NULL DEFAULT 0,
    due_at INTEGER NOT NULL DEFAULT (CAST(unixepoch('subsec') * 1000 AS INTEGER)),
    lease_until INTEGER,
    CHECK((state='leased') = (lease_until IS NOT NULL)),
    UNIQUE(version,user_id,part)
);
CREATE INDEX due_deliveries ON deliveries(channel,due_at,id) WHERE state='pending';
CREATE INDEX expired_deliveries ON deliveries(lease_until) WHERE state='leased';
CREATE INDEX outstanding_deliveries ON deliveries(user_id,id) WHERE state IN ('pending','leased');

-- A failed heading must not leave an orphaned timetable in the chat.
CREATE TRIGGER skip_orphaned_answer AFTER UPDATE OF state ON deliveries
WHEN NEW.state='failed' AND NEW.channel!='email' AND NEW.part % 2=0
BEGIN
    UPDATE deliveries SET state='cancelled'
    WHERE version=NEW.version AND user_id=NEW.user_id AND part=NEW.part+1 AND state='pending';
END;

-- At most one eligible head per channel. An earlier outstanding part blocks
-- later parts for the same recipient, including those from newer versions.
CREATE VIEW channel_heads AS
SELECT d.id, max(c.next_at,d.due_at) AS ready_at
FROM channels c JOIN deliveries d ON d.id=(
    SELECT j.id FROM deliveries j
    WHERE j.channel=c.name AND j.state='pending'
      AND NOT EXISTS (
          SELECT 1 FROM deliveries earlier
          WHERE earlier.user_id=j.user_id AND earlier.id<j.id
            AND earlier.state IN ('pending','leased'))
    ORDER BY j.due_at,j.id LIMIT 1
);
