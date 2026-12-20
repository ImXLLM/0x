//! The Axum 0.8 router — the complete Step-3 HTTP surface.
//!
//! | Route                        | Auth                    | Effect                                        |
//! |------------------------------|-------------------------|-----------------------------------------------|
//! | `GET  /`                     | none                    | embedded guest storefront (`index.html`)      |
//! | `GET  /admin`                | none                    | embedded Founder Flight Deck (`admin.html`)   |
//! | `GET  /static/{file}`        | none (whitelist)        | embedded JS/CSS assets, strict MIME           |
//! | `GET  /health`               | none                    | liveness + env                                |
//! | `GET  /api/products`         | none                    | active catalog (no `r2_key` — never leaks)    |
//! | `POST /api/orders`           | none (guest checkout)   | order UUID + session token + floating-cent amount + deposit address |
//! | `GET  /api/orders/{id}`      | session token           | status; when settled a ≤5-min presigned R2 URL |
//! | `GET  /api/admin/products`   | `X-0X-Key` (constant-time) | full catalog incl. R2 keys                 |
//! | `POST /api/admin/products`   | `X-0X-Key` (constant-time) | catalog creation                           |
//! | `GET  /api/admin/orders`     | `X-0X-Key`              | last 50 orders (no capability tokens)         |
//! | `GET  /api/admin/stats`      | `X-0X-Key`              | revenue, order stages, scanner telemetry      |
//! | `GET  /api/admin/treasury`   | `X-0X-Key`              | read-only on-chain USDT balance (Zero Hot-Key)|
//! | `POST /api/dev/mock-settle`  | dev env only            | simulate on-chain confirmation, flip to `SETTLED`, trigger delivery |
//!
//! Every response passes the hardening middleware: strict CSP, `X-Frame-Options:
//! DENY`, `X-Content-Type-Options: nosniff`, `Referrer-Policy: no-referrer`.

use axum::extract::{Path, Query, State};
use axum::body::Bytes;
use axum::http::{HeaderMap, StatusCode};
use axum::middleware::{self, Next};
use axum::response::Response;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::sync::{Arc, OnceLock};
use store_db::{NewOrder, NewProduct, ORDER_SETTLED_EVENT};
use store_money::micro::{
    apply_payment_jitter, format_micro, is_settlement_accepted, jitter_from_u32, parse_usdt,
    UNDERPAYMENT_TOLERANCE_MICROS,
};
use store_money::evm;
use store_storage::MAX_PRESIGN_EXPIRY_SECS;

use crate::assets;
use crate::config::{Env, ORDER_TTL_SECS};
use crate::error::ApiError;
use crate::state::AppState;
use crate::util;

/// Build the Step-3 router. In `prod` the mock-settlement route is never
/// registered — fail-closed by construction, not by a runtime check alone.
pub fn build_router(state: Arc<AppState>) -> Router {
    let mut app = Router::new()
        .route("/", get(serve_index))
        .route("/admin", get(serve_admin))
        .route("/static/{*file}", get(serve_static))
        .route("/health", get(health))
        .route("/api/products", get(public_products))
        .route("/api/orders", post(create_order))
        .route("/api/orders/{id}", get(get_order))
        .route("/api/admin/products", get(admin_list_products).post(admin_create_product))
        .route("/api/admin/orders", get(admin_list_orders))
        .route("/api/admin/stats", get(admin_stats))
        .route("/api/admin/treasury", get(admin_treasury));
    if state.cfg.env == Env::Dev {
        app = app.route("/api/dev/mock-settle", post(mock_settle));
    }
    app = app.layer(middleware::from_fn(security_headers_middleware));
    app = app.layer(middleware::from_fn_with_state(
        state.clone(),
        cors_middleware,
    ));
    app.with_state(state)
}

