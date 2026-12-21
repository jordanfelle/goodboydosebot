-- Chat wizard state survives restarts. One row per user; stale rows are ignored by the reader.
CREATE TABLE wizard (
    tg_id      INTEGER PRIMARY KEY REFERENCES users(tg_id) ON DELETE CASCADE,
    state      TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

-- The schedule a buddy request was made for; accepting it attaches the buddy to that schedule.
ALTER TABLE buddy_links ADD COLUMN schedule_id INTEGER REFERENCES schedules(id) ON DELETE SET NULL;

-- At most one live link per owner/buddy pair.
CREATE UNIQUE INDEX buddy_links_live ON buddy_links(owner_id, buddy_id)
    WHERE buddy_id IS NOT NULL AND status IN ('pending', 'accepted');
