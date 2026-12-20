//! Persistence kernel integration tests — the money-kernel lifecycle on a real
//! WAL SQLite file (`OneRing` kian-db integration-test contract, scaled to 0x).

#![forbid(unsafe_code)]

use serde_json::json;
use store_db::{
    consume_and_accumulate, consume_and_detect, mark_outbox_published, pending_outbox,
    promote_order, record_block_header, revert_orphaned_segment, settle_in_flight, ConsumeVerdict,
    Db, HeaderVerdict, NewOrder, NewProduct, ORDER_SETTLED_EVENT,
};

async fn fresh_db() -> Db {
    let dir = std::env::temp_dir().join(format!("0x-db-test-{}", uuid_for_test()));
    let url = format!("sqlite://{}/0x.db", dir.display());
    let db = Db::connect(&url).await.unwrap();
    db.migrate().await.unwrap();
    db
}

/// Deterministic unique dir names without pulling uuid into this test crate.
fn uuid_for_test() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let n = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    format!("{n}-{}", std::process::id())
}

fn product(slug: &str) -> NewProduct {
    NewProduct {
        id: format!("p-{slug}"),
        slug: slug.to_owned(),
        title: "Steel Core Kit".to_owned(),
        price_usdt: 10_000_000,
        r2_key: format!("kits/{slug}.zip"),
        created_at: 1_767_225_600,
    }
}

fn order(product_id: &str, expected: i64) -> NewOrder {
    NewOrder {
        id: format!("o-{product_id}-{}", expected % 1_000_000),
        product_id: product_id.to_owned(),
        email: Some("buyer@example.com".to_owned()),
        expected_amount: expected,
        deposit_address: "0xd1220a0cf47c7b9be7a2e6ba89f429762e7b9adb".to_owned(),
        session_token: "tok".repeat(16),
        created_at: 1_767_225_600,
        expires_at: 1_767_243_600,
    }
}

#[tokio::test]
async fn product_lifecycle_is_exact() {
    let db = fresh_db().await;
    db.insert_product(&product("steel-core")).await.unwrap();
    let found = db
        .find_product_by_slug("steel-core")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(found.price_usdt, 10_000_000);
    assert!(found.active);
    assert_eq!(found.r2_key, "kits/steel-core.zip");
    // slug uniqueness is a hard constraint — portable wording detection
    let dup = db.insert_product(&product("steel-core")).await;
    assert!(dup.is_err());
    assert!(dup.unwrap_err().is_unique_violation());
    assert!(db.find_product_by_slug("nope").await.unwrap().is_none());
}

#[tokio::test]
async fn settle_is_atomic_with_the_outbox() {
    let db = fresh_db().await;
    db.insert_product(&product("kit")).await.unwrap();
    let expected = 10_123_456; // unique floating-cent amount
    db.insert_order(&order("p-kit", expected)).await.unwrap();

    let found = db.find_order("o-p-kit-123456").await.unwrap().unwrap();
    assert_eq!(found.status, "PENDING");
    assert!(found.paid_amount.is_none());

    // settle — orders flip + outbox event in one BEGIN IMMEDIATE transaction
    let payload = json!({
        "order_id": found.id,
        "product_id": "p-kit",
        "email": "buyer@example.com",
        "r2_key": "kits/kit.zip",
        "amount_micro": expected
    });
    let flipped = db
        .settle_order(&found.id, expected, "0xdeadbeef", ORDER_SETTLED_EVENT, &payload, 1)
        .await
        .unwrap();
    assert!(flipped);
    let settled = db.find_order(&found.id).await.unwrap().unwrap();
    assert_eq!(settled.status, "SETTLED");
    assert_eq!(settled.paid_amount, Some(expected));

    // double settle is a no-op
    let again = db
        .settle_order(&found.id, expected, "0xdeadbeef", ORDER_SETTLED_EVENT, &payload, 2)
        .await
        .unwrap();
    assert!(!again);

    // exactly one unpublished event, then the OneRing pending→publish drain
    let pending = pending_outbox(&db, 16).await.unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].event_type, ORDER_SETTLED_EVENT);
    assert_eq!(pending[0].payload, payload.to_string());
    let marked = mark_outbox_published(&db, &[pending[0].id]).await.unwrap();
    assert_eq!(marked, 1);
    assert!(pending_outbox(&db, 16).await.unwrap().is_empty());
}

#[tokio::test]
async fn stale_pending_orders_expire() {
    let db = fresh_db().await;
    db.insert_product(&product("kit")).await.unwrap();
    let mut o = order("p-kit", 10_050_000);
    o.id = "o-stale".to_owned();
    o.expires_at = 100; // long past
    db.insert_order(&o).await.unwrap();
    let expired = db.expire_stale_orders(1_000).await.unwrap();
    assert_eq!(expired, 1);
    assert_eq!(
        db.find_order("o-stale").await.unwrap().unwrap().status,
        "EXPIRED"
    );
    assert_eq!(db.expire_stale_orders(2_000).await.unwrap(), 0);
}