/// The hardening wall — every response this process emits (HTML, JS, JSON,
/// errors) carries the full set. No inline script, no inline style, no
/// framing, no MIME sniffing, no referrer leakage.
async fn security_headers_middleware(req: axum::extract::Request, next: Next) -> Response {
    let mut resp = next.run(req).await;
    let h = resp.headers_mut();
    h.insert("content-security-policy",
        axum::http::HeaderValue::from_static(
            "default-src 'self'; script-src 'self'; style-src 'self'; \
             img-src 'self' data:; connect-src 'self'",
        ));
    h.insert("x-frame-options", axum::http::HeaderValue::from_static("DENY"));
    h.insert("x-content-type-options", axum::http::HeaderValue::from_static("nosniff"));
    h.insert("referrer-policy", axum::http::HeaderValue::from_static("no-referrer"));
    resp
}

// ── embedded web surface ────────────────────────────────────────────────────

const MIME_HTML: &str = "text/html; charset=utf-8";
const MIME_JS: &str = "text/javascript; charset=utf-8";
const MIME_CSS: &str = "text/css; charset=utf-8";

fn asset_response(bytes: &'static [u8], mime: &str) -> Response {
    axum::http::Response::builder()
        .header("content-type", mime)
        .header("cache-control", "no-cache")
        .body(axum::body::Body::from(bytes))
        .expect("static asset response always builds")
}

async fn serve_index() -> Response {
    asset_response(assets::INDEX_HTML, MIME_HTML)
}

async fn serve_admin() -> Response {
    asset_response(assets::ADMIN_HTML, MIME_HTML)
}

/// Whitelist-only static serving — an unknown (or traversal-shaped) name is a
/// 404 before the filesystem would ever have been consulted. There is no
/// filesystem: the bytes live in the binary.
async fn serve_static(Path(file): Path<String>) -> Result<Response, ApiError> {
    match file.as_str() {
        "app.js" => Ok(asset_response(assets::APP_JS, MIME_JS)),
        "qr.js" => Ok(asset_response(assets::QR_JS, MIME_JS)),
        "admin.js" => Ok(asset_response(assets::ADMIN_JS, MIME_JS)),
        "styles.css" => Ok(asset_response(assets::STYLES_CSS, MIME_CSS)),
        _ => Err(ApiError::new(
            StatusCode::NOT_FOUND,
            "ASSET_NOT_FOUND",
            "no such embedded asset",
        )),
    }
}

/// The dev-mode CORS origin — `None` in prod (same-origin by deployment).
fn dev_cors_origin(env: Env) -> Option<&'static str> {
    (env == Env::Dev).then_some(crate::config::DEV_CORS_ORIGIN)
}

// ── public catalog ──────────────────────────────────────────────────────────

/// Public product shape — deliberately excludes `r2_key`, `id`, and every
/// internal field: the storefront learns what it may sell, nothing else.
#[derive(Debug, Serialize)]
pub struct PublicProductResponse {
    /// Slug (the only key a guest needs).
    pub slug: String,
    /// Display title.
    pub title: String,
    /// Price in micro-USDT.
    pub price_usdt: i64,
    /// Canonical decimal display.
    pub price_usdt_display: String,
}

async fn public_products(State(state): State<Arc<AppState>>) -> Result<Json<Vec<PublicProductResponse>>, ApiError> {
    let rows = state.db.list_products().await?;
    Ok(Json(rows
        .into_iter()
        .map(|p| PublicProductResponse {
            slug: p.slug,
            title: p.title,
            price_usdt: p.price_usdt,
            price_usdt_display: format_micro(p.price_usdt),
        })
        .collect()))
}

// ── health ──────────────────────────────────────────────────────────────────

async fn health(State(state): State<Arc<AppState>>) -> Json<serde_json::Value> {
    Json(json!({
        "ok": true,
        "service": "0x-api",
        "env": state.cfg.env.as_str(),
    }))
}

// ── guest checkout ──────────────────────────────────────────────────────────

/// `POST /api/orders` request.
#[derive(Debug, Deserialize)]
pub struct CreateOrderRequest {
    /// Product slug.
    pub slug: String,
    /// Optional guest email for delivery.
    pub email: Option<String>,
}

