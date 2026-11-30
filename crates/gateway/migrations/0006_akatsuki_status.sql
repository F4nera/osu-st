ALTER TABLE maps ADD COLUMN akatsuki_id INTEGER NOT NULL DEFAULT 0;
ALTER TABLE maps ADD COLUMN status_checked_at INTEGER NOT NULL DEFAULT 0;

CREATE INDEX IF NOT EXISTS idx_maps_akatsuki_id ON maps (akatsuki_id);

-- Never present a locally imported map as ranked until its upstream status
-- has been checked. `frozen` rows are moderator-managed local overrides.
UPDATE maps SET status = 0 WHERE frozen = 0;
