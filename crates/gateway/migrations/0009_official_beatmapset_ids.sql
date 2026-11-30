-- Keep official Bancho set IDs separate from osu-local's internal set IDs.
ALTER TABLE mapsets ADD COLUMN official_set_id INTEGER;
CREATE UNIQUE INDEX IF NOT EXISTS idx_mapsets_official_set_id
    ON mapsets (official_set_id)
    WHERE official_set_id IS NOT NULL;
