-- Song select asks for thousands of maps by filename in one request;
-- without this index every lookup scans the whole maps table.
CREATE INDEX IF NOT EXISTS idx_maps_filename ON maps (filename);
CREATE INDEX IF NOT EXISTS idx_scores_map_user ON scores (map_md5, userid, status, pp DESC);