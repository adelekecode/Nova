-- What alerts told their channels, and what still has to arrive. A message has no copy of the series it tells about: it
-- names the first and the last entry of the history that it covers, and the newest entry of each series is what counts.
CREATE TABLE alert_messages (
    id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    alert_id uuid NOT NULL REFERENCES alerts ON DELETE CASCADE,
    -- Without a reference, as in the rules, so that an account can be deleted while its alerts are checked.
    channel_id uuid NOT NULL,
    channel_name text NOT NULL,
    -- The rule as it was then.
    name text NOT NULL,
    sentence text NOT NULL,
    condition text NOT NULL,
    first_event bigint NOT NULL,
    last_event bigint NOT NULL,
    -- replaced: a newer message tells about its series too, so this one isn't sent any more.
    state text NOT NULL DEFAULT 'waiting' CHECK (state IN ('waiting', 'delivered', 'failed', 'replaced')),
    attempts integer NOT NULL DEFAULT 0,
    next_at timestamptz NOT NULL DEFAULT now(),
    -- While it is being sent. After a crash, it is sent again once this is over.
    sent_until timestamptz,
    -- Why the last attempt failed, in words of the console.
    reason text,
    -- Since when its oldest entry waits, also if that was in a message before this one.
    waits_since timestamptz NOT NULL DEFAULT now(),
    at timestamptz NOT NULL DEFAULT now()
);
-- One message of each rule waits for a channel at most.
CREATE UNIQUE INDEX ON alert_messages (alert_id, channel_id) WHERE state = 'waiting';
CREATE INDEX ON alert_messages (next_at) WHERE state = 'waiting';
CREATE INDEX ON alert_messages (alert_id, channel_id) WHERE sent_until IS NOT NULL;
CREATE INDEX ON alert_messages (alert_id, last_event);
CREATE INDEX ON alert_messages (at);
-- Discord, Slack and others can ask for a pause, which is for everything that goes to the same address.
ALTER TABLE channels ADD COLUMN paused_until timestamptz;
