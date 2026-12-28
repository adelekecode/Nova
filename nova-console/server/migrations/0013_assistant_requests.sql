-- One question can need several requests to Claude, and each of them costs money, whatever becomes of the question.
ALTER TABLE assistant_questions ADD COLUMN requests int NOT NULL DEFAULT 0;