/// The re-org revert — the Step-4 chaos recovery primitive: everything recorded
/// on the orphaned segment rolls back atomically, while pre-fork credits and
/// already-settled (delivered) sales stay booked.
#[tokio::test]
async fn reorg_revert_rolls_back_the_orphaned_segment_atomically() {
    let db = fresh_db().await;
    db.insert_product(&product("kit")).await.unwrap();
    for (id, expected) in [("o-orphan", 10_050_000), ("o-chunk", 10_050_000), ("o-done", 10_050_000)] {
        let mut o = order("p-kit", expected);
        o.id = id.to_owned();
        db.insert_order(&o).await.unwrap();
    }

    // Header chain 115..=120 (deterministic parent linkage).
    let bh = |n: i64| format!("0x{n:064x}");
    for n in 115..=120_i64 {
        assert_eq!(
            record_block_header(&db, n, &bh(n), &bh(n - 1), 1).await.unwrap(),
            HeaderVerdict::Recorded
        );
    }

    // The fork rewrote 118+: o1 detected on the orphan segment, o2 credited
    // partly on it, o3 detected AND settled on it (delivered — immutable).
    let tx1 = format!("0x{}", "a".repeat(64));
    let tx2 = format!("0x{}", "b".repeat(64));
    let tx0 = format!("0x{}", "c".repeat(64));
    assert_eq!(
        consume_and_detect(&db, &tx1, 0, "o-orphan", 10_050_000, 118, 1).await.unwrap(),
        ConsumeVerdict::Consumed
    );
    assert!(promote_order(&db, "o-orphan", 2).await.unwrap(), "→ CONFIRMING");
    assert_eq!(
        consume_and_accumulate(&db, &tx0, 1, "o-chunk", 500, 117, 1).await.unwrap(),
        ConsumeVerdict::Consumed,
        "pre-fork credit (block 117 < 118) — must survive"
    );
    assert_eq!(
        consume_and_accumulate(&db, &tx2, 3, "o-chunk", 300, 119, 1).await.unwrap(),
        ConsumeVerdict::Consumed,
        "orphan-segment credit (block 119) — must roll back"
    );
    assert_eq!(
        consume_and_detect(&db, &tx2, 5, "o-done", 10_050_000, 120, 2).await.unwrap(),
        ConsumeVerdict::Consumed
    );
    let payload = json!({
        "order_id": "o-done", "product_id": "p-kit", "email": "buyer@example.com",
        "r2_key": "kits/kit.zip", "amount_micro": 10_050_000, "tx_hash": tx2,
    });
    assert!(settle_in_flight(&db, "o-done", &payload, 3).await.unwrap());
    assert_eq!(db.find_order("o-done").await.unwrap().unwrap().status, "SETTLED");

    // The chaos knife falls at 118.
    let reverted = revert_orphaned_segment(&db, 118).await.unwrap();
    assert_eq!(reverted.headers, 3, "headers 118, 119, 120 forgotten");
    assert_eq!(reverted.pairs, 2, "o1's and o2's orphan pairs rolled back — o3's kept");
    assert_eq!(reverted.detections, 1, "only o1 rode the segment as a detection");

    // o1 — fully reverted to a clean unpaid order.
    let o1 = db.find_order("o-orphan").await.unwrap().unwrap();
    assert_eq!(o1.status, "PENDING");
    assert_eq!(o1.paid_amount, None);
    assert_eq!(o1.detected_block, None);
    assert!(o1.detected_at.is_none());
    // o2 — pre-fork credit kept, orphan credit subtracted.
    let o2 = db.find_order("o-chunk").await.unwrap().unwrap();
    assert_eq!(o2.status, "PENDING");
    assert_eq!(o2.paid_amount, Some(500), "500 pre-fork survives, 300 orphan rolls back");
    // o3 — a delivered sale is immutable history.
    let o3 = db.find_order("o-done").await.unwrap().unwrap();
    assert_eq!(o3.status, "SETTLED");
    assert_eq!(o3.paid_amount, Some(10_050_000));

    // Headers: below the fork they stand, above it they re-record cleanly.
    assert_eq!(
        record_block_header(&db, 117, &bh(117), &bh(116), 9_999).await.unwrap(),
        HeaderVerdict::Known
    );
    assert_eq!(
        record_block_header(&db, 118, &bh(118), &bh(117), 9_999).await.unwrap(),
        HeaderVerdict::Recorded,
        "purged — the fork re-records it"
    );
}
