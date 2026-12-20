#![forbid(unsafe_code)]
//! `store_db` — the 0x persistence kernel.
//!
//! TRANSPLANT of the `OneRing` `kian-db` money-kernel patterns (pool pragmas,
//! `BEGIN IMMEDIATE` mutations, transactional outbox) onto the Step-1 schema:
//! `products` / `orders` / `outbox` via standard sqlx migrations.
//!
//! Decision 4B — PostgreSQL zero-friction switch: portable SQL types
//! (`TEXT`/`BIGINT`/`BOOLEAN`), no SQLite-specific SQL inside migrations
//! (pragmas live in connect options), and both SQLite/PostgreSQL unique-violation
//! wordings are recognized by [`error::DbError::is_unique_violation`].

pub mod chain;
pub mod error;
pub mod outbox;
pub mod store;

/// Crate id — smoke tests and logs.
pub const NAME: &str = "store_db";

pub use chain::{
    consume_and_accumulate, consume_and_detect, count_order_stages, find_claimable_orders,
    find_in_flight_orders, get_scanner_state, mark_order_dispatched, promote_accumulated,
    promote_order, record_block_header, revert_orphaned_segment, set_scanner_state,
    settle_in_flight, ConsumeVerdict, HeaderVerdict, ReorgRevert, ScannerStateRow,
};
pub use error::{DbError, DbResult};
pub use outbox::{mark_outbox_published, pending_outbox, ORDER_SETTLED_EVENT};
pub use store::{Db, NewOrder, NewProduct, OrderRow, OutboxRow, ProductRow};
