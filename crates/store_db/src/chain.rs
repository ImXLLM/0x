//! Step-2 chain primitives — the durable state the autonomous engine needs:
//! the per-chain scanner cursor, the anti-double-spend consumption guard, the
//! re-org-detecting header chain, and the 6-state order transitions.
//!
//! Structural rule carried over from the `OneRing` kernel: every multi-write
//! mutation runs inside `BEGIN IMMEDIATE` (write-lock-first), and a state flip
//! that must never be "half-applied" commits together with its side effects:
//!  * consume + detect land in ONE transaction — a log can never be counted
//!    without the order knowing, nor can an order detect without the log being
//!    spent (replay of the same `(tx_hash, log_index)` is a no-op by the PK);
//!  * consume + partial accumulation land in ONE transaction — a replayed
//!    underpayment can never double-credit `paid_amount`;
//!  * settle + outbox enqueue land in ONE transaction — "happened but
//!    unannounced" stays impossible.

use sqlx::FromRow;

use crate::error::DbResult;
use crate::store::{Db, OrderRow};

/// Verdict of a header write — the re-org detector's vocabulary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HeaderVerdict {
    /// New header recorded and parent-consistent (or no stored ancestor yet).
    Recorded,
    /// This exact header was already recorded — a harmless re-fetch.
    Known,
    /// The chain diverged underneath us: `(block_number, stored_parent_or_self)`.
    Reorg(i64, String),
}

/// Verdict of a log consumption attempt — the double-spend guard's vocabulary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConsumeVerdict {
    /// The log was spent and the order updated, atomically.
    Consumed,
    /// The `(tx_hash, log_index)` pair was already applied — replay ignored.
    AlreadyConsumed,
    /// The order row did not accept the flip in the same transaction — the
    /// consumption is rolled back so the log stays spendable by another order.
    OrderNotClaimable,
}

/// One persisted scanner cursor row.
#[derive(Debug, Clone, FromRow)]
pub struct ScannerStateRow {
    /// EVM chain id (Base mainnet = 8453).
    pub chain_id: i64,
    /// Highest block whose logs have been fully processed.
    pub last_scanned_block: i64,
    /// Highest chain tip observed by the worker (Step-3 telemetry).
    pub tip_block: i64,
    /// Unix seconds of the last cursor write.
    pub updated_at: i64,
}

/// Read the scanner cursor for a chain.
///
/// # Errors
/// [`DbError::Sqlx`].
pub async fn get_scanner_state(db: &Db, chain_id: i64) -> DbResult<Option<ScannerStateRow>> {
    sqlx::query_as::<_, ScannerStateRow>(
        "SELECT chain_id, last_scanned_block, tip_block, updated_at \
         FROM scanner_state WHERE chain_id = ?",
    )
    .bind(chain_id)
    .fetch_optional(db.pool())
    .await
    .map_err(Into::into)
}