/// `POST /api/orders` response — everything a guest needs to pay.
#[derive(Debug, Serialize)]
pub struct CreateOrderResponse {
    /// Order UUID.
    pub order_id: String,
    /// Always `PENDING` at creation.
    pub status: &'static str,
    /// The unique floating-cent amount (micro-USDT) to send.
    pub expected_amount: i64,
    /// Same amount as a canonical decimal string (`"10.034521"`).
    pub expected_amount_usdt: String,
    /// The store's USDT deposit address.
    pub deposit_address: String,
    /// Payment window deadline (Unix seconds).
    pub expires_at: i64,
    /// Capability token for status/download access — store it client-side.
    pub session_token: String,
}

async fn create_order(
    State(state): State<Arc<AppState>>,
    Json(req): Json<CreateOrderRequest>,
) -> Result<Json<CreateOrderResponse>, ApiError> {
    let slug = req.slug.trim().to_owned();
    if !util::is_valid_slug(&slug) {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "INVALID_SLUG",
            "slug must match ^[a-z0-9][a-z0-9-]{0,62}[a-z0-9]$",
        ));
    }
    let email = req
        .email
        .as_ref()
        .map(|e| e.trim().to_owned())
        .filter(|e| !e.is_empty());
    if let Some(e) = &email {
        if !util::is_plausible_email(e) {
            return Err(ApiError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "INVALID_EMAIL",
                "email does not look deliverable",
            ));
        }
    }
    let product = state
        .db
        .find_product_by_slug(&slug)
        .await?
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::NOT_FOUND,
                "PRODUCT_NOT_FOUND",
                format!("no active product with slug {slug:?}"),
            )
        })?;

    let now = util::unix_now();
    let jitter = jitter_from_u32(draw_random_u32().map_err(|e| {
        ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "RNG_FAILURE",
            format!("entropy source unavailable: {e}"),
        )
    })?);
    let expected = apply_payment_jitter(product.price_usdt, jitter)?;
    let order_id = uuid::Uuid::new_v4().to_string();
    let session_token = draw_session_token().map_err(|e| {
        ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "RNG_FAILURE",
            format!("entropy source unavailable: {e}"),
        )
    })?;
    let expires_at = now.saturating_add(ORDER_TTL_SECS);

    state
        .db
        .insert_order(&NewOrder {
            id: order_id.clone(),
            product_id: product.id.clone(),
            email: email.clone(),
            expected_amount: expected,
            deposit_address: state.cfg.deposit_address.clone(),
            session_token: session_token.clone(),
            created_at: now,
            expires_at,
        })
        .await?;

    Ok(Json(CreateOrderResponse {
        order_id,
        status: "PENDING",
        expected_amount: expected,
        expected_amount_usdt: format_micro(expected),
        deposit_address: state.cfg.deposit_address.clone(),
        expires_at,
        session_token,
    }))
}

/// `GET /api/orders/{id}` response.
#[derive(Debug, Serialize)]
pub struct OrderStatusResponse {
    /// Order UUID.
    pub order_id: String,
    /// `PENDING` | `DETECTED` | `CONFIRMING` | `SETTLED` | `DISPATCHED` | `EXPIRED`.
    pub status: String,
    /// Expected floating-cent amount (micro-USDT).
    pub expected_amount: i64,
    /// Canonical decimal display.
    pub expected_amount_usdt: String,
    /// Paid amount once settled (micro-USDT).
    pub paid_amount: Option<i64>,
    /// Deposit address for payment.
    pub deposit_address: String,
    /// Created (Unix seconds).
    pub created_at: i64,
    /// Payment window deadline (Unix seconds).
    pub expires_at: i64,
    /// On-chain tx hash once settled.
    pub tx_hash: Option<String>,
    /// Present **only** when `SETTLED` — a presigned R2 GET, ≤ 300 s lifetime.
    pub download_url: Option<String>,
}

