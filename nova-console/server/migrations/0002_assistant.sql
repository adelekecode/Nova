-- How often each person asked the assistant on a day, because every question costs money.
CREATE TABLE assistant_questions (
    day date NOT NULL DEFAULT current_date,
    user_id uuid NOT NULL REFERENCES users ON DELETE CASCADE,
    asked int NOT NULL,
    PRIMARY KEY (day, user_id)
);
CREATE INDEX ON assistant_questions (user_id);
