-- 0x · Step 1 Steel Core — product catalog
-- Portable SQL (Decision 4B): TEXT/BIGINT/BOOLEAN — identical semantics on
-- SQLite and PostgreSQL. Money is micro-USDT (10⁻⁶) in BIGINT — no floats.
CREATE TABLE IF NOT EXISTS products (
    id          TEXT PRIMARY KEY,
    slug        TEXT NOT NULL UNIQUE,
    title       TEXT NOT NULL,
    price_usdt  BIGINT NOT NULL,
    r2_key      TEXT NOT NULL,
    active      BOOLEAN NOT NULL DEFAULT TRUE,
    created_at  BIGINT NOT NULL
);