/// `GET /api/orders/{id}` query parameters.
#[derive(Debug, Deserialize)]
pub struct OrderSessionQuery {
    /// Session token (also accepted as the `X-Session-Token` header).
    pub session: Option<String>,
}

async fn get_order(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Query(q): Query<OrderSessionQuery>,
    headers: HeaderMap,
) -> Result<Json<OrderStatusResponse>, ApiError> {
    let session = q
        .session
        .or_else(|| {
            headers
                .get("x-session-token")
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned)
        })
        .unwrap_or_default();
    if session.is_empty() {
        return Err(ApiError::new(
            StatusCode::UNAUTHORIZED,
            "SESSION_REQUIRED",
            "pass ?session=… or the X-Session-Token header",
        ));
    }
    let order = state.db.find_order(id.trim()).await?.ok_or_else(|| {
        ApiError::new(StatusCode::NOT_FOUND, "ORDER_NOT_FOUND", "no such order")
    })?;
    // Uniform 404 for token mismatches — order existence never leaks.
    if !util::ct_eq(&session, &order.session_token) {
        return Err(ApiError::new(StatusCode::NOT_FOUND, "ORDER_NOT_FOUND", "no such order"));
    }
    let download_url = if matches!(order.status.as_str(), "SETTLED" | "DISPATCHED") {
        let product = state
            .db
            .find_product_by_id(&order.product_id)
            .await?
            .ok_or_else(|| {
                ApiError::new(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "PRODUCT_GONE",
                    "product behind a settled order disappeared",
                )
            })?;
        Some(state.presigner.presign_get(
            &product.r2_key,
            MAX_PRESIGN_EXPIRY_SECS,
            util::unix_now(),
        )?)
    } else {
        None
    };
    Ok(Json(OrderStatusResponse {
        order_id: order.id,
        status: order.status,
        expected_amount: order.expected_amount,
        expected_amount_usdt: format_micro(order.expected_amount),
        paid_amount: order.paid_amount,
        deposit_address: order.deposit_address,
        created_at: order.created_at,
        expires_at: order.expires_at,
        tx_hash: order.tx_hash,
        download_url,
    }))
}

// ── admin surface (Founder Flight Deck) ────────────────────────────────────

/// Constant-time `X-0X-Key` gate. Auth ALWAYS precedes body validation —
/// unauthenticated callers never receive field-level feedback.
fn require_admin(state: &AppState, headers: &HeaderMap) -> Result<(), ApiError> {
    let presented = headers
        .get("x-0x-key")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    if presented.is_empty() {
        return Err(ApiError::new(
            StatusCode::UNAUTHORIZED,
            "ADMIN_KEY_REQUIRED",
            "set the X-0X-Key header",
        ));
    }
    if !util::ct_eq(presented, &state.cfg.admin_key) {
        return Err(ApiError::new(
            StatusCode::UNAUTHORIZED,
            "ADMIN_KEY_INVALID",
            "invalid X-0X-Key",
        ));
    }
    Ok(())
}

