//! STEP-3 SURFACE SEAL — the hardened HTTP surface:
//! embedded web assets (MIME contract), whitelist static serving, security
//! headers on every response, admin read APIs (auth gates + projections),
//! scanner telemetry (health verdicts), and the pinned EIP-681 payment facts.
//! Real router in-process (`tower::ServiceExt::oneshot`) over a real WAL SQLite.

#![forbid(unsafe_code)]

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use serde_json::{json, Value};
use std::sync::Arc;
use store_db::set_scanner_state;
use store_server::config::{Config, Env};
use store_server::routes::build_router;
use store_server::state::AppState;
use store_storage::R2Config;
use tower::ServiceExt;
use util_for_tests::unix_now;

mod util_for_tests {
    /// Unix seconds — a test-local clock (mirrors `util::unix_now`).
    pub fn unix_now() -> i64 {
        i64::try_from(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock after epoch")
                .as_secs(),
        )
        .expect("unix seconds fit i64")
    }
}

const ADMIN_KEY: &str = "step3-admin-key-0123456789abcdef";
const DEPOSIT: &str = "0xd1220a0cf47c7b9be7a2e6ba89f429762e7b9adb";
const CHAIN: i64 = 8453;
const CSP: &str = "default-src 'self'; script-src 'self'; style-src 'self'; \
                   img-src 'self' data:; connect-src 'self'";

async fn boot(env: Env) -> (Router, Arc<AppState>) {
    let dir = std::env::temp_dir().join(format!("0x-step3-{}", uuid::Uuid::new_v4()));
    let cfg = Config {
        env,
        bind_addr: "127.0.0.1:0".to_owned(),
        database_url: format!("sqlite://{}/0x.db", dir.display()),
        admin_key: ADMIN_KEY.to_owned(),
        deposit_address: DEPOSIT.to_owned(),
        r2: R2Config {
            account_id: "e2eaccountid".to_owned(),
            bucket: "0x-e2e-bucket".to_owned(),
            access_key_id: "AKIDE2EACCESSKEY".to_owned(),
            secret_access_key: "e2e-secret-access-key-0123456789abcdef".to_owned(),
        },
    };
    let state = AppState::connect(cfg).await.unwrap();
    let app = build_router(state.clone());
    (app, state)
}

/// Raw caller — returns status, headers and the full body text (assets are
/// HTML/CSS/JS, not JSON).
async fn call_raw(
    app: &Router,
    method: &str,
    uri: &str,
    header: Option<(&str, &str)>,
    body: Option<Value>,
) -> (StatusCode, Vec<(String, String)>, String) {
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
    let headers: Vec<(String, String)> = res
        .headers()
        .iter()
        .map(|(k, v)| (k.as_str().to_owned(), v.to_str().unwrap_or("").to_owned()))
        .collect();
    let bytes = axum::body::to_bytes(res.into_body(), 4_194_304).await.unwrap();
    (status, headers, String::from_utf8_lossy(&bytes).into_owned())
}

fn hdr<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

async fn call(
    app: &Router,
    method: &str,
    uri: &str,
    header: Option<(&str, &str)>,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let (status, _, text) = call_raw(app, method, uri, header, body).await;
    let parsed = if text.is_empty() {
        Value::Null
    } else {
        serde_json::from_str(&text).unwrap_or(Value::Null)
    };
    (status, parsed)
}

