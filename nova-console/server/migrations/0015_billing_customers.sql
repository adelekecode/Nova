-- Whose customer at Bachs somebody is. Bachs knows customers by their email, so two accounts can come with the same
-- one. Then it is shared for good, and the billing page, which shows all receipts of a customer, stays closed for both.
CREATE TABLE billing_customers (
    customer_id text PRIMARY KEY,
    -- The first account that came with it. Nobody once that account is deleted, and then the next one can have it.
    user_id uuid REFERENCES users ON DELETE SET NULL,
    is_shared boolean NOT NULL DEFAULT false
);

INSERT INTO billing_customers (customer_id, user_id, is_shared)
SELECT customer_id, (array_agg(user_id ORDER BY changed_at))[1], count(*) > 1 FROM subscriptions GROUP BY customer_id;