async fn admin_list_products(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Json<Vec<ProductResponse>>, ApiError> {
    require_admin(&state, &headers)?;
    let rows = state.db.list_products().await?;
    Ok(Json(rows
        .into_iter()
        .map(|p| ProductResponse {
            id: p.id,
            slug: p.slug,
            title: p.title,
            price_usdt: p.price_usdt,
            price_usdt_display: format_micro(p.price_usdt),
            r2_key: p.r2_key,
            active: p.active,
        })
        .collect()))
}

/// Admin order-stream row — a deliberate projection of [`store_db::OrderRow`]:
/// the guest's `session_token` capability NEVER leaves the server, not even
/// to the founder's own browser.
#[derive(Debug, Serialize)]
pub struct AdminOrderRow {
    /// Order UUID.
    pub id: String,
    /// Product UUID.
    pub product_id: String,
    /// Guest email (may be `None`).
    pub email: Option<String>,
    /// 6-state machine position.
    pub status: String,
    /// Floating-cent expectation (micro-USDT).
    pub expected_amount: i64,
    /// What landed on-chain so far (micro-USDT).
    pub paid_amount: Option<i64>,
    /// On-chain tx hash once detected/settled.
    pub tx_hash: Option<String>,
    /// Unix seconds — created.
    pub created_at: i64,
    /// Unix seconds — payment window closes.
    pub expires_at: i64,
    /// Unix seconds — first accepted detection.
    pub detected_at: Option<i64>,
}

async fn admin_list_orders(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Json<Vec<AdminOrderRow>>, ApiError> {
    require_admin(&state, &headers)?;
    let rows = state.db.list_recent_orders(50).await?;
    Ok(Json(rows
        .into_iter()
        .map(|o| AdminOrderRow {
            id: o.id,
            product_id: o.product_id,
            email: o.email,
            status: o.status,
            expected_amount: o.expected_amount,
            paid_amount: o.paid_amount,
            tx_hash: o.tx_hash,
            created_at: o.created_at,
            expires_at: o.expires_at,
            detected_at: o.detected_at,
        })
        .collect()))
}

/// Scanner heartbeat verdict — `OK` inside the staleness window, `STALE`
/// beyond it, `NEVER` before the worker's first cursor write.
#[derive(Debug, Serialize)]
pub struct ScannerTelemetry {
    /// EVM chain id (8453 = Base mainnet).
    pub chain_id: i64,
    /// Highest fully-scanned block.
    pub cursor: Option<i64>,
    /// Highest observed chain tip.
    pub tip_block: Option<i64>,
    /// `tip_block − cursor` — the honest backlog depth.
    pub lag_blocks: Option<i64>,
    /// Unix seconds of the worker's last heartbeat.
    pub updated_at: Option<i64>,
    /// Heartbeat age in seconds right now.
    pub age_secs: Option<i64>,
    /// `OK` | `STALE` | `NEVER`.
    pub health: &'static str,
}

/// The worker is a separate process: the API judges its health purely from
/// the durable heartbeat in `scanner_state`. Beyond this age the scanner is
/// presumed stalled (its normal tick is 3 s; 60 s is 20 missed ticks).
const WORKER_STALE_SECS: i64 = 60;

/// Base Mainnet chain id — the only chain the engine watches.
const BASE_CHAIN_ID: i64 = 8453;

#[derive(Debug, Serialize)]
pub struct AdminStatsResponse {
    /// Settled revenue (micro-USDT) — `SUM(paid_amount)` over settled+dispatched.
    pub settled_volume_micro: i64,
    /// Same number as a canonical decimal string.
    pub settled_volume_usdt: String,
    /// Orders that reached the money.
    pub settled_orders: i64,
    /// Awaiting payment.
    pub pending_orders: i64,
    /// Detected or confirming.
    pub in_flight_orders: i64,
    /// Active catalog size.
    pub active_products: i64,
    /// Scanner heartbeat block.
    pub scanner: ScannerTelemetry,
}

async fn admin_stats(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Json<AdminStatsResponse>, ApiError> {
    require_admin(&state, &headers)?;
    let (volume, settled) = state.db.settled_volume().await?;
    let (pending, in_flight, _done) = store_db::count_order_stages(&state.db).await?;
    let products = state.db.active_product_count().await?;
    let now = util::unix_now();
    let scanner = match store_db::get_scanner_state(&state.db, BASE_CHAIN_ID).await? {
        None => ScannerTelemetry {
            chain_id: BASE_CHAIN_ID,
            cursor: None,
            tip_block: None,
            lag_blocks: None,
            updated_at: None,
            age_secs: None,
            health: "NEVER",
        },
        Some(s) => {
            let age = now.saturating_sub(s.updated_at);
            ScannerTelemetry {
                chain_id: s.chain_id,
                cursor: Some(s.last_scanned_block),
                tip_block: Some(s.tip_block),
                lag_blocks: Some(s.tip_block.saturating_sub(s.last_scanned_block)),
                updated_at: Some(s.updated_at),
                age_secs: Some(age),
                health: if age <= WORKER_STALE_SECS { "OK" } else { "STALE" },
            }
        }
    };
    Ok(Json(AdminStatsResponse {
        settled_volume_micro: volume,
        settled_volume_usdt: format_micro(volume),
        settled_orders: settled,
        pending_orders: pending,
        in_flight_orders: in_flight,
        active_products: products,
        scanner,
    }))
}

// ── non-custodial treasury inspection (Zero Hot-Key, Step-4 1A) ───────────

/// The lazily-built read-only RPC client behind [`admin_treasury`]. Built on
/// the first request that finds `0X_RPC_URL_PRIMARY` / `0X_RPC_URL_FALLBACK`
/// configured; a failed configuration is retried on every request, so a
/// deployment heals without a restart. No keys ever exist to store.
static TREASURY_RPC: OnceLock<crate::rpc::RpcClient> = OnceLock::new();

fn treasury_client() -> Result<&'static crate::rpc::RpcClient, ApiError> {
    if let Some(client) = TREASURY_RPC.get() {
        return Ok(client);
    }
    let cfg = crate::rpc::RpcConfig::from_env().map_err(|e| {
        ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "TREASURY_UNAVAILABLE",
            format!("chain endpoints not configured for this process: {e}"),
        )
    })?;
    let client = crate::rpc::RpcClient::new(&cfg.primary, &cfg.fallback).map_err(|e| {
        ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "TREASURY_UNAVAILABLE",
            e.to_string(),
        )
    })?;
    let _ = TREASURY_RPC.set(client);
    Ok(TREASURY_RPC.get().expect("the client was just stored"))
}

