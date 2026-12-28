-- The time of the newest backup, if a restored database got an older one because that one couldn't be read.
-- An older server doesn't know this column. So it only counts if it is newer than `restored_from`.
ALTER TABLE databases ADD COLUMN newer_backup_at timestamptz;
