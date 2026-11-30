CREATE TABLE IF NOT EXISTS ratings (
    userid    INTEGER NOT NULL,
    map_md5   TEXT NOT NULL,
    rating    INTEGER NOT NULL,
    rated_at  INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (userid, map_md5)
);

CREATE INDEX IF NOT EXISTS idx_ratings_map ON ratings (map_md5);

CREATE TABLE IF NOT EXISTS comments (
    id        INTEGER PRIMARY KEY AUTOINCREMENT,
    userid    INTEGER NOT NULL,
    target    TEXT NOT NULL DEFAULT 'map',
    map_md5   TEXT NOT NULL DEFAULT '',
    map_id    INTEGER NOT NULL DEFAULT 0,
    set_id    INTEGER NOT NULL DEFAULT 0,
    score_id  INTEGER NOT NULL DEFAULT 0,
    time      INTEGER NOT NULL DEFAULT 0,
    comment   TEXT NOT NULL DEFAULT '',
    colour    TEXT NOT NULL DEFAULT ''
);

CREATE INDEX IF NOT EXISTS idx_comments_map ON comments (map_md5);
CREATE INDEX IF NOT EXISTS idx_comments_score ON comments (score_id);