/// Upsert the scanner cursor together with the observed chain tip
/// (`BEGIN IMMEDIATE` — one writer, always durable). The cursor write doubles
/// as the worker's durable heartbeat: Step-3 telemetry ages `updated_at` into
/// a health verdict for the Founder Flight Deck.
///
/// # Errors
/// [`DbError::Sqlx`].
pub async fn set_scanner_state(
    db: &Db,
    chain_id: i64,
    last_block: i64,
    tip_block: i64,
    now: i64,
) -> DbResult<()> {
    let mut tx = db.pool().begin_with("BEGIN IMMEDIATE").await?;
    sqlx::query(
        "INSERT INTO scanner_state (chain_id, last_scanned_block, tip_block, updated_at) \
         VALUES (?, ?, ?, ?) \
         ON CONFLICT(chain_id) DO UPDATE SET last_scanned_block = excluded.last_scanned_block, \
         tip_block = excluded.tip_block, updated_at = excluded.updated_at",
    )
    .bind(chain_id)
    .bind(last_block)
    .bind(tip_block)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

/// Record one block header and check parent linkage against the stored chain:
/// the fetched `parent_hash` must equal the stored hash of `block_number − 1`
/// (when that ancestor is known), and a re-fetched number must not change hash.
///
/// # Errors
/// [`DbError::Sqlx`].
pub async fn record_block_header(
    db: &Db,
    block_number: i64,
    block_hash: &str,
    parent_hash: &str,
    now: i64,
) -> DbResult<HeaderVerdict> {
    // Same number, different hash → the chain rewrote itself under us.
    let stored: Option<String> =
        sqlx::query_scalar("SELECT block_hash FROM block_headers WHERE block_number = ?")
            .bind(block_number)
            .fetch_optional(db.pool())
            .await?;
    if let Some(prev) = &stored {
        if prev != block_hash {
            return Ok(HeaderVerdict::Reorg(block_number, prev.clone()));
        }
        return Ok(HeaderVerdict::Known);
    }
    // Parent continuity against the stored ancestor (when present).
    let stored_parent: Option<String> = if block_number > 0 {
        sqlx::query_scalar("SELECT block_hash FROM block_headers WHERE block_number = ?")
            .bind(block_number - 1)
            .fetch_optional(db.pool())
            .await?
    } else {
        None
    };
    if let Some(ancestor) = &stored_parent {
        if ancestor != parent_hash {
            return Ok(HeaderVerdict::Reorg(block_number, ancestor.clone()));
        }
    }
    sqlx::query(
        "INSERT INTO block_headers (block_number, block_hash, parent_hash, created_at) \
         VALUES (?, ?, ?, ?) ON CONFLICT(block_number) DO NOTHING",
    )
    .bind(block_number)
    .bind(block_hash)
    .bind(parent_hash)
    .bind(now)
    .execute(db.pool())
    .await?;
    Ok(HeaderVerdict::Recorded)
}

/// Re-org recovery — revert every effect recorded on the orphaned segment
/// (`block_number >= from_block`), one atomic `BEGIN IMMEDIATE` transaction:
///   * the rewritten **headers** are forgotten — the canonical (fork) headers
///     can re-record with clean parent linkage from the fork point;
///   * consumed pairs on the segment are **deleted** — the canonical re-scan
///     re-consumes surviving transfers from scratch (fresh PK rows at the
///     canonical height, so the confirmation clock restarts honestly);
///     pairs already applied to `SETTLED`/`DISPATCHED` orders are **kept**:
///     a delivered sale is immutable history and its revenue stays booked;
///   * their credited amounts are subtracted back out of `paid_amount`
///     (a phantom credit from a block the chain rewrote can never widen the
///     settlement gate — zero-value rescue is impossible);
///   * detections that rode the segment flip back to `PENDING`
///     (`detected_at` / `detected_block` cleared) — an orphaned transfer can
///     never settle, and a transfer that survives the fork is simply
///     re-detected by the next tick's normal pipeline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReorgRevert {
    /// Stored headers purged from the fork point upward.
    pub headers: u64,
    /// Consumed `(tx_hash, log_index)` pairs rolled back.
    pub pairs: u64,
    /// `DETECTED`/`CONFIRMING` orders reverted to `PENDING`.
    pub detections: u64,
}

/// Run the re-org revert — see [`ReorgRevert`].
///
/// # Errors
/// [`DbError::Sqlx`].
pub async fn revert_orphaned_segment(db: &Db, from_block: i64) -> DbResult<ReorgRevert> {
    let mut tx = db.pool().begin_with("BEGIN IMMEDIATE").await?;
    // Per-order sums of the orphaned credits — computed before deletion.
    // Settlements already dispatched are immutable: their pairs stay booked.
    let rows: Vec<(String, i64)> = sqlx::query_as(
        "SELECT order_id, COALESCE(SUM(amount_micro), 0) FROM consumed_txs \
         WHERE block_number >= ? \
         AND order_id NOT IN (SELECT id FROM orders WHERE status IN ('SETTLED', 'DISPATCHED')) \
         GROUP BY order_id",
    )
    .bind(from_block)
    .fetch_all(&mut *tx)
    .await?;
    for (order_id, sum) in &rows {
        sqlx::query(
            "UPDATE orders SET paid_amount = \
             CASE WHEN COALESCE(paid_amount, 0) - ? <= 0 THEN NULL ELSE paid_amount - ? END \
             WHERE id = ?",
        )
        .bind(sum)
        .bind(sum)
        .bind(order_id)
        .execute(&mut *tx)
        .await?;
    }
    let headers = sqlx::query("DELETE FROM block_headers WHERE block_number >= ?")
        .bind(from_block)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    let pairs = sqlx::query(
        "DELETE FROM consumed_txs WHERE block_number >= ? \
         AND order_id NOT IN (SELECT id FROM orders WHERE status IN ('SETTLED', 'DISPATCHED'))",
    )
    .bind(from_block)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    let detections = sqlx::query(
        "UPDATE orders SET status = 'PENDING', detected_at = NULL, detected_block = NULL \
         WHERE status IN ('DETECTED', 'CONFIRMING') AND detected_block >= ?",
    )
    .bind(from_block)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    tx.commit().await?;
    Ok(ReorgRevert {
        headers,
        pairs,
        detections,
    })
}