/// `GET /api/admin/treasury` response — the on-chain state of the deposit
/// address, read with `balanceOf` via `eth_call`. No custody, no keys, no
/// transfer function: the founder sees the reserves exactly as the chain does.
#[derive(Debug, Serialize)]
pub struct TreasuryResponse {
    /// The deposit address in canonical EIP-55 form.
    pub deposit_address: String,
    /// The canonical Base USDT contract inspected.
    pub contract: &'static str,
    /// EVM chain id (8453 = Base mainnet).
    pub chain_id: i64,
    /// Raw on-chain balance in micro-USDT (the wire identity for 6 decimals).
    pub balance_raw_micro: i64,
    /// Same number as a canonical decimal string.
    pub balance_usdt: String,
    /// Unix seconds of the query.
    pub queried_at: i64,
    /// The custody statement — part of the API surface on purpose.
    pub custody: &'static str,
}

async fn admin_treasury(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Json<TreasuryResponse>, ApiError> {
    require_admin(&state, &headers)?;
    let client = treasury_client()?;
    let balance_raw_micro = client
        .usdt_balance_of(&state.cfg.deposit_address)
        .await
        .map_err(|e| {
            ApiError::new(
                StatusCode::BAD_GATEWAY,
                "RPC_ERROR",
                format!("balanceOf failed: {e}"),
            )
        })?;
    let deposit_address = evm::to_eip55(&state.cfg.deposit_address)
        .unwrap_or_else(|_| state.cfg.deposit_address.clone());
    Ok(Json(TreasuryResponse {
        deposit_address,
        contract: crate::rpc::BASE_USDT_CONTRACT,
        chain_id: crate::rpc::CHAIN_BASE_MAINNET,
        balance_raw_micro,
        balance_usdt: format_micro(balance_raw_micro),
        queried_at: util::unix_now(),
        custody: "zero hot-key: read-only balanceOf — the server holds no private keys",
    }))
}

// ── admin catalog ───────────────────────────────────────────────────────────

/// `POST /api/admin/products` request.
#[derive(Debug, Deserialize)]
pub struct AdminCreateProductRequest {
    /// URL-safe slug (unique).
    pub slug: String,
    /// Display title.
    pub title: String,
    /// Price as a strict decimal string (`"10.00"`) — parsed to micro-USDT, no floats.
    pub price_usdt: String,
    /// R2 object key of the deliverable ZIP.
    pub r2_key: String,
}

/// Product response shape.
#[derive(Debug, Serialize)]
pub struct ProductResponse {
    /// UUID.
    pub id: String,
    /// Slug.
    pub slug: String,
    /// Title.
    pub title: String,
    /// Price in micro-USDT.
    pub price_usdt: i64,
    /// Canonical decimal display.
    pub price_usdt_display: String,
    /// R2 object key.
    pub r2_key: String,
    /// Always `true` at creation.
    pub active: bool,
}

async fn admin_create_product(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<ProductResponse>, ApiError> {
    // Auth BEFORE body validation — unauthenticated callers never receive
    // field-level feedback about the catalog.
    require_admin(&state, &headers)?;
    let req: AdminCreateProductRequest = serde_json::from_slice(&body).map_err(|e| {
        ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "INVALID_BODY",
            format!("malformed product payload: {e}"),
        )
    })?;

    let slug = req.slug.trim().to_owned();
    if !util::is_valid_slug(&slug) {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "INVALID_SLUG",
            "slug must match ^[a-z0-9][a-z0-9-]{0,62}[a-z0-9]$",
        ));
    }
    let title = req.title.trim().to_owned();
    if title.is_empty() || title.len() > 200 {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "INVALID_TITLE",
            "title must be 1..=200 characters",
        ));
    }
    let price = parse_usdt(req.price_usdt.trim())?;
    let r2_key = req.r2_key.trim().to_owned();
    if r2_key.is_empty() || r2_key.len() > 512 || r2_key.starts_with('/') || r2_key.ends_with('/') {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "INVALID_R2_KEY",
            "r2_key must be a non-empty relative object key",
        ));
    }

    let id = uuid::Uuid::new_v4().to_string();
    let new_product = NewProduct {
        id: id.clone(),
        slug: slug.clone(),
        title: title.clone(),
        price_usdt: price,
        r2_key: r2_key.clone(),
        created_at: util::unix_now(),
    };
    state.db.insert_product(&new_product).await.map_err(|e| {
        if e.is_unique_violation() {
            ApiError::new(
                StatusCode::CONFLICT,
                "SLUG_EXISTS",
                format!("slug {slug:?} already exists"),
            )
        } else {
            ApiError::from(e)
        }
    })?;

    Ok(Json(ProductResponse {
        id,
        slug,
        title,
        price_usdt: price,
        price_usdt_display: format_micro(price),
        r2_key,
        active: true,
    }))
}

