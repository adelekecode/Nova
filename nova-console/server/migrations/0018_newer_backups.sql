-- The time of the newest backup, if a restored database got an older one because that one couldn't be read.
ALTER TABLE databases ADD COLUMN newer_backup_at timestamptz;
