-- When it was first noticed that points of a database can be missing. NULL again once it is whole.
ALTER TABLE databases ADD COLUMN damaged_since timestamptz;
-- When the last good backup was made. NULL if there is none, or if last night didn't tell.
ALTER TABLE databases ADD COLUMN good_backup_at timestamptz;
