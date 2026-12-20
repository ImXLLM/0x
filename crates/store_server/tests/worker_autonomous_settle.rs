//! STEP-2 SEAL — the autonomous Zero-HITL pipeline against a live (mock) node:
//! PENDING → DETECTED → CONFIRMING → SETTLED → DISPATCHED, anti-double-spend
//! replay rejection, chunked-payment completion, janitor expiry + 24 h
//! revival, and fail-closed re-org detection.
//!
//! The mock speaks real JSON-RPC over real HTTP (`axum` on `127.0.0.1:0`,
//! client through the actual `reqwest` stack) — the only thing simulated is
//! the chain itself. Block hashes derive from the transplanted keccak engine.

#![forbid(unsafe_code)]

use std::sync::{Arc, Mutex};

use axum::extract::State;
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{json, Value};
use store_db::{get_scanner_state, set_scanner_state, Db, NewOrder, NewProduct};
use store_money::evm;
use store_server::rpc::{RpcClient, BASE_USDT_CONTRACT, CHAIN_BASE_MAINNET};
use store_server::worker::{EngineConfig, WorkerEngine};
use store_server::{AppState, Config};
use store_storage::R2Config;

const DEPOSIT: &str = "0xd1220a0cf47c7b9be7a2e6ba89f429762e7b9adb";
const USDT_LOWER: &str = "0xfde4c96c8593536e31f229ea8f37b2ada2699bb2"; // BASE_USDT_CONTRACT lowercase

#[test]
fn usdt_lower_matches_the_pinned_contract() {
    assert_eq!(USDT_LOWER, BASE_USDT_CONTRACT.to_ascii_lowercase());
}

// ── the mock node ───────────────────────────────────────────────────────────

/// Mutable chain the JSON-RPC handlers read.
struct MockChain {
    tip: i64,
    /// Raw JSON log objects (blockNumber as hex string).
    logs: Vec<Value>,
    /// When set: serve this parentHash at this height (re-org injection).
    corrupt_parent: Option<(i64, String)>,
}

type MockShared = Arc<Mutex<MockChain>>;

/// Deterministic "block hash" from the transplanted keccak engine.
fn mock_block_hash(n: i64) -> String {
    format!("0x{}", hex::encode(evm::keccak256(format!("0x-mock-block-{n}").as_bytes())))
}

fn hex_qty(n: i64) -> String {
    format!("0x{n:x}")
}

fn pad_topic(addr: &str) -> String {
    let body = addr.trim_start_matches("0x");
    debug_assert!(body.len() <= 64);
    format!("0x{}{}", "0".repeat(64 - body.len()), body)
}

/// One canonical USDT Transfer log to the store's deposit address.
fn transfer_log_json(block: i64, log_index: i64, from: &str, amount_raw: u128) -> Value {
    json!({
        "address": USDT_LOWER,
        "topics": [
            evm::TRANSFER_EVENT_TOPIC0,
            pad_topic(from),
            pad_topic(DEPOSIT),
        ],
        "data": format!("0x{amount_raw:064x}"),
        "blockNumber": hex_qty(block),
        "transactionHash": format!("0x{}", hex::encode(evm::keccak256(
            format!("mock-tx-{block}-{log_index}-{amount_raw}").as_bytes()))),
        "logIndex": hex_qty(log_index),
    })
}

