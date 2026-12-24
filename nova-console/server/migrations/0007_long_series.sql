-- The name of a series can be longer than an entry of an index. One such series kept the states of its alert from being
-- stored, so that the alert never fired. A hash of the name is always short.
ALTER TABLE alert_states DROP CONSTRAINT alert_states_pkey;
CREATE UNIQUE INDEX ON alert_states (alert_id, md5(series));
