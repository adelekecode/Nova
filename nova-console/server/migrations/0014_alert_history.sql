-- The history of alerts has a limit in bytes for each database, and its oldest entries make room for new ones. Everything
-- after this moment is still there. Nothing here means that no entry had to go.
ALTER TABLE databases ADD COLUMN alert_history_from timestamptz;
