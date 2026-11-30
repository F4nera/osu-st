-- Statuses cached from the previous base URL may all be false Pending results.
-- Invalidate the cache once so the next background sync checks the corrected
-- beatmaps-service host. Moderator-frozen maps remain untouched.
UPDATE maps SET status_checked_at = 0 WHERE frozen = 0;
