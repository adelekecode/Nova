-- Nothing if Bachs named a customer that belongs to another account here. Then the payment counts, and nothing of that
-- customer is shown.
ALTER TABLE subscriptions ALTER COLUMN customer_id DROP NOT NULL;
