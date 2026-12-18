-- 0x · Step 1 Steel Core — guest orders
-- Status lifecycle: 'PENDING' → 'SETTLED' (paid ≥ expected − 5¢, spec 9B)
--                              or 'PENDING' → 'EXPIRED' (payment window closed).
-- expected_amount/paid_amount are micro-USDT i64 — the floating-cent jitter
-- (visible +$0.01..=+$0.25) makes every on-chain amount uniquely matchable.
CREATE TABLE IF NOT EXISTS orders (
    id              TEXT PRIMARY KEY,
    product_id      TEXT NOT NULL REFERENCES products(id),
    email           TEXT,
    status          TEXT NOT NULL DEFAULT 'PENDING'
                        CHECK (status IN ('PENDING', 'SETTLED', 'EXPIRED')),
    expected_amount BIGINT NOT NULL,
    paid_amount     BIGINT,
    deposit_address TEXT NOT NULL,
    tx_hash         TEXT,
    session_token   TEXT NOT NULL,
    created_at      BIGINT NOT NULL,
    expires_at      BIGINT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_orders_status    ON orders(status);
CREATE INDEX IF NOT EXISTS idx_orders_expires_at ON orders(expires_at);
