-- The previous checksum-only lookup saved a missing response as Pending.
DELETE FROM local_map_status WHERE source = 'akatsuki.gg' AND (status = 0 OR status IS NULL);