/// Serve the mock node; returns its `http://127.0.0.1:port` endpoint.
async fn spawn_mock(chain: MockShared) -> String {
    async fn rpc_handler(State(chain): State<MockShared>, Json(req): Json<Value>) -> Json<Value> {
        let method = req.get("method").and_then(Value::as_str).unwrap_or("");
        let params = req.get("params").cloned().unwrap_or(Value::Null);
        let result = match method {
            "eth_blockNumber" => json!(hex_qty(chain.lock().expect("chain").tip)),
            "eth_getLogs" => {
                let filter = &params[0];
                let from = i64::from_str_radix(
                    filter["fromBlock"].as_str().unwrap_or("0x0").trim_start_matches("0x"),
                    16,
                )
                .unwrap_or(0);
                let to = i64::from_str_radix(
                    filter["toBlock"].as_str().unwrap_or("0x0").trim_start_matches("0x"),
                    16,
                )
                .unwrap_or(0);
                let addr = filter["address"].as_str().unwrap_or("").to_ascii_lowercase();
                let topic_filter = filter["topics"].as_array().cloned().unwrap_or_default();
                let ch = chain.lock().expect("chain");
                let picked: Vec<Value> = ch
                    .logs
                    .iter()
                    .filter(|log| {
                        let bn = i64::from_str_radix(
                            log["blockNumber"].as_str().unwrap_or("0x0").trim_start_matches("0x"),
                            16,
                        )
                        .unwrap_or(-1);
                        bn >= from && bn <= to
                            && log["address"].as_str().unwrap_or("").to_ascii_lowercase() == addr
                            && topic_filter.iter().enumerate().all(|(i, f)| {
                                f.is_null()
                                    || log["topics"][i].as_str().is_some_and(|t| {
                                        t.eq_ignore_ascii_case(f.as_str().unwrap_or(""))
                                    })
                            })
                    })
                    .cloned()
                    .collect();
                json!(picked)
            }
            "eth_getBlockByNumber" => {
                let n = i64::from_str_radix(
                    params[0].as_str().unwrap_or("0x0").trim_start_matches("0x"),
                    16,
                )
                .unwrap_or(-1);
                let ch = chain.lock().expect("chain");
                if n < 0 || n > ch.tip {
                    Value::Null
                } else if let Some((bad_n, bad_parent)) = &ch.corrupt_parent {
                    if *bad_n == n {
                        json!({
                            "number": hex_qty(n),
                            "hash": mock_block_hash(n),
                            "parentHash": bad_parent,
                        })
                    } else {
                        json!({
                            "number": hex_qty(n),
                            "hash": mock_block_hash(n),
                            "parentHash": mock_block_hash(n - 1),
                        })
                    }
                } else {
                    json!({
                        "number": hex_qty(n),
                        "hash": mock_block_hash(n),
                        "parentHash": mock_block_hash(n - 1),
                    })
                }
            }
            _ => Value::Null,
        };
        Json(json!({"jsonrpc": "2.0", "id": 1, "result": result}))
    }

    let app = Router::new().route("/", post(rpc_handler)).with_state(chain);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("mock server died");
    });
    format!("http://{addr}")
}

// ── fixtures ────────────────────────────────────────────────────────────────

async fn fresh_app() -> Arc<AppState> {
    let dir = std::env::temp_dir().join(format!("0x-engine-{}", uuid::Uuid::new_v4()));
    let cfg = Config {
        env: store_server::Env::Dev,
        bind_addr: "127.0.0.1:0".to_owned(),
        database_url: format!("sqlite://{}/0x.db", dir.display()),
        admin_key: "engine-test-admin-key-0123456789".to_owned(),
        deposit_address: DEPOSIT.to_owned(),
        r2: R2Config {
            account_id: "engineaccountid".to_owned(),
            bucket: "0x-engine-bucket".to_owned(),
            access_key_id: "AKIDENGINEACCESS".to_owned(),
            secret_access_key: "engine-secret-access-key-0123456789abcdef".to_owned(),
        },
    };
    AppState::connect(cfg).await.unwrap()
}

async fn add_product(db: &Db, id: &str) {
    db.insert_product(&NewProduct {
        id: id.to_owned(),
        slug: id.to_owned(),
        title: "Autonomy Kit".to_owned(),
        price_usdt: 10_000_000,
        r2_key: format!("kits/{id}.zip"),
        created_at: 1_767_225_600,
    })
    .await
    .unwrap();
}

async fn add_order(db: &Db, id: &str, expected: i64, expires_at: i64) {
    db.insert_order(&NewOrder {
        id: id.to_owned(),
        product_id: "kit".to_owned(),
        email: Some("buyer@example.com".to_owned()),
        expected_amount: expected,
        deposit_address: DEPOSIT.to_owned(),
        session_token: "tok".repeat(16),
        created_at: 1_767_225_600,
        expires_at,
    })
    .await
    .unwrap();
}

