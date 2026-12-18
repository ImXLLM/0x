//! TRANSPLANT — the `OneRing` `kian-db` transactional outbox contract
//! (crates/db/src/outbox.rs @ `003012bc`), the bridge from money-state changes
//! to later consumers.
//!
//! `OneRing` wording kept intact: events are inserted in the same transaction as
//! the money-state change — "happened but unannounced" is impossible. Dispatch
//! happens later by reading `published = FALSE` and marking them done. The
//! `published` flip runs inside `BEGIN IMMEDIATE` so a worker crash can only
//! ever lead to a re-dispatch (at-least-once), never to a silent loss.

use crate::error::DbResult;
use crate::store::{Db, OutboxRow};

/// The only Step-1 event kind: a settled order awaits delivery.
pub const ORDER_SETTLED_EVENT: &str = "ORDER_SETTLED";

/// Events awaiting dispatch in insertion order (rowid — the real production order).
///
/// # Errors
/// SQL error.
#[must_use = "unannounced events are a decision, not a side effect"]
pub async fn pending_outbox(db: &Db, limit: i64) -> DbResult<Vec<OutboxRow>> {
    sqlx::query_as::<_, OutboxRow>(
        "SELECT id, event_type, payload, created_at FROM outbox \
         WHERE published = FALSE ORDER BY id ASC LIMIT ?",
    )
    .bind(limit)
    .fetch_all(db.pool())
    .await
    .map_err(Into::into)
}

/// Mark events as dispatched — `BEGIN IMMEDIATE`, returns the number of changed rows.
///
/// # Errors
/// SQL error.
pub async fn mark_outbox_published(db: &Db, ids: &[i64]) -> DbResult<u64> {
    let mut n = 0_u64;
    let mut tx = db.pool().begin_with("BEGIN IMMEDIATE").await?;
    for id in ids {
        n += sqlx::query("UPDATE outbox SET published = TRUE WHERE id = ? AND published = FALSE")
            .bind(id)
            .execute(&mut *tx)
            .await?
            .rows_affected();
    }
    tx.commit().await?;
    Ok(n)
}

/// Standalone enqueue (outside the settle transaction) — reserved for Step-2
/// event kinds; Step-1 settlement enqueues atomically inside [`crate::store::Db::settle_order`].
///
/// # Errors
/// SQL error.
pub async fn enqueue_outbox(
    db: &Db,
    event_type: &str,
    payload: &serde_json::Value,
    now: i64,
) -> DbResult<()> {
    sqlx::query("INSERT INTO outbox (event_type, payload, created_at, published) \
                 VALUES (?, ?, ?, FALSE)")
        .bind(event_type)
        .bind(payload.to_string())
        .bind(now)
        .execute(db.pool())
        .await?;
    Ok(())
}
