-- Every subscription by its own id. `subscriptions` has one for each person, so a second one took the place of the
-- first, and its end took away what the first one still paid for.
--
-- During a deploy, the program from before can run beside the new one for a while, and it only knows `subscriptions`.
-- So that table stays, and the two triggers below keep both up to date. Once no such program can run any more, a later
-- migration can remove the table and the triggers.

-- Waits for what is being stored at the moment, and holds up everything else until both triggers are there. In the
-- order in which deleting an account takes them. The next migrations change `databases` in the same transaction, so
-- that one comes first.
LOCK TABLE databases IN ACCESS EXCLUSIVE MODE;
LOCK TABLE users, subscriptions IN SHARE ROW EXCLUSIVE MODE;

CREATE TABLE billing_subscriptions (
    subscription_id text PRIMARY KEY,
    user_id uuid NOT NULL REFERENCES users ON DELETE CASCADE,
    customer_id text NOT NULL,
    product_id text NOT NULL,
    status text NOT NULL,
    current_period_end timestamptz,
    cancel_at_period_end boolean NOT NULL DEFAULT false,
    -- When Bachs made the event that this comes from. Older events arrive late at times, and are skipped.
    changed_at timestamptz NOT NULL
);
CREATE INDEX ON billing_subscriptions (user_id);

INSERT INTO billing_subscriptions (subscription_id, user_id, customer_id, product_id, status, current_period_end,
    cancel_at_period_end, changed_at)
SELECT DISTINCT ON (subscription_id) subscription_id, user_id, customer_id, product_id, status, current_period_end,
    cancel_at_period_end, changed_at
FROM subscriptions ORDER BY subscription_id, changed_at DESC;

-- One subscription of each person, the one that decides about Pro: one that goes on, before one whose payment is late,
-- before one that was canceled for the end of its time, and all of these before one that has ended.
CREATE VIEW main_subscriptions AS
SELECT DISTINCT ON (user_id) user_id, subscription_id, customer_id, product_id, status, current_period_end,
    cancel_at_period_end, changed_at
FROM billing_subscriptions
ORDER BY user_id,
    CASE
        WHEN status NOT IN ('trialing', 'active', 'past_due') THEN 3
        WHEN cancel_at_period_end THEN 2
        WHEN status = 'past_due' THEN 1
        ELSE 0
    END,
    CASE WHEN status IN ('trialing', 'active', 'past_due') THEN current_period_end END DESC NULLS LAST,
    changed_at DESC, subscription_id;

-- What the program from before stores. This comes before its insert, so it also sees an event that is older than the
-- one row it has for the person, and that it would skip.
CREATE FUNCTION keep_each_subscription() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO billing_subscriptions (subscription_id, user_id, customer_id, product_id, status, current_period_end,
        cancel_at_period_end, changed_at)
    VALUES (NEW.subscription_id, NEW.user_id, NEW.customer_id, NEW.product_id, NEW.status, NEW.current_period_end,
        NEW.cancel_at_period_end, NEW.changed_at)
    ON CONFLICT (subscription_id) DO UPDATE SET customer_id = excluded.customer_id, product_id = excluded.product_id,
        status = excluded.status, current_period_end = excluded.current_period_end,
        cancel_at_period_end = excluded.cancel_at_period_end, changed_at = excluded.changed_at
    WHERE billing_subscriptions.user_id = excluded.user_id
        AND billing_subscriptions.changed_at <= excluded.changed_at;
    RETURN NEW;
END
$$;
CREATE TRIGGER keep_each BEFORE INSERT ON subscriptions
    FOR EACH ROW WHEN (pg_trigger_depth() = 0) EXECUTE FUNCTION keep_each_subscription();

-- What the new program stores, for the one from before, also if somebody goes back to it.
CREATE FUNCTION keep_main_subscription() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO subscriptions (user_id, customer_id, subscription_id, product_id, status, current_period_end,
        cancel_at_period_end, changed_at)
    SELECT user_id, customer_id, subscription_id, product_id, status, current_period_end, cancel_at_period_end,
        changed_at
    FROM main_subscriptions WHERE user_id = NEW.user_id
    ON CONFLICT (user_id) DO UPDATE SET customer_id = excluded.customer_id,
        subscription_id = excluded.subscription_id, product_id = excluded.product_id, status = excluded.status,
        current_period_end = excluded.current_period_end, cancel_at_period_end = excluded.cancel_at_period_end,
        changed_at = excluded.changed_at;
    RETURN NULL;
END
$$;
CREATE TRIGGER keep_main AFTER INSERT OR UPDATE ON billing_subscriptions
    FOR EACH ROW WHEN (pg_trigger_depth() = 0) EXECUTE FUNCTION keep_main_subscription();