async fn boot_engine(tip: i64) -> (Arc<AppState>, WorkerEngine, MockShared, String) {
    let app = fresh_app().await;
    add_product(&app.db, "kit").await;
    let chain: MockShared = Arc::new(Mutex::new(MockChain {
        tip,
        logs: Vec::new(),
        corrupt_parent: None,
    }));
    let url = spawn_mock(Arc::clone(&chain)).await;
    let rpc = RpcClient::new(&url, &url).unwrap(); // dual endpoint, same mock
    let engine = WorkerEngine::new(
        Arc::clone(&app),
        rpc,
        EngineConfig::for_base_mainnet(DEPOSIT, 3),
    );
    (app, engine, chain, url)
}

fn assert_chain(chain: &MockShared) -> std::sync::MutexGuard<'_, MockChain> {
    chain.lock().expect("chain mutex poisoned")
}

// The narrative is one pipeline; it deliberately exceeds the 100-line
// function heuristic, exactly like the Step-1 e2e seal.
#[allow(clippy::too_many_lines)]
#[tokio::test]
async fn autonomous_pipeline_detects_confirms_settles_and_dispatches() {
    let (app, engine, chain, _url) = boot_engine(101).await;
    add_order(&app.db, "o-exact", 10_034_567, i64::MAX / 2).await;

    // The guest pays the exact jittered amount at block 101.
    assert_chain(&chain)
        .logs
        .push(transfer_log_json(101, 0, "0x9999999999999999999999999999999999999999", 10_034_567));

    // Tick 1 — first boot: bounded 50-block catch-up window ending at the tip.
    // Tip = 101 = the detection block, so zero confirmations: plain DETECTED.
    let out = engine.scan_once().await;
    assert!(out.scanned);
    assert_eq!(out.logs_seen, 1, "the deposit transfer must be decoded");
    assert_eq!(out.settles, 0, "depth not reached yet");
    assert_eq!(out.promotions, 0);
    let o1 = app.db.find_order("o-exact").await.unwrap().unwrap();
    assert_eq!(o1.status, "DETECTED", "PENDING → DETECTED");
    assert_eq!(o1.detected_block, Some(101));
    assert!(o1.detected_at.is_some());
    assert_eq!(o1.paid_amount, Some(10_034_567));

    // Tick 2 — tip advances to 102: the detection gains its first
    // confirmation → CONFIRMING.
    assert_chain(&chain).tip = 102;
    let out = engine.scan_once().await;
    assert!(out.scanned, "block 102 is new");
    assert_eq!(out.promotions, 1);
    assert_eq!(
        app.db.find_order("o-exact").await.unwrap().unwrap().status,
        "CONFIRMING"
    );

    // Tick 3 — tip advances to 104: depth 3 reached → SETTLED + outbox event.
    assert_chain(&chain).tip = 104;
    let out = engine.scan_once().await;
    assert_eq!(out.settles, 1);
    let o1 = app.db.find_order("o-exact").await.unwrap().unwrap();
    assert_eq!(o1.status, "SETTLED");
    assert!(o1.tx_hash.as_deref().is_some_and(|t| t.starts_with("0x")));

    // Dispatch: presigned delivery + SETTLED → DISPATCHED.
    let delivered = store_server::worker::dispatch_outbox(&app).await;
    assert_eq!(delivered, 1);
    assert_eq!(
        app.db.find_order("o-exact").await.unwrap().unwrap().status,
        "DISPATCHED"
    );
}

