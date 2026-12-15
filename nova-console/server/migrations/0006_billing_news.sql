-- Bachs events told on Discord. Bachs sends an event again until it is answered, and it is only told once.
CREATE TABLE billing_news (
    id text PRIMARY KEY,
    told_at timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX ON billing_news (told_at);
