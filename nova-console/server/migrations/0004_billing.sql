-- What people pay for, as Bachs last told it. A subscription that gives access makes its owner Pro.
CREATE TABLE subscriptions (
    user_id uuid PRIMARY KEY REFERENCES users ON DELETE CASCADE,
    -- Kept after a subscription ends, so that the same customer pays again.
    customer_id text NOT NULL,
    subscription_id text NOT NULL,
    product_id text NOT NULL,
    status text NOT NULL,
    current_period_end timestamptz,
    cancel_at_period_end boolean NOT NULL DEFAULT false,
    -- When Bachs made the event that this comes from. Older events arrive late at times, and are skipped.
    changed_at timestamptz NOT NULL
);

-- Bachs sends an event at least once. Each is handled once.
CREATE TABLE billing_events (
    id text PRIMARY KEY,
    received_at timestamptz NOT NULL DEFAULT now()
);