/// Orders the matching ladder may claim: `PENDING` (any age) plus `EXPIRED`
/// inside the 24 h revival window — the Zero-HITL candidate set.
///
/// # Errors
/// [`DbError::Sqlx`].
pub async fn find_claimable_orders(
    db: &Db,
    deposit_address_lower: &str,
    now: i64,
    revive_window_secs: i64,
) -> DbResult<Vec<OrderRow>> {
    let cutoff = now.saturating_sub(revive_window_secs);
    sqlx::query_as::<_, OrderRow>(
        "SELECT id, product_id, email, status, expected_amount, paid_amount, \
         deposit_address, tx_hash, session_token, created_at, expires_at, \
         detected_at, detected_block \
         FROM orders WHERE LOWER(deposit_address) = ? \
         AND (status = 'PENDING' OR (status = 'EXPIRED' AND expires_at >= ?)) \
         ORDER BY created_at ASC, id ASC",
    )
    .bind(deposit_address_lower)
    .bind(cutoff)
    .fetch_all(db.pool())
    .await
    .map_err(Into::into)
}

/// Orders the confirmation tracker watches: `DETECTED` / `CONFIRMING`.
///
/// # Errors
/// [`DbError::Sqlx`].
pub async fn find_in_flight_orders(db: &Db) -> DbResult<Vec<OrderRow>> {
    sqlx::query_as::<_, OrderRow>(
        "SELECT id, product_id, email, status, expected_amount, paid_amount, \
         deposit_address, tx_hash, session_token, created_at, expires_at, \
         detected_at, detected_block \
         FROM orders WHERE status IN ('DETECTED', 'CONFIRMING') \
         ORDER BY detected_block ASC, created_at ASC, id ASC",
    )
    .fetch_all(db.pool())
    .await
    .map_err(Into::into)
}

