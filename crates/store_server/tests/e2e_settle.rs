//! STEP-1 SEAL — the full simulated purchase lifecycle:
//! product → guest order → mock settlement → presigned R2 delivery.
//! Runs the real router in-process (`tower::ServiceExt::oneshot`) against a real
//! WAL SQLite file — no mocks below the HTTP boundary except the chain itself
//! (which is Step 2's problem; today it is `mock-settle`).

#![forbid(unsafe_code)]

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use serde_json::{json, Value};
use std::sync::Arc;
use store_db::pending_outbox;
use store_server::config::{Config, Env};
use store_server::routes::build_router;
use store_server::state::AppState;
use store_server::worker;
use store_storage::R2Config;
use tower::ServiceExt;

const ADMIN_KEY: &str = "e2e-admin-key-0123456789abcdef";
const DEPOSIT: &str = "0xd1220a0cf47c7b9be7a2e6ba89f429762e7b9adb";

async fn boot(env: Env) -> (Router, Arc<AppState>) {
    let dir = std::env::temp_dir().join(format!("0x-e2e-{}", uuid::Uuid::new_v4()));
    let cfg = Config {
        env,
        bind_addr: "127.0.0.1:0".to_owned(),
        database_url: format!("sqlite://{}/0x.db", dir.display()),
        admin_key: ADMIN_KEY.to_owned(),
        deposit_address: DEPOSIT.to_owned(),
        order_ttl_secs: 1_800,
        r2: R2Config {
            account_id: "e2eaccountid".to_owned(),
            bucket: "0x-e2e-bucket".to_owned(),
            access_key_id: "AKIDE2EACCESSKEY".to_owned(),
            secret_access_key: "e2e-secret-access-key-0123456789abcdef".to_owned(),
        },
        cors_origin: None,
    };
    let state = AppState::connect(cfg).await.unwrap();
    let app = build_router(state.clone());
    (app, state)
}

async fn call(
    app: &Router,
    method: &str,
    uri: &str,
    header: Option<(&str, &str)>,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some((k, v)) = header {
        builder = builder.header(k, v);
    }
    let req = builder
        .header("content-type", "application/json")
        .body(Body::from(body.map_or_default(|v| v.to_string())))
        .unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), 1_048_576)
        .await
        .unwrap();
    let parsed = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap_or(Value::Null)
    };
    (status, parsed)
}