#[tokio::test]
async fn replayed_logs_are_rejected_by_the_double_spend_guard() {
    let (app, engine, chain, _url) = boot_engine(102).await;
    add_order(&app.db, "o-r", 10_034_567, i64::MAX / 2).await;
    // A sibling order expecting one micro more stays claimable — a replayed
    // log must never silently slide into it.
    add_order(&app.db, "o-sibling", 10_034_568, i64::MAX / 2).await;
    assert_chain(&chain)
        .logs
        .push(transfer_log_json(101, 7, "0x9999999999999999999999999999999999999999", 10_034_567));

    engine.scan_once().await; // DETECTED
    assert_chain(&chain).tip = 104;
    engine.scan_once().await; // SETTLED at depth
    assert_eq!(
        app.db.find_order("o-r").await.unwrap().unwrap().status,
        "SETTLED"
    );

    // The node re-serves the same log (cursor rewound — e.g. an operator
    // misstep or a re-sync). The guard must reject the replay: no second
    // settlement, no duplicate outbox event, a counted skip.
    set_scanner_state(&app.db, CHAIN_BASE_MAINNET, 100, 104, 9_999).await.unwrap();
    let out = engine.scan_once().await;
    assert!(out.scanned);
    assert_eq!(out.skipped_consumed, 1, "the (tx_hash, log_index) PK must reject the replay");
    let o = app.db.find_order("o-r").await.unwrap().unwrap();
    assert_eq!(o.status, "SETTLED", "replay must not change settled state");
    assert_eq!(o.paid_amount, Some(10_034_567), "no double credit");
    let sibling = app.db.find_order("o-sibling").await.unwrap().unwrap();
    assert_eq!(sibling.status, "PENDING", "the replay must not settle the sibling");
    assert_eq!(sibling.paid_amount, None);
    let events = store_db::pending_outbox(&app.db, 16).await.unwrap();
    assert_eq!(events.len(), 1, "exactly one delivery event, never two");
}

#[tokio::test]
async fn underpaid_transfers_accumulate_then_complete() {
    // Boot at tip=105: tick 1's window must cover ONLY chunk 1 (block 105),
    // so chunk 2 (block 106) is a fresh detection in tick 2.
    let (app, engine, chain, _url) = boot_engine(105).await;
    // 20.034567 USDT expected; the guest pays in two chunks.
    add_order(&app.db, "o-chunk", 20_034_567, i64::MAX / 2).await;
    {
        let mut c = assert_chain(&chain);
        c.logs.push(transfer_log_json(105, 0, "0x7777", 19_000_000));
    }

    let out = engine.scan_once().await;
    assert_eq!(out.partials, 1);
    let o = app.db.find_order("o-chunk").await.unwrap().unwrap();
    assert_eq!(o.status, "PENDING", "under tolerance keeps PENDING");
    assert_eq!(o.paid_amount, Some(19_000_000));

    // Completing chunk: cumulative crosses the gate → DETECTED.
    {
        let mut c = assert_chain(&chain);
        c.logs.push(transfer_log_json(106, 0, "0x7777", 1_034_567));
    }
    assert_chain(&chain).tip = 107;
    let out = engine.scan_once().await;
    assert_eq!(out.partials, 1, "the completing chunk is a partial too");
    let o = app.db.find_order("o-chunk").await.unwrap().unwrap();
    // Detection at block 106 with tip already at 107: the same tick grants
    // the first confirmation — DETECTED walks straight to CONFIRMING.
    assert_eq!(o.status, "CONFIRMING", "chunk completion promotes and confirms");
    assert_eq!(o.paid_amount, Some(20_034_567));
    assert_eq!(o.detected_block, Some(106));

    // And the machine still settles it at depth.
    assert_chain(&chain).tip = 109;
    engine.scan_once().await;
    assert_eq!(
        app.db.find_order("o-chunk").await.unwrap().unwrap().status,
        "SETTLED"
    );
}

#[tokio::test]
async fn janitor_expires_and_the_engine_revives_within_24h() {
    let (app, engine, chain, _url) = boot_engine(112).await;
    let now = store_server::util::unix_now();
    add_order(&app.db, "o-late", 30_000_000, now - 10).await; // window closed

    // The janitor sweeps it to EXPIRED.
    let swept = engine.janitor_sweep().await;
    assert_eq!(swept, 1);
    assert_eq!(
        app.db.find_order("o-late").await.unwrap().unwrap().status,
        "EXPIRED"
    );

    // The guest pays anyway, inside the 24 h revival window.
    assert_chain(&chain)
        .logs
        .push(transfer_log_json(111, 0, "0x8888", 30_000_000));
    assert_chain(&chain).tip = 112;
    let out = engine.scan_once().await;
    assert_eq!(out.revivals, 1, "EXPIRED → DETECTED auto-revival");
    assert_eq!(out.logs_seen, 1);
    let o = app.db.find_order("o-late").await.unwrap().unwrap();
    // Tip (112) is already past the detection block (111): the same tick
    // grants the first confirmation — DETECTED walks straight to CONFIRMING.
    assert_eq!(o.status, "CONFIRMING");
    assert_eq!(o.detected_block, Some(111));

    // Depth → SETTLED. Zero-HITL: no human touched anything.
    assert_chain(&chain).tip = 114;
    engine.scan_once().await;
    assert_eq!(
        app.db.find_order("o-late").await.unwrap().unwrap().status,
        "SETTLED"
    );
}

