-- Preserve associations from both sources before removing the primary hint.
INSERT OR IGNORE INTO archive_passwords(sample_hash,size,password_id)
SELECT sample_hash,size,password_id FROM known_archives WHERE password_id IS NOT NULL;
ALTER TABLE known_archives DROP COLUMN password_id;
ALTER TABLE known_archives DROP COLUMN success_count;
ALTER TABLE passwords DROP COLUMN failure_count;
ALTER TABLE passwords DROP COLUMN last_failure_at;
