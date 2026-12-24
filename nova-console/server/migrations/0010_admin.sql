-- Who is signed in to the admin site. Apart from `sessions`, so that nobody gets there with a session of the console,
-- and so that the same person can use both at once and sign out of one.
CREATE TABLE admin_sessions (
    -- A hash, so that reading this table isn't enough to sign in.
    token_hash bytea PRIMARY KEY,
    -- GitHub's number for the account. ADMIN_GITHUB_IDS has to name it at every request.
    github_id bigint NOT NULL,
    login text NOT NULL,
    avatar_url text,
    created_at timestamptz NOT NULL DEFAULT now(),
    expires_at timestamptz NOT NULL
);
CREATE INDEX ON admin_sessions (expires_at);
