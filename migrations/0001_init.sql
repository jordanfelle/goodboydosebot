-- Users who have started the bot. Telegram only lets a bot message people who did.
CREATE TABLE users (
    tg_id        INTEGER PRIMARY KEY,
    chat_id      INTEGER NOT NULL,
    username     TEXT,                        -- lowercase, no @; refreshed on every update
    first_name   TEXT NOT NULL DEFAULT '',
    tz           TEXT,                        -- IANA name, NULL until chosen
    pet_name     TEXT NOT NULL DEFAULT 'good boy' CHECK (length(pet_name) BETWEEN 1 AND 30),
    -- Slots before this instant are never created. Never cleared: /resume sets it to now.
    paused_until TEXT,
    blocked      INTEGER NOT NULL DEFAULT 0,  -- the user blocked the bot: an opt-out, nobody is alerted about them
    created_at   TEXT NOT NULL
);
-- Telegram usernames are unique; a handle that moved to someone else is cleared from the old row on upsert.
CREATE UNIQUE INDEX users_username ON users(username) WHERE username IS NOT NULL;

CREATE TABLE schedules (
    id                 INTEGER PRIMARY KEY AUTOINCREMENT,
    owner_id           INTEGER NOT NULL REFERENCES users(tg_id) ON DELETE CASCADE,
    name               TEXT NOT NULL CHECK (length(name) BETWEEN 1 AND 60),
    escalate_after_min INTEGER NOT NULL CHECK (escalate_after_min BETWEEN 1 AND 720),
    warn_before_min    INTEGER NOT NULL CHECK (warn_before_min BETWEEN 0 AND 720),
    repeat_every_min   INTEGER NOT NULL DEFAULT 30 CHECK (repeat_every_min BETWEEN 5 AND 240),
    -- Only ever an ACCEPTED buddy: the trigger below clears it when the link is revoked or declined.
    buddy_id           INTEGER REFERENCES users(tg_id) ON DELETE SET NULL,
    paused             INTEGER NOT NULL DEFAULT 0,
    created_at         TEXT NOT NULL,
    -- Slots before this are never created (set on create, and to now when un-pausing or changing timezone).
    active_from        TEXT NOT NULL
);
CREATE INDEX schedules_owner ON schedules(owner_id);

CREATE TABLE schedule_times (
    schedule_id INTEGER NOT NULL REFERENCES schedules(id) ON DELETE CASCADE,
    local_time  TEXT NOT NULL,               -- HH:MM
    PRIMARY KEY (schedule_id, local_time)
);

CREATE TABLE buddy_links (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    owner_id    INTEGER NOT NULL REFERENCES users(tg_id) ON DELETE CASCADE,
    buddy_id    INTEGER REFERENCES users(tg_id) ON DELETE CASCADE,
    invite_code TEXT UNIQUE,                 -- NULL once used
    status      TEXT NOT NULL CHECK (status IN ('pending','accepted','declined','revoked')),
    expires_at  TEXT,
    created_at  TEXT NOT NULL
);
CREATE INDEX buddy_links_owner ON buddy_links(owner_id);
CREATE INDEX buddy_links_buddy ON buddy_links(buddy_id);

CREATE TRIGGER buddy_link_ends AFTER UPDATE OF status ON buddy_links
WHEN NEW.status IN ('revoked', 'declined')
BEGIN
    UPDATE schedules SET buddy_id = NULL WHERE owner_id = NEW.owner_id AND buddy_id = NEW.buddy_id;
END;

CREATE TABLE doses (
    id                INTEGER PRIMARY KEY AUTOINCREMENT,
    schedule_id       INTEGER NOT NULL REFERENCES schedules(id) ON DELETE CASCADE,
    due_at            TEXT NOT NULL,         -- UTC
    created_at        TEXT NOT NULL,         -- when the bot created the slot (late after downtime)
    status            TEXT NOT NULL DEFAULT 'pending'
                      CHECK (status IN ('pending','taken','escalated','skipped','missed')),
    taken_at          TEXT,
    warned_at         TEXT,
    escalated_at      TEXT,
    last_ping_at      TEXT,
    snooze_until      TEXT,
    reminder_msg_id   INTEGER,
    -- Set only after the alert to the buddy was actually delivered. The follow-ups (taken / skipped) go to
    -- notified_chat, not to whoever the schedule's buddy is at that moment.
    buddy_notified_at TEXT,
    notified_chat     INTEGER,
    notify_attempts   INTEGER NOT NULL DEFAULT 0,
    UNIQUE (schedule_id, due_at)             -- a slot is never created twice
);
CREATE INDEX doses_open ON doses(status) WHERE status IN ('pending','escalated');