// The lifecycle is one narrative: every stage consumes state produced by the
// previous one, so it deliberately exceeds the 100-line function heuristic.
#[allow(clippy::too_many_lines)]
#[tokio::test]
async fn full_purchase_lifecycle_seals() {
    let (app, state) = boot(Env::Dev).await;

    // ── health ──
    let (st, h) = call(&app, "GET", "/health", None, None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(h["ok"], json!(true));
    assert_eq!(h["env"], json!("dev"));

    // ── admin creates the product (10.00 USDT = 10_000_000 micro) ──
    let (st, prod) = call(
        &app,
        "POST",
        "/api/admin/products",
        Some(("x-0x-key", ADMIN_KEY)),
        Some(json!({
            "slug": "steel-core",
            "title": "Steel Core Kit",
            "price_usdt": "10.00",
            "r2_key": "kits/steel-core.zip"
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "admin create failed: {prod}");
    assert_eq!(prod["price_usdt"], json!(10_000_000));
    assert_eq!(prod["price_usdt_display"], json!("10"));
    let product_id = prod["id"].as_str().unwrap().to_owned();

    // duplicate slug → 409
    let (st, dup) = call(
        &app,
        "POST",
        "/api/admin/products",
        Some(("x-0x-key", ADMIN_KEY)),
        Some(json!({
            "slug": "steel-core",
            "title": "dup",
            "price_usdt": "1.00",
            "r2_key": "kits/dup.zip"
        })),
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT, "{dup}");
    assert_eq!(dup["error"], json!("SLUG_EXISTS"));

    // wrong admin key → 401; missing key → 401
    let (st, _) = call(
        &app,
        "POST",
        "/api/admin/products",
        Some(("x-0x-key", "wrong-key-wrong-key-1234")),
        Some(json!({"slug": "x", "title": "x", "price_usdt": "1.00", "r2_key": "k"})),
    )
    .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    let (st, _) = call(&app, "POST", "/api/admin/products", None, Some(json!({}))).await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);

    // invalid catalog inputs → 422
    let (st, bad) = call(
        &app,
        "POST",
        "/api/admin/products",
        Some(("x-0x-key", ADMIN_KEY)),
        Some(json!({"slug": "bad", "title": "x", "price_usdt": "10.1234567", "r2_key": "k"})),
    )
    .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{bad}");

    // ── guest checkout ──
    let (st, order) = call(
        &app,
        "POST",
        "/api/orders",
        None,
        Some(json!({"slug": "steel-core", "email": "buyer@example.com"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "order create failed: {order}");
    let expected = order["expected_amount"].as_i64().unwrap();
    // Layer-0 floating-cent spec: visible cents, +$0.01..=+$0.25 over the 10.00 price
    assert!(
        (10_010_000..=10_250_000).contains(&expected),
        "jitter escaped the cent window: {expected}"
    );
    assert_eq!(order["status"], json!("PENDING"));
    assert_eq!(order["deposit_address"], json!(DEPOSIT));
    assert_eq!(order["expected_amount_usdt"], json!(store_money::micro::format_micro(expected)));
    let order_id = order["order_id"].as_str().unwrap().to_owned();
    let session = order["session_token"].as_str().unwrap().to_owned();
    assert_eq!(session.len(), 64, "session token is 256-bit hex");

    // unknown slug → 404; invalid slug → 422; bad email → 422
    let (st, _) = call(&app, "POST", "/api/orders", None, Some(json!({"slug": "nope"}))).await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    let (st, _) = call(&app, "POST", "/api/orders", None, Some(json!({"slug": "BAD SLUG"}))).await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    let (st, _) = call(
        &app,
        "POST",
        "/api/orders",
        None,
        Some(json!({"slug": "steel-core", "email": "not-an-email"})),
    )
    .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);

    // ── status access control ──
    let (st, _) = call(
        &app,
        "GET",
        &format!("/api/orders/{order_id}?session={session}"),
        None,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let (st, pending) = call(
        &app,
        "GET",
        &format!("/api/orders/{order_id}"),
        None,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED, "missing session");
    assert_eq!(pending["error"], json!("SESSION_REQUIRED"));
    let (st, _) = call(
        &app,
        "GET",
        &format!("/api/orders/{order_id}?session={}", "0".repeat(64)),
        None,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND, "wrong session must not leak existence");
    let (st, _) = call(&app, "GET", "/api/orders/does-not-exist?session=x", None, None).await;
    assert_eq!(st, StatusCode::NOT_FOUND);

    // ── spec 9B: underpayment beyond the five-cent tolerance is rejected ──
    let (st, under) = call(
        &app,
        "POST",
        "/api/dev/mock-settle",
        None,
        Some(json!({"order_id": order_id, "paid_amount": expected - 50_001})),
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT, "{under}");
    assert_eq!(under["error"], json!("UNDERPAID"));
    // …and the tolerance edge itself settles (paid ≥ expected − 50_000)
    let (st, edge) = call(
        &app,
        "POST",
        "/api/dev/mock-settle",
        None,
        Some(json!({"order_id": order_id, "paid_amount": expected - 50_000})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "spec-9B tolerance edge must settle: {edge}");
    assert_eq!(edge["status"], json!("SETTLED"));
    assert_eq!(edge["paid_amount"], json!(expected - 50_000));
    assert!(edge["tx_hash"].as_str().unwrap().starts_with("0x"));
    assert_eq!(edge["tx_hash"].as_str().unwrap().len(), 66);

    // ── settled order returns the 5-minute presigned R2 URL ──
    let (st, settled) = call(
        &app,
        "GET",
        &format!("/api/orders/{order_id}?session={session}"),
        None,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let url = settled["download_url"].as_str().unwrap();
    assert!(url.starts_with(
        "https://e2eaccountid.r2.cloudflarestorage.com/0x-e2e-bucket/kits/steel-core.zip?"
    ));
    assert!(url.contains("X-Amz-Algorithm=AWS4-HMAC-SHA256"));
    assert!(url.contains("X-Amz-Date="));
    assert!(url.contains("X-Amz-SignedHeaders=host"));
    assert!(url.contains("X-Amz-Expires=300"), "hard 300 s cap: {url}");
    assert_eq!(url.matches("X-Amz-Signature=").count(), 1);
    assert_eq!(
        url.rsplit("X-Amz-Signature=").next().unwrap().len(),
        64,
        "signature is 64 hex chars"
    );

    // presigning is stateless and second-resolution deterministic: two GETs in
    // the same second yield byte-identical URLs; each URL still lives ≤ 300 s
    // from its own X-Amz-Date (verified structurally, never stored server-side).
    let (st, again) = call(
        &app,
        "GET",
        &format!("/api/orders/{order_id}?session={session}"),
        None,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let url2 = again["download_url"].as_str().unwrap();
    assert_eq!(url2.split('?').next().unwrap(), url.split('?').next().unwrap());
    assert!(url2.contains("X-Amz-Expires=300"));

    // ── second order: overpayment is a tip (accepted) ──
    let (st, checkout) = call(
        &app,
        "POST",
        "/api/orders",
        None,
        Some(json!({"slug": "steel-core"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "email is optional: {checkout}");
    assert!(checkout["email"].is_null() || checkout.get("email").is_none());
    let checkout_id = checkout["order_id"].as_str().unwrap().to_owned();
    let checkout_session = checkout["session_token"].as_str().unwrap().to_owned();
    let checkout_expected = checkout["expected_amount"].as_i64().unwrap();
    let (st, tip) = call(
        &app,
        "POST",
        "/api/dev/mock-settle",
        None,
        Some(json!({"order_id": checkout_id, "paid_amount": checkout_expected + 1})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "overpayment is a tip: {tip}");
    assert_eq!(tip["status"], json!("SETTLED"));
    let (st, got2) = call(
        &app,
        "GET",
        &format!("/api/orders/{checkout_id}?session={checkout_session}"),
        None,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(got2["status"], json!("SETTLED"));
    assert!(got2["download_url"].is_string());

    // double settle → 409
    let (st, _) = call(
        &app,
        "POST",
        "/api/dev/mock-settle",
        None,
        Some(json!({"order_id": checkout_id})),
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT, "already settled");

    // ── the outbox saw both settlements; the worker drains it completely ──
    let pending_before = pending_outbox(&state.db, 16).await.unwrap().len();
    assert!(pending_before >= 2, "two settled orders → two outbox events");
    worker::run_tick(&state).await;
    let pending_after = pending_outbox(&state.db, 16).await.unwrap().len();
    assert_eq!(pending_after, 0, "worker must drain the whole batch");
    let _ = product_id;
}

#[tokio::test]
async fn dev_endpoints_and_routes_are_absent_in_prod() {
    let (app, _state) = boot(Env::Prod).await;
    let (st, _) = call(
        &app,
        "POST",
        "/api/dev/mock-settle",
        None,
        Some(json!({"order_id": "anything"})),
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND, "prod router must not carry dev routes");
    let (st, h) = call(&app, "GET", "/health", None, None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(h["env"], json!("prod"));
}

#[tokio::test]
async fn expired_pending_orders_sweep_to_expired() {
    let (app, state) = boot(Env::Dev).await;
    let (st, prod) = call(
        &app,
        "POST",
        "/api/admin/products",
        Some(("x-0x-key", ADMIN_KEY)),
        Some(json!({
            "slug": "short-ttl",
            "title": "x",
            "price_usdt": "5.00",
            "r2_key": "kits/short.zip"
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{prod}");

    // force an order into the past directly through the kernel
    let product = state.db.find_product_by_slug("short-ttl").await.unwrap().unwrap();
    state
        .db
        .insert_order(&store_db::NewOrder {
            id: "stale-order".to_owned(),
            product_id: product.id.clone(),
            email: None,
            expected_amount: 5_012_345,
            deposit_address: DEPOSIT.to_owned(),
            session_token: "t".repeat(32),
            created_at: 0,
            expires_at: 1, // long expired
        })
        .await
        .unwrap();

    // the worker sweep must expire it before any settlement could happen
    worker::run_tick(&state).await;
    let o = state.db.find_order("stale-order").await.unwrap().unwrap();
    assert_eq!(o.status, "EXPIRED");
}
