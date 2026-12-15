-- Where alerts are sent: a Discord or Slack channel, or any HTTPS address. They belong to a person, so that every
-- database of theirs can use them.
CREATE TABLE channels (
    id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    user_id uuid NOT NULL REFERENCES users ON DELETE CASCADE,
    kind text NOT NULL CHECK (kind IN ('discord', 'slack', 'webhook')),
    name text NOT NULL CHECK (length(name) BETWEEN 1 AND 60),
    url text NOT NULL,
    -- Signs what is sent to a webhook, so that its receiver knows it came from here.
    secret text NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX ON channels (user_id);

-- A condition on the values of a metric, checked every minute for each of its series.
CREATE TABLE alerts (
    id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    database_id uuid NOT NULL REFERENCES databases ON DELETE CASCADE,
    name text NOT NULL CHECK (length(name) BETWEEN 1 AND 60),
    -- A selector, such as temperature{room="kitchen"}.
    selector text NOT NULL,
    -- avg, min, max, sum, count, rate, or last.
    function text NOT NULL,
    window_ms bigint NOT NULL,
    -- above, below, or missing: when a series stops reporting for the window.
    condition text NOT NULL CHECK (condition IN ('above', 'below', 'missing')),
    threshold double precision NOT NULL DEFAULT 0,
    -- How long the condition has to hold before anybody is told.
    for_ms bigint NOT NULL DEFAULT 0,
    channel_ids uuid[] NOT NULL DEFAULT '{}',
    is_enabled boolean NOT NULL DEFAULT true,
    created_at timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX ON alerts (database_id);

-- Series whose condition holds at the moment. A restart then doesn't tell anybody twice.
CREATE TABLE alert_states (
    alert_id uuid NOT NULL REFERENCES alerts ON DELETE CASCADE,
    series text NOT NULL,
    is_firing boolean NOT NULL,
    since timestamptz NOT NULL,
    value double precision,
    PRIMARY KEY (alert_id, series)
);

-- What fired and resolved, for the history on the page. Kept for 30 days.
CREATE TABLE alert_events (
    id bigserial PRIMARY KEY,
    alert_id uuid NOT NULL REFERENCES alerts ON DELETE CASCADE,
    series text NOT NULL,
    is_firing boolean NOT NULL,
    value double precision,
    at timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX ON alert_events (alert_id, at DESC);
CREATE INDEX ON alert_events (at);
