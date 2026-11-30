-- Force one authoritative refresh of statuses assigned by the old importer.
-- Moderator overrides remain frozen and are left alone.
UPDATE maps
SET status = 0, status_checked_at = 0
WHERE frozen = 0;
