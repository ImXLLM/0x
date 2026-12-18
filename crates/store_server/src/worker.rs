//! The outbox worker — expired-order sweeps + `ORDER_SETTLED` delivery dispatch.
//!
//! Semantics (`OneRing` outbox contract): events are read `published = FALSE`,
//! dispatched, then marked published inside `BEGIN IMMEDIATE`. A crash between
//! dispatch and mark re-dispatches on restart (at-least-once); a failure inside
//! dispatch leaves the event unpublished and it is retried next tick.

use crate::state::AppState;
use crate::util;
use serde_json::Value;
use store_db::{pending_outbox, OutboxRow, ORDER_SETTLED_EVENT};
use store_storage::MAX_PRESIGN_EXPIRY_SECS;

/// Worker cadence — 2 s ticks.
pub const TICK_SECS: u64 = 2;

/// Maximum events claimed per tick.
pub const BATCH_LIMIT: i64 = 16;

/// One full worker tick: expire stale orders, drain the outbox, deliver.
pub async fn run_tick(state: &AppState) {
    let now = util::unix_now();
    match state.db.expire_stale_orders(now).await {
        Ok(n) if n > 0 => println!("[worker] expired {n} stale order(s)"),
        Ok(_) => {}
        Err(e) => eprintln!("[worker] expire sweep failed: {e}"),
    }

    let events = match pending_outbox(&state.db, BATCH_LIMIT).await {
        Ok(v) => v,
        Err(e) => {
            eprintln!("[worker] outbox read failed: {e}");
            return;
        }
    };
    if events.is_empty() {
        return;
    }

    let mut delivered: Vec<i64> = Vec::new();
    for ev in &events {
        if dispatch(&state.presigner, ev) {
            delivered.push(ev.id);
        }
    }
    if !delivered.is_empty() {
        match store_db::mark_outbox_published(&state.db, &delivered).await {
            Ok(n) => println!("[worker] dispatched {n} event(s)"),
            Err(e) => eprintln!("[worker] outbox mark failed (events will re-dispatch): {e}"),
        }
    }
}

/// Deliver one event — `true` when it must be marked published.
fn dispatch(presigner: &store_storage::Presigner, ev: &OutboxRow) -> bool {
    if ev.event_type != ORDER_SETTLED_EVENT {
        eprintln!(
            "[worker] unknown outbox event kind {} (id {})",
            ev.event_type, ev.id
        );
        return false;
    }
    let payload: Value = match serde_json::from_str(&ev.payload) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("[worker] outbox {} has unreadable payload: {e}", ev.id);
            return false;
        }
    };
    let order_id = payload.get("order_id").and_then(Value::as_str).unwrap_or("?");
    let email = payload.get("email").and_then(Value::as_str).unwrap_or("-");
    let Some(r2_key) = payload.get("r2_key").and_then(Value::as_str) else {
        eprintln!("[worker] outbox {} payload misses r2_key", ev.id);
        return false;
    };
    match presigner.presign_get(r2_key, MAX_PRESIGN_EXPIRY_SECS, util::unix_now()) {
        Ok(url) => {
            println!("[delivery] order={order_id} email={email} url={url}");
            true
        }
        Err(e) => {
            eprintln!("[worker] presign failed for order {order_id}: {e}");
            false
        }
    }
}
