//! TRANSPLANT — the `OneRing` `kian-db` persistence kernel
//! (crates/db/src/store.rs + crates/db/src/outbox.rs @ `5319f5d3`), adapted to
//! the 0x Step-1 schema.
//!
//! Structural principles carried over unchanged:
//!  * SQLite WAL + `synchronous = NORMAL` + `busy_timeout` via connect options
//!    (the `OneRing` pragma contract — stable durability at lower fsync cost);
//!  * multi-statement money mutations run inside `BEGIN IMMEDIATE`
//!    (write-lock-first, no deferred-upgrade `SQLITE_BUSY` windows);
//!  * the transactional outbox — orders flip and outbox events commit atomically,
//!    "happened but unannounced" is impossible;
//!  * the domain (this crate's callers) never sees raw `sqlx` transactions.
//!
//! Step-2 extension: [`crate::chain`] adds the autonomous-engine primitives
//! (scanner cursor, anti-double-spend consumption, header chain, 6-state
//! transitions) on the same `BEGIN IMMEDIATE` discipline.

use sqlx::sqlite::{
    SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous,
};
use sqlx::{FromRow, SqlitePool};
use std::path::Path;
use std::str::FromStr;
use std::time::Duration;

use crate::error::{DbError, DbResult};

/// A product catalog row.
#[derive(Debug, Clone, FromRow)]
pub struct ProductRow {
    /// UUID v4.
    pub id: String,
    /// URL-safe slug (unique among active products).
    pub slug: String,
    /// Display title.
    pub title: String,
    /// Price in micro-USDT (`10⁻⁶`).
    pub price_usdt: i64,
    /// R2 object key of the deliverable ZIP.
    pub r2_key: String,
    /// Soft-delete flag.
    pub active: bool,
    /// Unix seconds.
    pub created_at: i64,
}

/// An order row.
#[derive(Debug, Clone, FromRow)]
pub struct OrderRow {
    /// UUID v4.
    pub id: String,
    /// FK → products.id.
    pub product_id: String,
    /// Optional guest email for delivery.
    pub email: Option<String>,
    /// `PENDING` | `DETECTED` | `CONFIRMING` | `SETTLED` | `DISPATCHED` | `EXPIRED`.
    pub status: String,
    /// The unique floating-cent amount (micro-USDT) this order expects.
    pub expected_amount: i64,
    /// The amount actually seen on-chain (micro-USDT) — accumulates across
    /// partial (under-tolerance) transfers until the settlement gate passes.
    pub paid_amount: Option<i64>,
    /// The store's USDT deposit address.
    pub deposit_address: String,
    /// On-chain transaction hash once detected/settled.
    pub tx_hash: Option<String>,
    /// The guest's capability token (constant-time compared).
    pub session_token: String,
    /// Unix seconds.
    pub created_at: i64,
    /// Payment window deadline (Unix seconds).
    pub expires_at: i64,
    /// Unix seconds of the first accepted detection (Step-2 engine).
    pub detected_at: Option<i64>,
    /// Chain height of the detecting transfer (Step-2 engine).
    pub detected_block: Option<i64>,
}

/// An outbox row (read side of the `OneRing` outbox contract).
#[derive(Debug, Clone, FromRow)]
pub struct OutboxRow {
    /// Rowid — the real production order.
    pub id: i64,
    /// Event kind (e.g. `ORDER_SETTLED`).
    pub event_type: String,
    /// JSON payload snapshot.
    pub payload: String,
    /// Unix seconds.
    pub created_at: i64,
}

/// A new product to insert.
#[derive(Debug, Clone)]
pub struct NewProduct {
    /// Pre-generated UUID v4.
    pub id: String,
    /// URL-safe slug.
    pub slug: String,
    /// Display title.
    pub title: String,
    /// Price in micro-USDT.
    pub price_usdt: i64,
    /// R2 object key.
    pub r2_key: String,
    /// Unix seconds.
    pub created_at: i64,
}

