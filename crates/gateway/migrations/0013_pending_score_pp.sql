ALTER TABLE scores ADD COLUMN pp_recalc_pending INTEGER NOT NULL DEFAULT 0;

CREATE INDEX idx_scores_pending_pp
    ON scores (map_md5) WHERE pp_recalc_pending = 1;
