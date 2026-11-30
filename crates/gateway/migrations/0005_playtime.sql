-- Older builds stored the score's submission timestamp in `scores.play_time`
-- instead of the elapsed play duration, so SUM(play_time) produced centuries
-- of playtime. Drop those bogus values (no single play lasts over a day) and
-- rebuild the stat from real durations (seconds, as in bancho.py).
UPDATE scores SET play_time = 0 WHERE play_time > 86400;

UPDATE stats SET playtime = COALESCE((
    SELECT SUM(s.play_time) FROM scores s
    WHERE s.userid = stats.userid
      AND s.mode = stats.mode
      AND s.status IN (1, 2)
), 0);