/// A new order to insert.
#[derive(Debug, Clone)]
pub struct NewOrder {
    /// Pre-generated UUID v4.
    pub id: String,
    /// FK → products.id.
    pub product_id: String,
    /// Optional guest email.
    pub email: Option<String>,
    /// The unique floating-cent amount (micro-USDT).
    pub expected_amount: i64,
    /// The store's USDT deposit address.
    pub deposit_address: String,
    /// The guest's capability token.
    pub session_token: String,
    /// Unix seconds.
    pub created_at: i64,
    /// Payment window deadline (Unix seconds).
    pub expires_at: i64,
}

/// The 0x persistence kernel — a WAL-mode SQLite pool with fail-closed semantics.
#[derive(Debug, Clone)]
pub struct Db {
    pool: SqlitePool,
}

impl Db {
    /// Open the pool with the `OneRing` pragma contract: WAL journal, `synchronous
    /// = NORMAL`, 5 s busy timeout, foreign keys ON. Parent directories of the
    /// database file are created (fail-closed on filesystem errors).
    ///
    /// # Errors
    /// [`DbError::Configuration`] for an invalid URL or an unusable data directory;
    /// [`DbError::Sqlx`] when the pool cannot connect.
    pub async fn connect(url: &str) -> DbResult<Self> {
        let path = sqlite_file_path(url)?;
        if let Some(parent) = Path::new(&path).parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).map_err(|e| {
                    DbError::Configuration(format!("cannot create data dir {}: {e}", parent.display()))
                })?;
            }
        }
        let opts = SqliteConnectOptions::from_str(url)
            .map_err(|e| DbError::Configuration(format!("invalid 0X_DATABASE_URL: {e}")))?
            .journal_mode(SqliteJournalMode::Wal)
            .synchronous(SqliteSynchronous::Normal)
            .busy_timeout(Duration::from_secs(5))
            .foreign_keys(true)
            .create_if_missing(true);
        let pool = SqlitePoolOptions::new()
            .max_connections(8)
            .connect_with(opts)
            .await?;
        Ok(Self { pool })
    }

    /// Run the embedded sqlx migrations (`0001_products`, `0002_orders`,
    /// `0003_outbox`) — idempotent, version-tracked in `_sqlx_migrations`.
    ///
    /// # Errors
    /// [`DbError::Migration`] on any SQL failure.
    pub async fn migrate(&self) -> DbResult<()> {
        sqlx::migrate!()
            .run(&self.pool)
            .await
            .map_err(|e| DbError::Migration(e.to_string()))
    }

    /// Read-only access to the underlying pool (worker queries, health checks).
    #[must_use]
    pub fn pool(&self) -> &SqlitePool {
        &self.pool
    }

    /// Insert a product row.
    ///
    /// # Errors
    /// [`DbError::Sqlx`] (check [`DbError::is_unique_violation`] for slug clashes).
    pub async fn insert_product(&self, p: &NewProduct) -> DbResult<()> {
        sqlx::query(
            "INSERT INTO products (id, slug, title, price_usdt, r2_key, active, created_at) \
             VALUES (?, ?, ?, ?, ?, TRUE, ?)",
        )
        .bind(&p.id)
        .bind(&p.slug)
        .bind(&p.title)
        .bind(p.price_usdt)
        .bind(&p.r2_key)
        .bind(p.created_at)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Find an active product by slug.
    ///
    /// # Errors
    /// [`DbError::Sqlx`].
    #[must_use = "a missing product is a decision, not a side effect"]
    pub async fn find_product_by_slug(&self, slug: &str) -> DbResult<Option<ProductRow>> {
        sqlx::query_as::<_, ProductRow>(
            "SELECT id, slug, title, price_usdt, r2_key, active, created_at \
             FROM products WHERE slug = ? AND active = TRUE",
        )
        .bind(slug)
        .fetch_optional(&self.pool)
        .await
        .map_err(Into::into)
    }

    /// Find a product by id (settled orders need the R2 key back).
    ///
    /// # Errors
    /// [`DbError::Sqlx`].
    #[must_use = "a missing product is a decision, not a side effect"]
    pub async fn find_product_by_id(&self, id: &str) -> DbResult<Option<ProductRow>> {
        sqlx::query_as::<_, ProductRow>(
            "SELECT id, slug, title, price_usdt, r2_key, active, created_at \
             FROM products WHERE id = ?",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .map_err(Into::into)
    }

    /// Insert a `PENDING` order.
    ///
    /// # Errors
    /// [`DbError::Sqlx`].
    pub async fn insert_order(&self, o: &NewOrder) -> DbResult<()> {
        sqlx::query(
            "INSERT INTO orders (id, product_id, email, status, expected_amount, \
             paid_amount, deposit_address, tx_hash, session_token, created_at, expires_at) \
             VALUES (?, ?, ?, 'PENDING', ?, NULL, ?, NULL, ?, ?, ?)",
        )
        .bind(&o.id)
        .bind(&o.product_id)
        .bind(&o.email)
        .bind(o.expected_amount)
        .bind(&o.deposit_address)
        .bind(&o.session_token)
        .bind(o.created_at)
        .bind(o.expires_at)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Find an order by id.
    ///
    /// # Errors
    /// [`DbError::Sqlx`].
    #[must_use = "a missing order is a decision, not a side effect"]
    pub async fn find_order(&self, id: &str) -> DbResult<Option<OrderRow>> {
        sqlx::query_as::<_, OrderRow>(
            "SELECT id, product_id, email, status, expected_amount, paid_amount, \
             deposit_address, tx_hash, session_token, created_at, expires_at, \
             detected_at, detected_block \
             FROM orders WHERE id = ?",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .map_err(Into::into)
    }

    /// Settle inside one `BEGIN IMMEDIATE` transaction — the `OneRing` outbox
    /// contract: the `orders` flip and the outbox event commit atomically.
    /// Returns `false` (no-op) when the order was not `PENDING`.
    ///
    /// # Errors
    /// [`DbError::Sqlx`].
    pub async fn settle_order(
        &self,
        order_id: &str,
        paid_micro: i64,
        tx_hash: &str,
        event_type: &str,
        event_payload: &serde_json::Value,
        now: i64,
    ) -> DbResult<bool> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let res = sqlx::query(
            "UPDATE orders SET status = 'SETTLED', paid_amount = ?, tx_hash = ? \
             WHERE id = ? AND status = 'PENDING'",
        )
        .bind(paid_micro)
        .bind(tx_hash)
        .bind(order_id)
        .execute(&mut *tx)
        .await?;
        if res.rows_affected() == 0 {
            tx.rollback().await?;
            return Ok(false);
        }
        sqlx::query("INSERT INTO outbox (event_type, payload, created_at, published) \
                     VALUES (?, ?, ?, FALSE)")
            .bind(event_type)
            .bind(event_payload.to_string())
            .bind(now)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(true)
    }

    /// Expire every `PENDING` order past its payment window.
    ///
    /// # Errors
    /// [`DbError::Sqlx`].
    pub async fn expire_stale_orders(&self, now: i64) -> DbResult<u64> {
        let res = sqlx::query(
            "UPDATE orders SET status = 'EXPIRED' \
             WHERE status = 'PENDING' AND expires_at < ?",
        )
        .bind(now)
        .execute(&self.pool)
        .await?;
        Ok(res.rows_affected())
    }

    // ── Step-3 read surface (public catalog + Founder Flight Deck) ──────────

    /// Every active product, newest first — the public catalog feed.
    ///
    /// # Errors
    /// [`DbError::Sqlx`].
    #[must_use = "the catalog feed is a decision input, not a side effect"]
    pub async fn list_products(&self) -> DbResult<Vec<ProductRow>> {
        sqlx::query_as::<_, ProductRow>(
            "SELECT id, slug, title, price_usdt, r2_key, active, created_at \
             FROM products WHERE active = TRUE ORDER BY created_at DESC, id ASC",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(Into::into)
    }

    /// The most recent orders for the Founder Flight Deck stream — newest
    /// first, bounded by `limit` (the deck pins 50).
    ///
    /// # Errors
    /// [`DbError::Sqlx`].
    #[must_use = "the order stream is a decision input, not a side effect"]
    pub async fn list_recent_orders(&self, limit: i64) -> DbResult<Vec<OrderRow>> {
        sqlx::query_as::<_, OrderRow>(
            "SELECT id, product_id, email, status, expected_amount, paid_amount, \
             deposit_address, tx_hash, session_token, created_at, expires_at, \
             detected_at, detected_block \
             FROM orders ORDER BY created_at DESC, id DESC LIMIT ?",
        )
        .bind(limit)
        .fetch_all(&self.pool)
        .await
        .map_err(Into::into)
    }

    /// Count active products (deck catalog KPI).
    ///
    /// # Errors
    /// [`DbError::Sqlx`].
    #[must_use = "a KPI read is a decision input, not a side effect"]
    pub async fn active_product_count(&self) -> DbResult<i64> {
        sqlx::query_scalar("SELECT COUNT(*) FROM products WHERE active = TRUE")
            .fetch_one(&self.pool)
            .await
            .map_err(Into::into)
    }

    /// Settled revenue — `(SUM(paid_amount), COUNT(*))` over `SETTLED` and
    /// `DISPATCHED` orders. `paid_amount` is what actually landed on-chain,
    /// including tolerated underpayment edges and overpay tips: the honest
    /// number.
    ///
    /// # Errors
    /// [`DbError::Sqlx`].
    #[must_use = "revenue is a decision input, not a side effect"]
    pub async fn settled_volume(&self) -> DbResult<(i64, i64)> {
        let sum: Option<i64> = sqlx::query_scalar(
            "SELECT SUM(paid_amount) FROM orders WHERE status IN ('SETTLED', 'DISPATCHED')",
        )
        .fetch_one(&self.pool)
        .await?;
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM orders WHERE status IN ('SETTLED', 'DISPATCHED')",
        )
        .fetch_one(&self.pool)
        .await?;
        Ok((sum.unwrap_or(0), count))
    }
}

/// Extract the filesystem path from a `sqlite:` URL — `sqlite:data/0x.db`,
/// `sqlite:///abs/path.db` and `sqlite://rel/path.db` are all accepted.
///
/// # Errors
/// [`DbError::Configuration`] when the URL has no `sqlite:` scheme.
fn sqlite_file_path(url: &str) -> DbResult<String> {
    let rest = url
        .strip_prefix("sqlite:")
        .ok_or_else(|| DbError::Configuration("0X_DATABASE_URL must use the sqlite: scheme".into()))?;
    let rest = rest.split('?').next().unwrap_or(rest);
    let rest = rest.strip_prefix("//").unwrap_or(rest);
    Ok(rest.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sqlite_paths_resolve_across_url_shapes() {
        assert_eq!(sqlite_file_path("sqlite:data/0x.db").unwrap(), "data/0x.db");
        assert_eq!(
            sqlite_file_path("sqlite:///tmp/0x.db").unwrap(),
            "/tmp/0x.db"
        );
        assert_eq!(sqlite_file_path("sqlite://data/0x.db").unwrap(), "data/0x.db");
        assert_eq!(
            sqlite_file_path("sqlite:data/0x.db?mode=rwc").unwrap(),
            "data/0x.db"
        );
        assert!(sqlite_file_path("postgres://x").is_err());
    }
}
