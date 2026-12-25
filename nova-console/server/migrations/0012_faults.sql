-- Why the last good backup of a database couldn't be looked after in the last night, and since which night that is so.
-- `good_backup_at` stays as it was meanwhile, but nobody knows whether that backup is still there.
ALTER TABLE databases ADD COLUMN kept_problem text;
ALTER TABLE databases ADD COLUMN kept_problem_since timestamptz;
-- How the last night with backups ended. There is one row at most, and it is here so that a restart doesn't hide that
-- the nights have stopped.
CREATE TABLE backup_night (
    is_only boolean PRIMARY KEY DEFAULT true CHECK (is_only),
    -- When a server with backups first ran, for when no night ever ended.
    waiting_since timestamptz NOT NULL DEFAULT now(),
    ended_at timestamptz,
    done integer NOT NULL DEFAULT 0,
    failed integer NOT NULL DEFAULT 0
);
