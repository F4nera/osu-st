CREATE TABLE IF NOT EXISTS local_map_status (
    md5 TEXT NOT NULL,
    source TEXT NOT NULL,
    status INTEGER,
    checked_at INTEGER NOT NULL,
    retry_at INTEGER NOT NULL,
    PRIMARY KEY (md5, source)
);
