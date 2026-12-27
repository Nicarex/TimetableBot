CREATE TABLE users (
    id INTEGER PRIMARY KEY,
    platform TEXT NOT NULL CHECK(platform IN ('telegram','vk_user','vk_chat','discord','email')),
    platform_id TEXT NOT NULL CHECK(length(platform_id) > 0),
    notification INTEGER NOT NULL DEFAULT 1 CHECK(notification IN (0,1)),
    lesson_time INTEGER NOT NULL DEFAULT 1 CHECK(lesson_time IN (0,1)),
    UNIQUE(platform, platform_id)
);

-- A name can disappear from the active schedule and return in a later export.
CREATE TABLE subscriptions (
    user_id INTEGER NOT NULL REFERENCES users ON DELETE CASCADE,
    entity TEXT NOT NULL CHECK(entity IN ('group','teacher')),
    name TEXT NOT NULL CHECK(length(name) > 0),
    PRIMARY KEY(user_id, entity, name)
) WITHOUT ROWID;
CREATE INDEX subscription_target ON subscriptions(entity, name, user_id);

CREATE VIEW notification_targets AS
    SELECT s.entity, s.name, u.id AS user_id, u.platform, u.platform_id, u.lesson_time
    FROM subscriptions s JOIN users u ON u.id=s.user_id
    WHERE u.notification=1;
