//! STEP-4 TREASURY — the Zero-Hot-Key read path, proven end-to-end: the
//! endpoint is auth-gated, the `eth_call` carries the exact `balanceOf`
//! calldata for the deposit address, and the wire answer is the raw micro
//! balance with an honest custody statement. The 503 path (chain endpoints
//! not configured for the api process) is proven first — then the deployment
//! "heals" the moment the variables appear, without a restart.

#![forbid(unsafe_code)]

use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::extract::State;
use axum::http::{Request, StatusCode};
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{json, Value};
use store_server::rpc::{BALANCE_OF_SELECTOR, BASE_USDT_CONTRACT};
use store_server::{AppState, Config};
use store_storage::R2Config;
use tower::ServiceExt;

const DEPOSIT: &str = "0xD1220A0cf47c7B9Be7A2E6BA89F429762e7b9aDb";
const ADMIN_KEY: &str = "treasury-test-admin-key-0123456789";
/// 123.456789 USDT — the mock node's on-chain treasury reserves.
const BALANCE_MICRO: i64 = 123_456_789;

#[tokio::test]
async fn treasury_is_read_only_auth_gated_and_live() {
    // ── the mock node: it only understands eth_call, and it verifies the
    // exact calldata the Zero-Hot-Key inspection must send.
    let calls: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let app = {
        let calls = Arc::clone(&calls);
        Router::new().route(
            "/",
            post(move |State(calls): State<Arc<Mutex<Vec<Value>>>>, Json(req): Json<Value>| async move {
                let method = req.get("method").and_then(Value::as_str).unwrap_or("").to_owned();
                calls.lock().expect("calls").push(json!({
                    "method": method,
                    "params": req.get("params").cloned().unwrap_or(Value::Null),
                }));
                let result = if method == "eth_call" {
                    // a real node answers with a full 32-byte word
                    json!(format!("0x{BALANCE_MICRO:064x}"))
                } else {
                    Value::Null
                };
                Json(json!({"jsonrpc": "2.0", "id": 1, "result": result}))
            }),
        )
        .with_state(calls)
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("mock node died");
    });
    let node = format!("http://{addr}");

    // ── the api process boots WITHOUT the chain variables configured.
    std::env::remove_var("0X_RPC_URL_PRIMARY");
    std::env::remove_var("0X_RPC_URL_FALLBACK");
    let state = boot_api().await;
    let router = store_server::build_router(Arc::clone(&state));

    // 1. No chain endpoints → honest 503, not a lie, not a crash.
    let res = get_treasury(&router, ADMIN_KEY).await;
    assert_eq!(res.status(), StatusCode::SERVICE_UNAVAILABLE);
    let body: Value = serde_json::from_slice(&axum::body::to_bytes(res.into_body(), 64_000).await.unwrap()).unwrap();
    assert_eq!(body["error"], "TREASURY_UNAVAILABLE");

    // 2. The deployment heals: the variables appear, the lazy client builds
    // on the very next request — no restart, no recompile.
    std::env::set_var("0X_RPC_URL_PRIMARY", &node);
    std::env::set_var("0X_RPC_URL_FALLBACK", &node);

    // 3. Auth precedes everything else.
    let res = get_treasury(&router, "").await;
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED, "no key at all");
    let res = get_treasury(&router, "not-the-real-key-000000000000").await;
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED, "wrong key");

    // 4. The founder reads the on-chain truth.
    let res = get_treasury(&router, ADMIN_KEY).await;
    assert_eq!(res.status(), StatusCode::OK);
    let body: Value =
        serde_json::from_slice(&axum::body::to_bytes(res.into_body(), 64_000).await.unwrap()).unwrap();
    assert_eq!(body["balance_raw_micro"], BALANCE_MICRO, "the raw micro balance is the wire identity");
    assert_eq!(body["balance_usdt"], "123.456789");
    assert_eq!(body["chain_id"], 8453);
    assert_eq!(body["contract"], BASE_USDT_CONTRACT);
    assert_eq!(
        body["deposit_address"],
        "0xD1220A0cf47c7B9Be7A2E6BA89F429762e7b9aDb",
        "the canonical EIP-55 form of the deposit address"
    );
    assert!(
        body["custody"]
            .as_str()
            .unwrap_or("")
            .contains("no private keys"),
        "the custody statement must be part of the answer"
    );

    // 5. The wire proof: exactly one eth_call, balanceOf over the canonical
    // USDT, the deposit address left-padded, evaluated at "latest".
    let calls = calls.lock().expect("calls");
    assert_eq!(calls.len(), 1, "exactly one eth_call — a read, never a send");
    let params = calls[0]["params"].as_array().unwrap();
    let call = &params[0];
    assert_eq!(call["to"], BASE_USDT_CONTRACT, "the canonical Base USDT contract is inspected");
    let expected_data = format!(
        "{BALANCE_OF_SELECTOR}{}{}",
        "0".repeat(24),
        "d1220a0cf47c7b9be7a2e6ba89f429762e7b9adb"
    );
    assert_eq!(call["data"], expected_data, "balanceOf(deposit) calldata");
    assert_eq!(params[1], "latest");
}

// ── fixtures ────────────────────────────────────────────────────────────────

async fn boot_api() -> Arc<AppState> {
    let dir = std::env::temp_dir().join(format!(
        "0x-treasury-{}-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos(),
        std::process::id()
    ));
    let cfg = Config {
        env: store_server::Env::Prod,
        bind_addr: "127.0.0.1:0".to_owned(),
        database_url: format!("sqlite://{}/0x.db", dir.display()),
        admin_key: ADMIN_KEY.to_owned(),
        deposit_address: DEPOSIT.to_owned(),
        r2: R2Config {
            account_id: "treasuryaccountid".to_owned(),
            bucket: "0x-treasury-bucket".to_owned(),
            access_key_id: "AKIDTREASURY".to_owned(),
            secret_access_key: "treasury-secret-access-key-0123456789abcdef".to_owned(),
        },
    };
    AppState::connect(cfg).await.unwrap()
}

async fn get_treasury(router: &Router, key: &str) -> axum::response::Response {
    let mut req = Request::builder().uri("/api/admin/treasury");
    if !key.is_empty() {
        req = req.header("x-0x-key", key);
    }
    router
        .clone()
        .oneshot(req.body(Body::empty()).unwrap())
        .await
        .unwrap()
}
