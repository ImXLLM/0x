-- 0x · Step 2 "Autonomous Engine" (Zero-HITL pipeline) — directive 0X-EXEC-STEP-2-50PCT
--
-- (1) orders: the status column widens to the 6-state machine
--       PENDING → DETECTED → CONFIRMING → SETTLED → DISPATCHED
--                                 ↘ EXPIRED (janitor; revive ≤ 24 h on valid payment)
--     SQLite cannot ALTER a CHECK constraint, so the table is rebuilt and the
--     rows carried over verbatim (standard 12-step recreate, portable SQL).
--     New columns: detected_at (Unix seconds of first accepted detection),
--                  detected_block (chain height of the detecting transfer).
-- (2) consumed_txs — the anti-double-spend guard: one row per (tx_hash, log_index)
--     ever applied to an order; the PRIMARY KEY makes a replayed log a no-op.
-- (3) scanner_state — the durable per-chain cursor (crash-safe resumption).
-- (4) block_headers — stored header chain for re-org detection (parent linkage).

CREATE TABLE orders_step2 (
    id              TEXT PRIMARY KEY,
    product_id      TEXT NOT NULL REFERENCES products(id),
    email           TEXT,
    status          TEXT NOT NULL DEFAULT 'PENDING'
                        CHECK (status IN ('PENDING', 'DETECTED', 'CONFIRMING',
                                          'SETTLED', 'DISPATCHED', 'EXPIRED')),
    expected_amount BIGINT NOT NULL,
    paid_amount     BIGINT,
    deposit_address TEXT NOT NULL,
    tx_hash         TEXT,
    session_token   TEXT NOT NULL,
    created_at      BIGINT NOT NULL,
    expires_at      BIGINT NOT NULL,
    detected_at     BIGINT,
    detected_block  BIGINT
);

INSERT INTO orders_step2 (id, product_id, email, status, expected_amount, paid_amount,
                          deposit_address, tx_hash, session_token, created_at, expires_at,
                          detected_at, detected_block)
SELECT id, product_id, email, status, expected_amount, paid_amount,
       deposit_address, tx_hash, session_token, created_at, expires_at,
       NULL, NULL
FROM orders;

DROP TABLE orders;
ALTER TABLE orders_step2 RENAME TO orders;

CREATE INDEX IF NOT EXISTS idx_orders_status     ON orders(status);
CREATE INDEX IF NOT EXISTS idx_orders_expires_at ON orders(expires_at);
CREATE INDEX IF NOT EXISTS idx_orders_confirm    ON orders(status, detected_block);

-- Anti-double-spend: a (tx_hash, log_index) pair can be applied to exactly one
-- order, exactly once — the unique key is the guard, everything else is logic.
CREATE TABLE IF NOT EXISTS consumed_txs (
    tx_hash      TEXT NOT NULL,
    log_index    INTEGER NOT NULL,
    order_id     TEXT NOT NULL,
    amount_micro INTEGER NOT NULL,
    block_number INTEGER NOT NULL,
    created_at   INTEGER NOT NULL,
    PRIMARY KEY (tx_hash, log_index)
);
CREATE INDEX IF NOT EXISTS idx_consumed_txs_order ON consumed_txs(order_id);

-- Durable scanner cursor: on restart the engine resumes at last_scanned_block + 1.
CREATE TABLE IF NOT EXISTS scanner_state (
    chain_id          INTEGER PRIMARY KEY,
    last_scanned_block INTEGER NOT NULL,
    updated_at        INTEGER NOT NULL
);

-- Header chain for re-org detection: parent_hash of block N must equal the
-- stored block_hash of block N-1; a mismatch halts the scanner (fail-closed).
CREATE TABLE IF NOT EXISTS block_headers (
    block_number INTEGER PRIMARY KEY,
    block_hash   TEXT NOT NULL,
    parent_hash  TEXT NOT NULL,
    created_at   INTEGER NOT NULL
);