async fn make_product(app: &Router, slug: &str, price: &str) -> Value {
    let (st, p) = call(
        app,
        "POST",
        "/api/admin/products",
        Some(("x-0x-key", ADMIN_KEY)),
        Some(json!({"slug": slug, "title": format!("{slug} title"), "price_usdt": price, "r2_key": format!("kits/{slug}.zip")})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "product fixture failed: {p}");
    p
}

// ── embedded assets ─────────────────────────────────────────────────────────

#[tokio::test]
async fn root_serves_embedded_storefront() {
    let (app, _s) = boot(Env::Dev).await;
    let (st, headers, body) = call_raw(&app, "GET", "/", None, None).await;
    assert_eq!(st, StatusCode::OK);
    let mime = hdr(&headers, "content-type").unwrap_or("");
    assert!(mime.starts_with("text/html"), "storefront mime: {mime}");
    assert!(body.contains("sovereign store"), "brand missing");
    assert!(body.contains("/static/app.js"), "script tag missing");
    assert!(body.contains("/static/qr.js"), "qr engine missing");
    assert!(body.contains("/static/styles.css"), "stylesheet missing");
}

#[tokio::test]
async fn admin_route_serves_embedded_deck() {
    let (app, _s) = boot(Env::Dev).await;
    let (st, headers, body) = call_raw(&app, "GET", "/admin", None, None).await;
    assert_eq!(st, StatusCode::OK);
    assert!(hdr(&headers, "content-type").unwrap_or("").starts_with("text/html"));
    assert!(body.contains("founder flight deck"), "deck brand missing");
    assert!(body.contains("/static/admin.js"), "deck logic missing");
    assert!(body.contains("X-0X-Key") || body.contains("key gate"), "key gate missing");
}

#[tokio::test]
async fn static_assets_meet_the_mime_contract() {
    let (app, _s) = boot(Env::Dev).await;
    for (file, mime_prefix, marker) in [
        ("/static/app.js", "text/javascript", "expires_at"),
        ("/static/qr.js", "text/javascript", "QrPay"),
        ("/static/admin.js", "text/javascript", "x-0x-key"),
        ("/static/styles.css", "text/css", "--accent"),
    ] {
        let (st, headers, body) = call_raw(&app, "GET", file, None, None).await;
        assert_eq!(st, StatusCode::OK, "{file}");
        let got = hdr(&headers, "content-type").unwrap_or("");
        assert!(got.starts_with(mime_prefix), "{file} mime: {got}");
        assert!(body.contains(marker), "{file} marker {marker:?} missing");
        assert_ne!(body, "");
    }
}

#[tokio::test]
async fn static_whitelist_fails_closed() {
    let (app, _s) = boot(Env::Dev).await;
    for uri in ["/static/nope.js", "/static/../Cargo.toml", "/static/Cargo.toml", "/static/"] {
        let (st, _, _) = call_raw(&app, "GET", uri, None, None).await;
        assert_eq!(st, StatusCode::NOT_FOUND, "{uri} must not be served");
    }
}

// ── hardening middleware ────────────────────────────────────────────────────

#[tokio::test]
async fn security_headers_harden_every_response() {
    let (app, _s) = boot(Env::Dev).await;
    // HTML surface, JSON surface, and an error response — all three walled.
    for uri in ["/", "/health", "/api/admin/stats"] {
        let (st, headers, _) = call_raw(&app, "GET", uri, None, None).await;
        assert_eq!(hdr(&headers, "content-security-policy"), Some(CSP), "CSP on {uri}");
        assert_eq!(hdr(&headers, "x-frame-options"), Some("DENY"), "framing on {uri}");
        assert_eq!(hdr(&headers, "x-content-type-options"), Some("nosniff"), "sniffing on {uri}");
        assert_eq!(hdr(&headers, "referrer-policy"), Some("no-referrer"), "referrer on {uri}");
        let _ = st; // 200 or 401 — the wall applies regardless of the verdict
    }
}

// ── admin auth gates ────────────────────────────────────────────────────────

#[tokio::test]
async fn admin_read_apis_reject_missing_and_wrong_keys() {
    let (app, _s) = boot(Env::Dev).await;
    for uri in ["/api/admin/products", "/api/admin/orders", "/api/admin/stats"] {
        let (st, body) = call(&app, "GET", uri, None, None).await;
        assert_eq!(st, StatusCode::UNAUTHORIZED, "{uri} without key");
        assert_eq!(body["error"], json!("ADMIN_KEY_REQUIRED"), "{uri}");
        let (st, body) = call(&app, "GET", uri, Some(("x-0x-key", "wrong-key-wrong-key-1")), None).await;
        assert_eq!(st, StatusCode::UNAUTHORIZED, "{uri} wrong key");
        assert_eq!(body["error"], json!("ADMIN_KEY_INVALID"), "{uri}");
    }
}

// ── public catalog projection ───────────────────────────────────────────────

#[tokio::test]
async fn public_catalog_never_leaks_internal_fields() {
    let (app, _s) = boot(Env::Dev).await;
    make_product(&app, "steel-core", "10.00").await;
    let (st, rows) = call(&app, "GET", "/api/products", None, None).await;
    assert_eq!(st, StatusCode::OK);
    let rows = rows.as_array().expect("array");
    assert_eq!(rows.len(), 1);
    let mut keys: Vec<String> = rows[0].as_object().unwrap().keys().cloned().collect();
    keys.sort();
    // the exact field SET — nothing internal may ride along
    assert_eq!(keys, vec!["price_usdt", "price_usdt_display", "slug", "title"]);
    let text = serde_json::to_string(&rows).unwrap();
    assert!(!text.contains("r2_key"), "R2 keys must never be public");
    assert!(!text.contains("session_token"), "capabilities must never be public");
}

// ── admin projections ───────────────────────────────────────────────────────

#[tokio::test]
async fn admin_products_list_roundtrips() {
    let (app, _s) = boot(Env::Dev).await;
    make_product(&app, "alpha", "5.00").await;
    make_product(&app, "beta", "12.50").await;
    let (st, rows) = call(
        &app,
        "GET",
        "/api/admin/products",
        Some(("x-0x-key", ADMIN_KEY)),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let rows = rows.as_array().unwrap();
    assert_eq!(rows.len(), 2, "both products listed");
    assert!(rows[0]["r2_key"].as_str().unwrap().starts_with("kits/"));
    assert!(rows[0]["price_usdt_display"].is_string());
}

#[tokio::test]
async fn admin_order_stream_projects_without_capabilities() {
    let (app, _s) = boot(Env::Dev).await;
    make_product(&app, "stream-me", "7.00").await;
    for _ in 0..2 {
        let (st, _) = call(&app, "POST", "/api/orders", None, Some(json!({"slug": "stream-me"}))).await;
        assert_eq!(st, StatusCode::OK);
    }
    let (st, rows) = call(
        &app,
        "GET",
        "/api/admin/orders",
        Some(("x-0x-key", ADMIN_KEY)),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let rows = rows.as_array().unwrap();
    assert_eq!(rows.len(), 2);
    let row = &rows[0];
    for field in ["id", "product_id", "status", "expected_amount", "created_at", "expires_at"] {
        assert!(row.get(field).is_some(), "field {field} missing from projection");
    }
    let text = serde_json::to_string(rows).unwrap();
    assert!(!text.contains("session_token"), "capability tokens must never reach the deck");
}

// ── stats + scanner telemetry ───────────────────────────────────────────────

#[tokio::test]
async fn stats_reflect_settlement_and_active_stages() {
    let (app, _state) = boot(Env::Dev).await;
    make_product(&app, "revenue", "10.00").await;
    let (st, order) = call(&app, "POST", "/api/orders", None, Some(json!({"slug": "revenue"}))).await;
    assert_eq!(st, StatusCode::OK);
    let order_id = order["order_id"].as_str().unwrap().to_owned();
    let (st, settled) = call(
        &app,
        "POST",
        "/api/dev/mock-settle",
        None,
        Some(json!({"order_id": order_id})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{settled}");
    let paid = settled["paid_amount"].as_i64().unwrap();

    let (st, stats) = call(
        &app,
        "GET",
        "/api/admin/stats",
        Some(("x-0x-key", ADMIN_KEY)),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(stats["settled_volume_micro"], json!(paid));
    assert_eq!(stats["settled_volume_usdt"], json!(store_money::micro::format_micro(paid)));
    assert_eq!(stats["settled_orders"], json!(1));
    assert_eq!(stats["pending_orders"], json!(0));
    assert_eq!(stats["in_flight_orders"], json!(0));
    assert_eq!(stats["active_products"], json!(1));
    assert_eq!(stats["scanner"]["health"], json!("NEVER"), "no worker heartbeat yet");
}

#[tokio::test]
async fn scanner_telemetry_reports_cursor_tip_lag_and_health() {
    let (app, state) = boot(Env::Dev).await;
    let now = unix_now();
    set_scanner_state(&state.db, CHAIN, 1_000, 1_005, now).await.unwrap();
    let (st, snap) = call(
        &app,
        "GET",
        "/api/admin/stats",
        Some(("x-0x-key", ADMIN_KEY)),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(snap["scanner"]["chain_id"], json!(CHAIN));
    assert_eq!(snap["scanner"]["cursor"], json!(1_000));
    assert_eq!(snap["scanner"]["tip_block"], json!(1_005));
    assert_eq!(snap["scanner"]["lag_blocks"], json!(5));
    assert_eq!(snap["scanner"]["health"], json!("OK"), "fresh heartbeat");
}

#[tokio::test]
async fn stale_heartbeat_flips_health_to_stale() {
    let (app, state) = boot(Env::Dev).await;
    let now = unix_now();
    set_scanner_state(&state.db, CHAIN, 500, 500, now - 3_600).await.unwrap();
    let (st, snap) = call(
        &app,
        "GET",
        "/api/admin/stats",
        Some(("x-0x-key", ADMIN_KEY)),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(snap["scanner"]["health"], json!("STALE"), "heartbeat 1 h old");
    assert!(snap["scanner"]["age_secs"].as_i64().unwrap() >= 3_600);
}

// ── prod parity + pinned payment facts ──────────────────────────────────────

#[tokio::test]
async fn prod_keeps_the_surface_and_drops_dev_routes() {
    let (app, _s) = boot(Env::Prod).await;
    let (st, _, body) = call_raw(&app, "GET", "/", None, None).await;
    assert_eq!(st, StatusCode::OK, "storefront serves in prod");
    assert!(body.contains("sovereign store"));
    let (st, _) = call(&app, "GET", "/api/admin/stats", None, None).await;
    assert_eq!(st, StatusCode::UNAUTHORIZED, "admin stats gated in prod");
    let (st, _) = call(
        &app,
        "POST",
        "/api/dev/mock-settle",
        None,
        Some(json!({"order_id": "x"})),
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND, "dev routes never exist in prod");
}

#[tokio::test]
async fn payment_qr_surface_pins_the_canonical_base_usdt() {
    // The EIP-681 payload MUST reference the USDT contract the engine watches
    // (Step-2 pinned fact), not any other token — otherwise wallets prompt a
    // transfer the scanner can never see.
    let (app, _s) = boot(Env::Dev).await;
    let (st, _, body) = call_raw(&app, "GET", "/static/app.js", None, None).await;
    assert_eq!(st, StatusCode::OK);
    assert!(body.contains("0xfde4C96c8593536E31F229EA8f37b2ADa2699bb2"), "pinned USDT contract missing");
    assert!(body.contains("8453"), "chain id missing");
    assert!(body.contains("uint256="), "EIP-681 amount parameter missing");
    assert!(body.contains("expires_at"), "countdown must derive from the server field");
}

#[tokio::test]
async fn order_status_contract_serves_everything_the_ui_needs() {
    let (app, _s) = boot(Env::Dev).await;
    make_product(&app, "ui-contract", "3.00").await;
    let (st, order) = call(&app, "POST", "/api/orders", None, Some(json!({"slug": "ui-contract"}))).await;
    assert_eq!(st, StatusCode::OK);
    let id = order["order_id"].as_str().unwrap().to_owned();
    let session = order["session_token"].as_str().unwrap().to_owned();
    let (st, view) = call(
        &app,
        "GET",
        &format!("/api/orders/{id}?session={session}"),
        None,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    for field in ["order_id", "status", "expected_amount", "expected_amount_usdt",
                  "deposit_address", "created_at", "expires_at"] {
        assert!(view.get(field).is_some(), "UI field {field} missing");
    }
    assert_eq!(view["status"], json!("PENDING"));
    assert!(view["download_url"].is_null(), "no delivery before settlement");
}
