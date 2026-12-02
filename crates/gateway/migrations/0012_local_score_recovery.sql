ALTER TABLE scores ADD COLUMN submission_key TEXT;

CREATE UNIQUE INDEX idx_scores_local_submission
    ON scores (userid, submission_key) WHERE submission_key IS NOT NULL;

CREATE TABLE local_replay_queue (
    score_id INTEGER PRIMARY KEY,
    userid   INTEGER NOT NULL,
    filename TEXT NOT NULL,
    data     BLOB NOT NULL
);