// ── dev mock settlement ─────────────────────────────────────────────────────

/// `POST /api/dev/mock-settle` request.
#[derive(Debug, Deserialize)]
pub struct MockSettleRequest {
    /// Order to settle.
    pub order_id: String,
    /// Optional simulated paid amount (micro-USDT); defaults to the expected amount.
    /// Below the spec-9B five-cent tolerance the request is rejected `UNDERPAID`.
    pub paid_amount: Option<i64>,
}

async fn mock_settle(
    State(state): State<Arc<AppState>>,
    Json(req): Json<MockSettleRequest>,
) -> Result<Json<OrderStatusResponse>, ApiError> {
    // Belt-and-suspenders: the route is never registered in prod, and the
    // handler refuses to run even if a proxy rewrite sneaks past the router.
    if state.cfg.env != Env::Dev {
        return Err(ApiError::new(
            StatusCode::NOT_FOUND,
            "NOT_FOUND",
            "dev endpoints do not exist in prod",
        ));
    }
    let order = state
        .db
        .find_order(req.order_id.trim())
        .await?
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "ORDER_NOT_FOUND", "no such order"))?;
    if order.status != "PENDING" {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "ORDER_NOT_PENDING",
            format!("order status is {}", order.status),
        ));
    }
    let paid = req.paid_amount.unwrap_or(order.expected_amount);
    if !is_settlement_accepted(order.expected_amount, paid) {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "UNDERPAID",
            format!(
                "paid {paid} is below expected {} − tolerance {} (spec 9B: five cents)",
                order.expected_amount, UNDERPAYMENT_TOLERANCE_MICROS
            ),
        ));
    }
    let product = state
        .db
        .find_product_by_id(&order.product_id)
        .await?
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "PRODUCT_GONE",
                "product behind the order disappeared",
            )
        })?;

    // Deterministic simulated tx hash from the transplanted keccak engine.
    let tx_hash = format!(
        "0x{}",
        hex::encode(evm::keccak256(format!("0x-mock-settle:{}", order.id).as_bytes()))
    );
    let payload = json!({
        "order_id": order.id,
        "product_id": product.id,
        "email": order.email,
        "r2_key": product.r2_key,
        "amount_micro": paid,
    });
    let flipped = state
        .db
        .settle_order(
            &order.id,
            paid,
            &tx_hash,
            ORDER_SETTLED_EVENT,
            &payload,
            util::unix_now(),
        )
        .await?;
    if !flipped {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "ORDER_NOT_PENDING",
            "order was settled concurrently",
        ));
    }
    let download_url = Some(state.presigner.presign_get(
        &product.r2_key,
        MAX_PRESIGN_EXPIRY_SECS,
        util::unix_now(),
    )?);
    Ok(Json(OrderStatusResponse {
        order_id: order.id,
        status: "SETTLED".to_owned(),
        expected_amount: order.expected_amount,
        expected_amount_usdt: format_micro(order.expected_amount),
        paid_amount: Some(paid),
        deposit_address: order.deposit_address,
        created_at: order.created_at,
        expires_at: order.expires_at,
        tx_hash: Some(tx_hash),
        download_url,
    }))
}