/// Atomically spend a log and flip its order to `DETECTED` (or revive a fresh
/// `EXPIRED` order the same way) — one `BEGIN IMMEDIATE` transaction:
/// the unique key on `consumed_txs` rejects the replay, and a failed order flip
/// rolls the consumption back so another order can still claim the log.
///
/// # Errors
/// [`DbError::Sqlx`].
#[allow(clippy::too_many_arguments)]
pub async fn consume_and_detect(
    db: &Db,
    tx_hash: &str,
    log_index: i64,
    order_id: &str,
    amount_micro: i64,
    block_number: i64,
    now: i64,
) -> DbResult<ConsumeVerdict> {
    let mut tx = db.pool().begin_with("BEGIN IMMEDIATE").await?;
    let inserted = sqlx::query(
        "INSERT INTO consumed_txs (tx_hash, log_index, order_id, amount_micro, block_number, \
         created_at) VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(tx_hash)
    .bind(log_index)
    .bind(order_id)
    .bind(amount_micro)
    .bind(block_number)
    .bind(now)
    .execute(&mut *tx)
    .await;
    if let Err(sqlx::Error::Database(ref db_err)) = inserted {
        if db_err.message().contains("UNIQUE constraint failed") {
            tx.rollback().await?;
            return Ok(ConsumeVerdict::AlreadyConsumed);
        }
    }
    inserted?;
    let flipped = sqlx::query(
        "UPDATE orders SET status = 'DETECTED', \
         paid_amount = COALESCE(paid_amount, 0) + ?, tx_hash = ?, \
         detected_at = ?, detected_block = ? WHERE id = ? AND status IN ('PENDING', 'EXPIRED')",
    )
    .bind(amount_micro)
    .bind(tx_hash)
    .bind(now)
    .bind(block_number)
    .bind(order_id)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if flipped == 0 {
        tx.rollback().await?;
        return Ok(ConsumeVerdict::OrderNotClaimable);
    }
    tx.commit().await?;
    Ok(ConsumeVerdict::Consumed)
}

/// Atomically spend a log and credit a partial (under-tolerance) payment to a
/// `PENDING` order — one transaction, so a replayed underpayment can never
/// double-credit `paid_amount` and an underpaid order never leaves `PENDING`.
/// Returns the new cumulative `paid_amount`.
///
/// # Errors
/// [`DbError::Sqlx`].
pub async fn consume_and_accumulate(
    db: &Db,
    tx_hash: &str,
    log_index: i64,
    order_id: &str,
    amount_micro: i64,
    block_number: i64,
    now: i64,
) -> DbResult<ConsumeVerdict> {
    let mut tx = db.pool().begin_with("BEGIN IMMEDIATE").await?;
    let inserted = sqlx::query(
        "INSERT INTO consumed_txs (tx_hash, log_index, order_id, amount_micro, block_number, \
         created_at) VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(tx_hash)
    .bind(log_index)
    .bind(order_id)
    .bind(amount_micro)
    .bind(block_number)
    .bind(now)
    .execute(&mut *tx)
    .await;
    if let Err(sqlx::Error::Database(ref db_err)) = inserted {
        if db_err.message().contains("UNIQUE constraint failed") {
            tx.rollback().await?;
            return Ok(ConsumeVerdict::AlreadyConsumed);
        }
    }
    inserted?;
    let credited = sqlx::query(
        "UPDATE orders SET paid_amount = COALESCE(paid_amount, 0) + ? \
         WHERE id = ? AND status = 'PENDING'",
    )
    .bind(amount_micro)
    .bind(order_id)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if credited == 0 {
        tx.rollback().await?;
        return Ok(ConsumeVerdict::OrderNotClaimable);
    }
    tx.commit().await?;
    Ok(ConsumeVerdict::Consumed)
}

/// Flip a `PENDING` order whose **cumulative** `paid_amount` has reached the
/// settlement gate to `DETECTED` — the completion path for guests who pay in
/// several under-tolerance chunks. The last chunk is already consumed by
/// [`consume_and_accumulate`]; this records which transfer completed it.
/// Returns `false` when the row did not accept the flip.
///
/// # Errors
/// [`DbError::Sqlx`].
pub async fn promote_accumulated(
    db: &Db,
    order_id: &str,
    tx_hash: &str,
    block_number: i64,
    now: i64,
) -> DbResult<bool> {
    let res = sqlx::query(
        "UPDATE orders SET status = 'DETECTED', tx_hash = ?, detected_at = ?, \
         detected_block = ? WHERE id = ? AND status = 'PENDING'",
    )
    .bind(tx_hash)
    .bind(now)
    .bind(block_number)
    .bind(order_id)
    .execute(db.pool())
    .await?;
    Ok(res.rows_affected() > 0)
}

/// Promote an in-flight order one stage up the machine (`DETECTED` →
/// `CONFIRMING`). Returns `false` when the guarded row did not match.
///
/// # Errors
/// [`DbError::Sqlx`].
pub async fn promote_order(db: &Db, order_id: &str, now: i64) -> DbResult<bool> {
    let res = sqlx::query(
        "UPDATE orders SET status = 'CONFIRMING', detected_at = COALESCE(detected_at, ?) \
         WHERE id = ? AND status = 'DETECTED'",
    )
    .bind(now)
    .bind(order_id)
    .execute(db.pool())
    .await?;
    Ok(res.rows_affected() > 0)
}

/// Settle an in-flight order and enqueue the delivery event in ONE
/// `BEGIN IMMEDIATE` transaction — the `OneRing` outbox contract, unchanged.
/// Returns `false` when the order was no longer `DETECTED`/`CONFIRMING`.
///
/// # Errors
/// [`DbError::Sqlx`].
pub async fn settle_in_flight(
    db: &Db,
    order_id: &str,
    event_payload: &serde_json::Value,
    now: i64,
) -> DbResult<bool> {
    let mut tx = db.pool().begin_with("BEGIN IMMEDIATE").await?;
    let res = sqlx::query(
        "UPDATE orders SET status = 'SETTLED' WHERE id = ? AND status IN ('DETECTED', 'CONFIRMING')",
    )
    .bind(order_id)
    .execute(&mut *tx)
    .await?;
    if res.rows_affected() == 0 {
        tx.rollback().await?;
        return Ok(false);
    }
    sqlx::query("INSERT INTO outbox (event_type, payload, created_at, published) \
                 VALUES ('ORDER_SETTLED', ?, ?, FALSE)")
        .bind(event_payload.to_string())
        .bind(now)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(true)
}

/// Flip a settled order to `DISPATCHED` once its delivery event went out.
/// Returns `false` when the order was not `SETTLED`.
///
/// # Errors
/// [`DbError::Sqlx`].
pub async fn mark_order_dispatched(db: &Db, order_id: &str) -> DbResult<bool> {
    let res = sqlx::query(
        "UPDATE orders SET status = 'DISPATCHED' WHERE id = ? AND status = 'SETTLED'",
    )
    .bind(order_id)
    .execute(db.pool())
    .await?;
    Ok(res.rows_affected() > 0)
}

/// Count orders per stage for telemetry — `(pending, in_flight, settled_or_dispatched)`.
///
/// # Errors
/// [`DbError::Sqlx`].
pub async fn count_order_stages(db: &Db) -> DbResult<(i64, i64, i64)> {
    let pending: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM orders WHERE status = 'PENDING'")
        .fetch_one(db.pool())
        .await?;
    let in_flight: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM orders WHERE status IN ('DETECTED', 'CONFIRMING')")
            .fetch_one(db.pool())
            .await?;
    let done: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM orders WHERE status IN ('SETTLED', 'DISPATCHED')")
            .fetch_one(db.pool())
            .await?;
    Ok((pending, in_flight, done))
}

/// Consume-verdict display helper — honest one-line rendering for logs.
impl ConsumeVerdict {
    /// Short wire label.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Consumed => "consumed",
            Self::AlreadyConsumed => "already-consumed",
            Self::OrderNotClaimable => "order-not-claimable",
        }
    }
}
