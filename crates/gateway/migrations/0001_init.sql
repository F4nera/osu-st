CREATE TABLE IF NOT EXISTS users (
    id              INTEGER PRIMARY KEY,
    username        TEXT NOT NULL,
    safe_username   TEXT NOT NULL UNIQUE,
    email           TEXT NOT NULL DEFAULT '',
    password_hash   TEXT NOT NULL,
    priv            INTEGER NOT NULL DEFAULT 1,
    country         TEXT NOT NULL DEFAULT 'XX',
    silence_end     INTEGER NOT NULL DEFAULT 0,
    donor_end       INTEGER NOT NULL DEFAULT 0,
    latest_activity INTEGER NOT NULL DEFAULT 0,
    preferred_mode  INTEGER NOT NULL DEFAULT 0,
    userpage        TEXT NOT NULL DEFAULT '',
    signature       TEXT NOT NULL DEFAULT ''
);

CREATE TABLE IF NOT EXISTS stats (
    userid       INTEGER NOT NULL,
    mode         INTEGER NOT NULL,
    tscore       INTEGER NOT NULL DEFAULT 0,
    rscore       INTEGER NOT NULL DEFAULT 0,
    pp           REAL NOT NULL DEFAULT 0,
    plays        INTEGER NOT NULL DEFAULT 0,
    playtime     INTEGER NOT NULL DEFAULT 0,
    acc          REAL NOT NULL DEFAULT 0,
    max_combo    INTEGER NOT NULL DEFAULT 0,
    total_hits   INTEGER NOT NULL DEFAULT 0,
    xh_count     INTEGER NOT NULL DEFAULT 0,
    x_count      INTEGER NOT NULL DEFAULT 0,
    sh_count     INTEGER NOT NULL DEFAULT 0,
    s_count      INTEGER NOT NULL DEFAULT 0,
    a_count      INTEGER NOT NULL DEFAULT 0,
    rank         INTEGER NOT NULL DEFAULT 0,
    country_rank INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (userid, mode)
);

CREATE TABLE IF NOT EXISTS maps (
    md5          TEXT PRIMARY KEY,
    id           INTEGER NOT NULL DEFAULT 0,
    set_id       INTEGER NOT NULL DEFAULT 0,
    status       INTEGER NOT NULL DEFAULT 0,
    artist       TEXT NOT NULL DEFAULT '',
    title        TEXT NOT NULL DEFAULT '',
    version      TEXT NOT NULL DEFAULT '',
    creator      TEXT NOT NULL DEFAULT '',
    filename     TEXT NOT NULL DEFAULT '',
    last_update  TEXT NOT NULL DEFAULT '',
    total_length INTEGER NOT NULL DEFAULT 0,
    max_combo    INTEGER NOT NULL DEFAULT 0,
    frozen       INTEGER NOT NULL DEFAULT 0,
    plays        INTEGER NOT NULL DEFAULT 0,
    passes       INTEGER NOT NULL DEFAULT 0,
    mode         INTEGER NOT NULL DEFAULT 0,
    bpm          REAL NOT NULL DEFAULT 0,
    cs           REAL NOT NULL DEFAULT 0,
    ar           REAL NOT NULL DEFAULT 0,
    od           REAL NOT NULL DEFAULT 0,
    hp           REAL NOT NULL DEFAULT 0,
    diff         REAL NOT NULL DEFAULT 0,
    submit_date  TEXT NOT NULL DEFAULT ''
);

CREATE INDEX IF NOT EXISTS idx_maps_set_id ON maps (set_id);
CREATE INDEX IF NOT EXISTS idx_maps_artist_title ON maps (artist, title);

CREATE TABLE IF NOT EXISTS mapsets (
    id              INTEGER PRIMARY KEY,
    last_osu_update TEXT NOT NULL DEFAULT '',
    available       INTEGER NOT NULL DEFAULT 1,
    creator         TEXT NOT NULL DEFAULT ''
);

CREATE TABLE IF NOT EXISTS scores (
    id              INTEGER PRIMARY KEY AUTOINCREMENT,
    map_md5         TEXT NOT NULL,
    userid          INTEGER NOT NULL,
    score           INTEGER NOT NULL,
    pp              REAL NOT NULL DEFAULT 0,
    acc             REAL NOT NULL DEFAULT 0,
    max_combo       INTEGER NOT NULL DEFAULT 0,
    mods            INTEGER NOT NULL DEFAULT 0,
    n300            INTEGER NOT NULL DEFAULT 0,
    n100            INTEGER NOT NULL DEFAULT 0,
    n50             INTEGER NOT NULL DEFAULT 0,
    nmiss           INTEGER NOT NULL DEFAULT 0,
    ngeki           INTEGER NOT NULL DEFAULT 0,
    nkatu           INTEGER NOT NULL DEFAULT 0,
    grade           TEXT NOT NULL DEFAULT 'N',
    status          INTEGER NOT NULL DEFAULT 0,
    submitted_at    INTEGER NOT NULL DEFAULT 0,
    mode            INTEGER NOT NULL DEFAULT 0,
    play_time       INTEGER NOT NULL DEFAULT 0,
    client_flags    INTEGER NOT NULL DEFAULT 0,
    replay_md5      TEXT NOT NULL DEFAULT '',
    online_checksum TEXT NOT NULL DEFAULT '',
    perfect         INTEGER NOT NULL DEFAULT 0
);

CREATE INDEX IF NOT EXISTS idx_scores_map ON scores (map_md5, mode, pp DESC);
CREATE INDEX IF NOT EXISTS idx_scores_user ON scores (userid, mode, pp DESC);

CREATE TABLE IF NOT EXISTS replays (
    score_id INTEGER PRIMARY KEY,
    data     BLOB NOT NULL
);

CREATE TABLE IF NOT EXISTS relationships (
    user1 INTEGER NOT NULL,
    user2 INTEGER NOT NULL,
    kind  INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (user1, user2)
);

CREATE TABLE IF NOT EXISTS channels (
    name      TEXT PRIMARY KEY,
    topic     TEXT NOT NULL DEFAULT '',
    auto_join INTEGER NOT NULL DEFAULT 1,
    read_priv INTEGER NOT NULL DEFAULT 1,
    write_priv INTEGER NOT NULL DEFAULT 1
);

INSERT OR IGNORE INTO channels (name, topic, auto_join, read_priv, write_priv) VALUES
    ('#osu', 'General chat', 1, 1, 1),
    ('#announce', 'Announcements', 1, 1, 1),
    ('#lobby', 'Multiplayer lobby', 0, 1, 1);

CREATE TABLE IF NOT EXISTS favourites (
    userid INTEGER NOT NULL,
    setid  INTEGER NOT NULL,
    PRIMARY KEY (userid, setid)
);