// ── randomness & CORS ───────────────────────────────────────────────────────

/// Draw 32 bytes of OS entropy — the guest's session token (256-bit capability).
fn draw_session_token() -> Result<String, getrandom::Error> {
    let mut buf = [0_u8; 32];
    getrandom::fill(&mut buf)?;
    Ok(hex::encode(buf))
}

/// Draw a `u32` of OS entropy for the floating-cent jitter.
fn draw_random_u32() -> Result<u32, getrandom::Error> {
    let mut buf = [0_u8; 4];
    getrandom::fill(&mut buf)?;
    Ok(u32::from_le_bytes(buf))
}

/// Minimal CORS middleware — active only in `dev` with the hardcoded
/// localhost origin (Step-2 refactor: the `0X_CORS_ORIGIN` variable folded
/// into [`crate::config::DEV_CORS_ORIGIN`]). No `tower-http` dependency:
/// three headers and a preflight short-circuit.
async fn cors_middleware(
    State(state): State<Arc<AppState>>,
    req: axum::extract::Request,
    next: Next,
) -> Response {
    let Some(origin) = dev_cors_origin(state.cfg.env) else {
        return next.run(req).await;
    };
    let mut resp = if req.method() == axum::http::Method::OPTIONS {
        axum::http::Response::builder()
            .status(StatusCode::NO_CONTENT)
            .body(axum::body::Body::empty())
            .expect("static empty response always builds")
    } else {
        next.run(req).await
    };
    let headers = resp.headers_mut();
    if let Ok(v) = axum::http::HeaderValue::from_str(origin) {
        headers.insert("access-control-allow-origin", v);
    }
    headers.insert(
        "access-control-allow-methods",
        axum::http::HeaderValue::from_static("GET, POST, OPTIONS"),
    );
    headers.insert(
        "access-control-allow-headers",
        axum::http::HeaderValue::from_static("content-type, x-0x-key, x-session-token"),
    );
    headers.insert("access-control-max-age", axum::http::HeaderValue::from_static("600"));
    resp
}
