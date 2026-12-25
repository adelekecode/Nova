-- What people did with a database in the console, and what the console did by itself, for the page Activity.
-- Kept for 90 days. It never has a key, an address, or the value of a point.
CREATE TABLE activity (
    id bigserial PRIMARY KEY,
    database_id uuid NOT NULL REFERENCES databases ON DELETE CASCADE,
    -- Who did it, or nobody if the console did.
    user_id uuid REFERENCES users ON DELETE CASCADE,
    -- One of the events in activity.rs. A newer console can add some.
    kind text NOT NULL,
    -- The name of what it was about, such as that of a key.
    name text,
    -- How many points were imported.
    points bigint,
    at timestamptz NOT NULL
);
CREATE INDEX ON activity (database_id, id DESC);
CREATE INDEX ON activity (at);
