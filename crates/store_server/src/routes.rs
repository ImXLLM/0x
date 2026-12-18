//! The Axum 0.8 router — the complete Step-1 HTTP surface.
//!
//! | Route                   | Auth                    | Effect                                        |
//! |-------------------------|-------------------------|-----------------------------------------------|
//! | `GET  /health`          | none                    | liveness + env                                |
//! | `POST /api/orders`      | none (guest checkout)   | order UUID + session token + floating-cent amount + deposit address |
//! | `GET  /api/orders/{id}` | session token           | status; when `SETTLED` a 5-min presigned R2 URL |
//! | `POST /api/admin/products` | `X-0X-Key` (constant-time) | catalog creation                    |
//! | `POST /api/dev/mock-settle` | dev env only        | simulate on-chain confirmation, flip to `SETTLED`, trigger delivery |

use axum::extract::{Path, Query, State};
use axum::body::Bytes;
use axum::http::{HeaderMap, StatusCode};
use axum::middleware::{self, Next};
use axum::response::Response;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::sync::Arc;
use store_db::{NewOrder, NewProduct, ORDER_SETTLED_EVENT};
use store_money::micro::{
    apply_payment_jitter, format_micro, is_settlement_accepted, jitter_from_u32, parse_usdt,
    UNDERPAYMENT_TOLERANCE_MICROS,
};
use store_money::evm;
use store_storage::MAX_PRESIGN_EXPIRY_SECS;

use crate::config::{Env, ORDER_TTL_SECS};
use crate::error::ApiError;
use crate::state::AppState;
use crate::util;

/// Build the Step-1 router. In `prod` the mock-settlement route is never
/// registered — fail-closed by construction, not by a runtime check alone.
pub fn build_router(state: Arc<AppState>) -> Router {
    let mut app = Router::new()
        .route("/health", get(health))
        .route("/api/orders", post(create_order))
        .route("/api/orders/{id}", get(get_order))
        .route("/api/admin/products", post(admin_create_product));
    if state.cfg.env == Env::Dev {
        app = app.route("/api/dev/mock-settle", post(mock_settle));
    }
    app = app.layer(middleware::from_fn_with_state(
        state.clone(),
        cors_middleware,
    ));
    app.with_state(state)
}

/// The dev-mode CORS origin — `None` in prod (same-origin by deployment).
fn dev_cors_origin(env: Env) -> Option<&'static str> {
    (env == Env::Dev).then_some(crate::config::DEV_CORS_ORIGIN)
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
