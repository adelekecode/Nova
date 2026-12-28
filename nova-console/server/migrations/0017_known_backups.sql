-- When a backup of a database was last stored, or found in the storage, however good it was. A database that has one
-- never starts empty by itself, whatever the storage says later. NULL if none was ever seen.
ALTER TABLE databases ADD COLUMN backup_at timestamptz;
UPDATE databases SET backup_at = good_backup_at;
