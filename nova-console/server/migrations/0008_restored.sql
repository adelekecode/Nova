-- When the data of a database was last found missing, and which backup came in its place. Without one, it started
-- empty.
ALTER TABLE databases ADD COLUMN lost_at timestamptz;
ALTER TABLE databases ADD COLUMN restored_from timestamptz;
-- Whether its owner has closed the note about it.
ALTER TABLE databases ADD COLUMN is_loss_seen boolean NOT NULL DEFAULT false;