#[tokio::test]
async fn a_header_divergence_halts_the_scanner_fail_closed() {
    let (app, engine, chain, _url) = boot_engine(119).await;
    add_order(&app.db, "o-reorg", 10_034_567, i64::MAX / 2).await;

    // First tick stores headers up to 119 (tip).
    let out = engine.scan_once().await;
    assert!(out.scanned);
    assert_eq!(out.reorg_at, None);
    assert_eq!(
        get_scanner_state(&app.db, CHAIN_BASE_MAINNET).await.unwrap().unwrap().last_scanned_block,
        119
    );

    // The chain "rewrites" block 120 under us: wrong parent for the stored 119.
    assert_chain(&chain).tip = 121;
    assert_chain(&chain).corrupt_parent =
        Some((120, format!("0x{}", "b".repeat(64))));
    let out = engine.scan_once().await;
    assert_eq!(out.reorg_at, Some(120), "the divergence must be named");
    assert_eq!(out.settles, 0);
    // The cursor did NOT advance past the disputed height.
    assert_eq!(
        get_scanner_state(&app.db, CHAIN_BASE_MAINNET).await.unwrap().unwrap().last_scanned_block,
        119
    );
    // Health surfaced the alert.
    assert!(engine.health().reorg_alerts >= 1);
}

#[tokio::test]
async fn unrelated_transfers_never_touch_orders_or_consume_logs() {
    let (app, engine, chain, _url) = boot_engine(101).await;
    add_order(&app.db, "o-x", 10_034_567, i64::MAX / 2).await;
    // Wrong recipient (the funds go somewhere else) — must be invisible.
    let wrong_to = json!({
        "address": USDT_LOWER,
        "topics": [evm::TRANSFER_EVENT_TOPIC0, pad_topic("0x1111"), pad_topic("0x2222222222222222222222222222222222222222")],
        "data": format!("0x{:064x}", 10_034_567_u128),
        "blockNumber": hex_qty(100),
        "transactionHash": format!("0x{}", hex::encode(evm::keccak256(b"wrong-recipient"))),
        "logIndex": hex_qty(0),
    });
    // Right recipient, wrong contract (a fake USDT) — must be invisible.
    let fake_addr = format!("0x{}", &hex::encode(evm::keccak256(b"fake-usdt"))[..40]);
    let fake_contract = json!({
        "address": fake_addr,
        "topics": [evm::TRANSFER_EVENT_TOPIC0, pad_topic("0x1111"), pad_topic(DEPOSIT)],
        "data": format!("0x{:064x}", 10_034_567_u128),
        "blockNumber": hex_qty(100),
        "transactionHash": format!("0x{}", hex::encode(evm::keccak256(b"fake-contract"))),
        "logIndex": hex_qty(1),
    });
    {
        let mut c = assert_chain(&chain);
        c.logs.push(wrong_to);
        c.logs.push(fake_contract);
    }
    let out = engine.scan_once().await;
    assert_eq!(out.logs_seen, 0, "neither decoy may reach the matcher");
    assert_eq!(out.unmatched, 0);
    let o = app.db.find_order("o-x").await.unwrap().unwrap();
    assert_eq!(o.status, "PENDING", "untouched");
    assert_eq!(o.paid_amount, None);
    // And nothing was consumed — the chain stays spendable.
    assert!(store_db::pending_outbox(&app.db, 16).await.unwrap().is_empty());
}
