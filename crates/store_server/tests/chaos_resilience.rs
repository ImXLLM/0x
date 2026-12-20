//! STEP-4 CHAOS — the resilience proof against a hostile (mock) chain.
//!
//! The mock speaks real JSON-RPC over real HTTP (`axum` on `127.0.0.1:0`, the
//! client through the actual `reqwest` stack) — only the chain itself is
//! simulated. Proven here, empirically:
//!
//!  * HTTP 429 storms are absorbed by the jittered exponential backoff
//!    (transient bursts) and degrade cleanly with deterministic recovery
//!    (sustained storms) — the cursor never moves on a rejected tick;
//!  * a hanging primary endpoint is escaped by the 10 s HTTP timeout and the
//!    dual-endpoint mandate carries the tick on the fallback;
//!  * a 5-block re-org with competing headers is recovered atomically: the
//!    orphaned segment is reverted (headers, consumption ledger, credits),
//!    the cursor rewinds, the fork re-scans — an orphaned transfer **never**
//!    settles, a surviving transfer is re-detected fresh at its canonical
//!    height and settles exactly once, with zero double-credit;
//!  * 50-way concurrent mutation contention (1,200 distinct pairs + 2,500
//!    replay races + settle/publish/cursor storms) produces zero double-spend,
//!    zero lost credits and zero deadlock under the `BEGIN IMMEDIATE`
//!    discipline.

#![forbid(unsafe_code)]

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{json, Value};
use store_db::{
    consume_and_accumulate, consume_and_detect, get_scanner_state, mark_outbox_published,
    pending_outbox, promote_accumulated, record_block_header, revert_orphaned_segment,
    set_scanner_state, settle_in_flight, ConsumeVerdict, Db, HeaderVerdict, NewOrder, NewProduct,
};
use store_money::evm;
use store_server::rpc::{RpcClient, BASE_USDT_CONTRACT, CHAIN_BASE_MAINNET};
use store_server::worker::{EngineConfig, WorkerEngine};
use store_server::{AppState, Config};
use store_storage::R2Config;

const DEPOSIT: &str = "0xd1220a0cf47c7b9be7a2e6ba89f429762e7b9adb";
const USDT_LOWER: &str = "0xfde4c96c8593536e31f229ea8f37b2ada2699bb2"; // BASE_USDT_CONTRACT lowercase
const SENDER: &str = "0x9999999999999999999999999999999999999999";

#[test]
fn usdt_lower_matches_the_pinned_contract() {
    assert_eq!(USDT_LOWER, BASE_USDT_CONTRACT.to_ascii_lowercase());
}

// ── the hostile mock node ───────────────────────────────────────────────────

/// Mutable chain the JSON-RPC handlers read — plus the chaos levers.
struct MockChain {
    /// Current chain tip.
    tip: i64,
    /// Canonical logs (truth below the fork point).
    logs: Vec<Value>,
    /// Fork logs (truth at and above the fork point while a fork is active).
    fork_logs: Vec<Value>,
    /// When set: blocks at/above this height serve fork headers + fork logs.
    fork_from: Option<i64>,
    /// The first `fail_first` requests answer HTTP 429 (backoff storm).
    fail_first: usize,
    /// The first `hang_first` requests never answer (timeout injection).
    hang_first: usize,
    /// Total requests seen (both endpoints, every method).
    requests: usize,
}

type MockShared = Arc<Mutex<MockChain>>;

/// Deterministic canonical "block hash" from the transplanted keccak engine.
fn mock_block_hash(n: i64) -> String {
    format!("0x{}", hex::encode(evm::keccak256(format!("0x-mock-block-{n}").as_bytes())))
}

/// Deterministic fork "block hash" — a different world from the canonical one.
fn fork_block_hash(n: i64) -> String {
    format!("0x{}", hex::encode(evm::keccak256(format!("0x-fork-block-{n}").as_bytes())))
}

fn hex_qty(n: i64) -> String {
    format!("0x{n:x}")
}

fn pad_topic(addr: &str) -> String {
    let body = addr.trim_start_matches("0x");
    debug_assert!(body.len() <= 64);
    format!("0x{}{}", "0".repeat(64 - body.len()), body)
}

/// One canonical USDT Transfer log to the deposit address; the tx hash derives
/// from `(block, log_index, amount)` — the orphan-scenario shape.
fn transfer_log_json(block: i64, log_index: i64, from: &str, amount_raw: u128) -> Value {
    transfer_log_json_tx(
        block,
        log_index,
        &format!("mock-tx-{block}-{log_index}-{amount_raw}"),
        from,
        amount_raw,
    )
}

/// One USDT Transfer log with a stable tx identity — the same label yields the
/// same hash at any height, which is what a fork re-mining a surviving tx does.
fn transfer_log_json_tx(block: i64, log_index: i64, tx_label: &str, from: &str, amount_raw: u128) -> Value {
    json!({
        "address": USDT_LOWER,
        "topics": [
            evm::TRANSFER_EVENT_TOPIC0,
            pad_topic(from),
            pad_topic(DEPOSIT),
        ],
        "data": format!("0x{amount_raw:064x}"),
        "blockNumber": hex_qty(block),
        "transactionHash": format!("0x{}", hex::encode(evm::keccak256(tx_label.as_bytes()))),
        "logIndex": hex_qty(log_index),
    })
}

fn log_block(log: &Value) -> i64 {
    i64::from_str_radix(
        log["blockNumber"].as_str().unwrap_or("0x0").trim_start_matches("0x"),
        16,
    )
    .unwrap_or(-1)
}

/// The sync serving core — one JSON-RPC `result` value for one request.
fn serve(ch: &MockChain, req: &Value) -> Value {
    let method = req.get("method").and_then(Value::as_str).unwrap_or("");
    let params = req.get("params").cloned().unwrap_or(Value::Null);
    match method {
        "eth_blockNumber" => json!(hex_qty(ch.tip)),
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
            let matches = |log: &Value| -> bool {
                let bn = log_block(log);
                bn >= from
                    && bn <= to
                    && log["address"].as_str().unwrap_or("").to_ascii_lowercase() == addr
                    && topic_filter.iter().enumerate().all(|(i, f)| {
                        f.is_null()
                            || log["topics"][i].as_str().is_some_and(|t| {
                                t.eq_ignore_ascii_case(f.as_str().unwrap_or(""))
                            })
                    })
            };
            match ch.fork_from {
                Some(f) => {
                    let mut picked: Vec<Value> =
                        ch.logs.iter().filter(|l| matches(l) && log_block(l) < f).cloned().collect();
                    picked
                        .extend(ch.fork_logs.iter().filter(|l| matches(l) && log_block(l) >= f).cloned());
                    json!(picked)
                }
                None => json!(ch.logs.iter().filter(|l| matches(l)).cloned().collect::<Vec<_>>()),
            }
        }
        "eth_getBlockByNumber" => {
            let n = i64::from_str_radix(
                params[0].as_str().unwrap_or("0x0").trim_start_matches("0x"),
                16,
            )
            .unwrap_or(-1);
            if n < 0 || n > ch.tip {
                Value::Null
            } else {
                let (hash, parent) = match ch.fork_from {
                    Some(f) if n >= f => (
                        fork_block_hash(n),
                        if n == f { mock_block_hash(n - 1) } else { fork_block_hash(n - 1) },
                    ),
                    _ => (mock_block_hash(n), mock_block_hash(n - 1)),
                };
                json!({"number": hex_qty(n), "hash": hash, "parentHash": parent})
            }
        }
        _ => Value::Null,
    }
}

async fn spawn_mock(chain: MockShared) -> String {
    async fn rpc_handler(State(chain): State<MockShared>, Json(req): Json<Value>) -> Response {
        enum Action {
            /// HTTP 429 — feed the backoff storm.
            Fail,
            /// Never answer — feed the timeout injection.
            Hang,
            /// Honest JSON-RPC answer.
            Serve(Value),
        }
        // Decide AND serve while the guard is held; the guard is gone before
        // any await point below (a MutexGuard must never cross an .await).
        let action = {
            let mut ch = chain.lock().expect("chain mutex poisoned");
            ch.requests += 1;
            if ch.requests <= ch.fail_first {
                Action::Fail
            } else if ch.requests <= ch.hang_first {
                Action::Hang
            } else {
                Action::Serve(serve(&ch, &req))
            }
        };
        match action {
            Action::Fail => (StatusCode::TOO_MANY_REQUESTS, Json(Value::Null)).into_response(),
            // Never resolves — the client must escape through its own 10 s
            // HTTP timeout while both the lock and the fallback endpoint
            // stay fully serviceable.
            Action::Hang => std::future::pending::<Response>().await,
            Action::Serve(result) => {
                Json(json!({"jsonrpc": "2.0", "id": 1, "result": result})).into_response()
            }
        }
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
    let dir = std::env::temp_dir().join(format!("0x-chaos-{}", uuid_for_test()));
    let cfg = Config {
        env: store_server::Env::Dev,
        bind_addr: "127.0.0.1:0".to_owned(),
        database_url: format!("sqlite://{}/0x.db", dir.display()),
        admin_key: "chaos-test-admin-key-0123456789".to_owned(),
        deposit_address: DEPOSIT.to_owned(),
        r2: R2Config {
            account_id: "chaosaccountid".to_owned(),
            bucket: "0x-chaos-bucket".to_owned(),
            access_key_id: "AKIDCHAOSACCESS".to_owned(),
            secret_access_key: "chaos-secret-access-key-0123456789abcdef".to_owned(),
        },
    };
    AppState::connect(cfg).await.unwrap()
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

async fn add_product(db: &Db, id: &str) {
    db.insert_product(&NewProduct {
        id: id.to_owned(),
        slug: id.to_owned(),
        title: "Chaos Kit".to_owned(),
        price_usdt: 10_000_000,
        r2_key: format!("kits/{id}.zip"),
        created_at: 1_767_225_600,
    })
    .await
    .unwrap();
}

async fn add_order(db: &Db, id: &str, expected: i64) {
    db.insert_order(&NewOrder {
        id: id.to_owned(),
        product_id: "kit".to_owned(),
        email: Some("buyer@example.com".to_owned()),
        expected_amount: expected,
        deposit_address: DEPOSIT.to_owned(),
        session_token: "tok".repeat(16),
        created_at: 1_767_225_600,
        expires_at: i64::MAX / 2,
    })
    .await
    .unwrap();
}

async fn boot_chaos(tip: i64) -> (Arc<AppState>, WorkerEngine, MockShared, String) {
    let app = fresh_app().await;
    add_product(&app.db, "kit").await;
    let chain: MockShared = Arc::new(Mutex::new(MockChain {
        tip,
        logs: Vec::new(),
        fork_logs: Vec::new(),
        fork_from: None,
        fail_first: 0,
        hang_first: 0,
        requests: 0,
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

fn lock(chain: &MockShared) -> std::sync::MutexGuard<'_, MockChain> {
    chain.lock().expect("chain mutex poisoned")
}

// ── chaos 1+2 — the 429 storm ───────────────────────────────────────────────

#[tokio::test]
async fn a_transient_429_burst_is_absorbed_by_the_backoff() {
    let (app, engine, chain, _url) = boot_chaos(150).await;
    add_order(&app.db, "o-429", 10_034_567).await;
    lock(&chain).fail_first = 2; // both endpoints reject round 0
    lock(&chain)
        .logs
        .push(transfer_log_json(150, 0, SENDER, 10_034_567));

    let started = Instant::now();
    let out = engine.scan_once().await;
    let elapsed = started.elapsed();

    assert!(out.scanned, "the burst must be absorbed inside the retry schedule");
    assert_eq!(out.errors, 0, "no swallowed errors — the retry succeeded");
    assert_eq!(out.logs_seen, 1, "the payment decoded once the node answered");
    assert!(
        elapsed >= Duration::from_millis(1_500),
        "the 2 s − 25 % backoff floor must have engaged (elapsed {elapsed:?})"
    );
    assert!(lock(&chain).requests >= 3, "at least one retry round ran");
    assert_eq!(
        app.db.find_order("o-429").await.unwrap().unwrap().status,
        "DETECTED",
        "the pipeline ran untouched by the storm"
    );
}

#[tokio::test]
async fn a_sustained_429_storm_degrades_cleanly_and_recovers() {
    let (app, engine, chain, _url) = boot_chaos(200).await;
    add_order(&app.db, "o-storm", 10_034_567).await;
    lock(&chain).fail_first = usize::MAX; // the whole window is a storm

    let out = engine.scan_once().await;
    assert!(!out.scanned, "nothing scanned while the node rejects everything");
    assert_eq!(out.tip, 0, "no tip was observed");
    assert_eq!(out.errors, 1, "exactly one counted RPC failure");
    assert!(
        get_scanner_state(&app.db, CHAIN_BASE_MAINNET).await.unwrap().is_none(),
        "fail-closed: the cursor never moved on a rejected tick"
    );
    assert!(engine.health().rpc_errors >= 1, "telemetry surfaced the storm");

    // The storm ends — deterministic recovery, zero operator input.
    lock(&chain).fail_first = 0;
    let out = engine.scan_once().await;
    assert!(out.scanned);
    assert_eq!(out.tip, 200);
    assert_eq!(out.errors, 0);
    let cursor = get_scanner_state(&app.db, CHAIN_BASE_MAINNET).await.unwrap().unwrap();
    assert_eq!(cursor.last_scanned_block, 200, "the first-boot window scanned fully");
    let o = app.db.find_order("o-storm").await.unwrap().unwrap();
    assert_eq!(o.status, "PENDING", "no payment existed — nothing mutated");
    assert_eq!(o.paid_amount, None);
}

// ── chaos 3 — timeout injection + endpoint failover ─────────────────────────

#[tokio::test]
async fn a_hanging_primary_fails_over_to_the_fallback() {
    let app = fresh_app().await;
    add_product(&app.db, "kit").await;
    let chain: MockShared = Arc::new(Mutex::new(MockChain {
        tip: 120,
        logs: vec![transfer_log_json(120, 0, SENDER, 10_034_567)],
        fork_logs: Vec::new(),
        fork_from: None,
        fail_first: 0,
        hang_first: 1, // the first request (the tip probe on the primary) hangs
        requests: 0,
    }));
    // Dual endpoints over the SAME hostile chain: the primary eats the hang,
    // the fallback carries every call the primary fails.
    let primary = spawn_mock(Arc::clone(&chain)).await;
    let fallback = spawn_mock(Arc::clone(&chain)).await;
    let rpc = RpcClient::new(&primary, &fallback).unwrap();
    let engine = WorkerEngine::new(
        Arc::clone(&app),
        rpc,
        EngineConfig::for_base_mainnet(DEPOSIT, 3),
    );
    add_order(&app.db, "o-failover", 10_034_567).await;

    let started = Instant::now();
    let out = engine.scan_once().await;
    let elapsed = started.elapsed();

    assert!(out.scanned, "the fallback must carry the tick");
    assert_eq!(out.errors, 0, "the failover is invisible to the pipeline");
    assert_eq!(out.tip, 120, "the tip came from the fallback");
    assert_eq!(out.logs_seen, 1);
    assert!(
        elapsed >= Duration::from_secs(9),
        "the hanging primary must have consumed the 10 s HTTP timeout (elapsed {elapsed:?})"
    );
    assert_eq!(
        app.db.find_order("o-failover").await.unwrap().unwrap().status,
        "DETECTED"
    );
    let cursor = get_scanner_state(&app.db, CHAIN_BASE_MAINNET).await.unwrap().unwrap();
    assert_eq!(cursor.last_scanned_block, 120);
}

// ── chaos 4 — the re-org orphan (never settles) ─────────────────────────────

#[allow(clippy::too_many_lines)]
#[tokio::test]
async fn a_reorg_orphan_never_settles_and_the_fork_re_scans() {
    let (app, engine, chain, _url) = boot_chaos(119).await;
    add_order(&app.db, "o-orphan", 10_034_567).await;

    // Tick 1 — headers stored up to 119, cursor 119.
    let out = engine.scan_once().await;
    assert!(out.scanned);
    assert_eq!(out.reorg_at, None);
    assert_eq!(
        get_scanner_state(&app.db, CHAIN_BASE_MAINNET).await.unwrap().unwrap().last_scanned_block,
        119
    );

    // Tick 2 — the guest pays at block 120; tip 121 → CONFIRMING at depth 1.
    lock(&chain)
        .logs
        .push(transfer_log_json(120, 0, SENDER, 10_034_567));
    lock(&chain).tip = 121;
    let out = engine.scan_once().await;
    assert_eq!(out.logs_seen, 1);
    assert_eq!(out.promotions, 1);
    let o = app.db.find_order("o-orphan").await.unwrap().unwrap();
    assert_eq!(o.status, "CONFIRMING");
    assert_eq!(o.detected_block, Some(120));
    assert_eq!(o.paid_amount, Some(10_034_567));
    assert_eq!(
        get_scanner_state(&app.db, CHAIN_BASE_MAINNET).await.unwrap().unwrap().last_scanned_block,
        121
    );

    // Chaos: a fork rewrites 120..=125 — the tx is ORPHANED (the fork never
    // re-mines it) and the tip races ahead. The cursor already passed 120, so
    // the divergence is first SEEN at the next re-fetched height (122).
    lock(&chain).fork_from = Some(120);
    lock(&chain).tip = 125;

    // Tick 3 — divergence named; the shallow revert from 122 finds nothing yet.
    let out = engine.scan_once().await;
    assert_eq!(out.reorg_at, Some(122), "the divergence must be named");
    assert_eq!(out.settles, 0, "a re-org tick settles nothing");
    assert_eq!(
        get_scanner_state(&app.db, CHAIN_BASE_MAINNET).await.unwrap().unwrap().last_scanned_block,
        121
    );

    // Tick 4 — the node still serves the fork at 122: the fork is deeper than
    // the first revert assumed → the recovery escalates one full scan window
    // (50 blocks) deeper, from 72.
    let out = engine.scan_once().await;
    assert_eq!(out.reorg_at, Some(122), "the deep fork diverges again");
    assert_eq!(
        get_scanner_state(&app.db, CHAIN_BASE_MAINNET).await.unwrap().unwrap().last_scanned_block,
        71,
        "cursor rewound to 72 − 1"
    );
    // The escalation reached the orphaned detection: reverted atomically.
    let o = app.db.find_order("o-orphan").await.unwrap().unwrap();
    assert_eq!(o.status, "PENDING", "the orphaned detection reverted to PENDING");
    assert_eq!(o.paid_amount, None, "the phantom credit rolled back");
    assert_eq!(o.detected_block, None);
    assert!(o.detected_at.is_none());
    assert!(engine.health().reorg_alerts >= 2, "both divergences surfaced");

    // Tick 5 — the fork re-scans end-to-end. The 50-block sliding window caps
    // each tick: 72..=121 first, 122..=125 completes the catch-up next tick.
    let out = engine.scan_once().await;
    assert!(out.scanned);
    assert_eq!(out.reorg_at, None);
    assert_eq!(out.logs_seen, 0, "the orphaned transfer is gone from the fork");
    assert_eq!(
        get_scanner_state(&app.db, CHAIN_BASE_MAINNET).await.unwrap().unwrap().last_scanned_block,
        121,
        "window-capped progress — 72..=121 this tick"
    );
    let out = engine.scan_once().await;
    assert!(out.scanned);
    assert_eq!(out.logs_seen, 0);
    assert_eq!(
        get_scanner_state(&app.db, CHAIN_BASE_MAINNET).await.unwrap().unwrap().last_scanned_block,
        125,
        "the fork is fully re-scanned"
    );

    // The fork's headers truly replaced the canonical ones.
    assert!(
        matches!(
            record_block_header(&app.db, 120, &fork_block_hash(120), &mock_block_hash(119), 9_999)
                .await
                .unwrap(),
            HeaderVerdict::Known
        ),
        "the stored header at 120 must be the FORK hash"
    );
    assert!(
        matches!(
            record_block_header(&app.db, 120, &mock_block_hash(120), &mock_block_hash(119), 9_999)
                .await
                .unwrap(),
            HeaderVerdict::Reorg(120, _)
        ),
        "and the canonical hash is now the divergent one"
    );

    // Far into the future — the orphaned transfer can NEVER settle: the order
    // sits PENDING with zero credited money, waiting like any unpaid order.
    lock(&chain).tip = 200;
    let out = engine.scan_once().await;
    assert_eq!(out.settles, 0);
    assert_eq!(out.awaiting_reconfirm, 0);
    let o = app.db.find_order("o-orphan").await.unwrap().unwrap();
    assert_eq!(o.status, "PENDING");
    assert_eq!(o.paid_amount, None);
    assert!(store_db::pending_outbox(&app.db, 16).await.unwrap().is_empty());
}

// ── chaos 5 — the re-org survivor (re-detected fresh, settles once) ─────────

#[allow(clippy::too_many_lines)]
#[tokio::test]
async fn a_reorg_survivor_is_redetected_fresh_and_settles_once() {
    let (app, engine, chain, _url) = boot_chaos(119).await;
    add_order(&app.db, "o-survive", 10_034_567).await;

    // Canonical detection at 120 → CONFIRMING (tip 121).
    lock(&chain)
        .logs
        .push(transfer_log_json_tx(120, 0, "survive-tx", SENDER, 10_034_567));
    lock(&chain).tip = 121;
    let out = engine.scan_once().await;
    assert_eq!(out.promotions, 1);
    assert_eq!(
        app.db.find_order("o-survive").await.unwrap().unwrap().status,
        "CONFIRMING"
    );

    // The fork rewrites 120..=125 but the tx SURVIVES — re-mined at height 122
    // with the same identity (same hash, same log index, same amount).
    lock(&chain).fork_from = Some(120);
    lock(&chain)
        .fork_logs
        .push(transfer_log_json_tx(122, 0, "survive-tx", SENDER, 10_034_567));
    lock(&chain).tip = 125;

    // Tick 3 — divergence named at 122; the shallow revert finds nothing yet.
    let out = engine.scan_once().await;
    assert_eq!(out.reorg_at, Some(122));
    let o = app.db.find_order("o-survive").await.unwrap().unwrap();
    assert_eq!(o.status, "CONFIRMING", "the detection rides at 120 — below the first revert");

    // Tick 4 — still diverging → escalate one full window deeper (from 72):
    // the orphaned detection at 120 reverts atomically.
    let out = engine.scan_once().await;
    assert_eq!(out.reorg_at, Some(122));
    assert_eq!(
        get_scanner_state(&app.db, CHAIN_BASE_MAINNET).await.unwrap().unwrap().last_scanned_block,
        71
    );
    let o = app.db.find_order("o-survive").await.unwrap().unwrap();
    assert_eq!(o.status, "PENDING", "reverted before the re-scan");
    assert_eq!(o.paid_amount, None, "the orphan credit rolled back");

    // Tick 5 — the canonical re-scan begins. The 50-block sliding window caps
    // each tick: 72..=121 carries no survivor log yet.
    let out = engine.scan_once().await;
    assert!(out.scanned);
    assert_eq!(out.reorg_at, None);
    assert_eq!(out.logs_seen, 0);
    assert_eq!(
        get_scanner_state(&app.db, CHAIN_BASE_MAINNET).await.unwrap().unwrap().last_scanned_block,
        121
    );

    // Tick 6 — the window reaches 122..=125: the survivor is re-observed
    // canonically at 122, consumed FRESH (the orphaned ledger row was rolled
    // back), re-detected at the canonical height, and tip 125 = 122 + depth 3
    // settles it in this very tick.
    let out = engine.scan_once().await;
    assert!(out.scanned);
    assert_eq!(out.reorg_at, None);
    assert_eq!(out.logs_seen, 1, "the surviving transfer decoded once");
    assert_eq!(out.settles, 1, "settled exactly once, at the canonical depth");
    let o = app.db.find_order("o-survive").await.unwrap().unwrap();
    assert_eq!(o.status, "SETTLED");
    assert_eq!(o.detected_block, Some(122), "the confirmation clock restarted at the fork");
    assert_eq!(o.paid_amount, Some(10_034_567), "credited exactly once — zero double-spend");
    let events = pending_outbox(&app.db, 16).await.unwrap();
    assert_eq!(events.len(), 1, "exactly one delivery event");

    // Dispatch once — then hammer the pipeline with a full replay of the fork:
    // nothing claimable matches, nothing settles, nothing re-credits.
    assert_eq!(store_server::worker::dispatch_outbox(&app).await, 1);
    assert_eq!(
        app.db.find_order("o-survive").await.unwrap().unwrap().status,
        "DISPATCHED"
    );
    set_scanner_state(&app.db, CHAIN_BASE_MAINNET, 119, 125, 9_999).await.unwrap();
    let out = engine.scan_once().await;
    assert_eq!(out.settles, 0);
    assert!(out.unmatched >= 1, "the replayed survivor parks — no claimable order");
    let o = app.db.find_order("o-survive").await.unwrap().unwrap();
    assert_eq!(o.paid_amount, Some(10_034_567), "no double credit on replay");
    assert!(pending_outbox(&app.db, 16).await.unwrap().is_empty());
}

// ── chaos 6 — 50-way mutation contention ────────────────────────────────────

fn amount_of(pair: i64) -> i64 {
    1_000 + pair
}

fn pair_tx(pair: i64) -> String {
    format!("0x{}", hex::encode(evm::keccak256(format!("pair-{pair}").as_bytes())))
}

/// 50 concurrent tasks mutate one shared ledger. Proven: every distinct
/// `(tx_hash, log_index)` pair is credited exactly once, replay races are all
/// rejected, exactly one settle wins, the publish/cursor storms stay
/// consistent, and nothing deadlocks inside a generous time budget.
#[allow(clippy::too_many_lines)]
#[tokio::test]
async fn fifty_way_contention_never_double_spends_or_deadlocks() {
    let app = fresh_app().await;
    add_product(&app.db, "kit").await;
    app.db
        .insert_order(&NewOrder {
            id: "o-race".to_owned(),
            product_id: "kit".to_owned(),
            email: Some("buyer@example.com".to_owned()),
            expected_amount: 5_000_000_000, // far above every credit — no gate fire
            deposit_address: DEPOSIT.to_owned(),
            session_token: "tok".repeat(16),
            created_at: 1_767_225_600,
            expires_at: i64::MAX / 2,
        })
        .await
        .unwrap();

    // Phase A — 50 tasks × 24 distinct pairs = 1,200 atomic consumes against
    // ONE shared PENDING order, all racing the same write lock.
    let total: i64 = (0..1_200).map(amount_of).sum();
    let consumed = Arc::new(AtomicU64::new(0));
    let rejected = Arc::new(AtomicU64::new(0));
    tokio::time::timeout(Duration::from_secs(120), async {
        let mut handles = Vec::new();
        for t in 0..50_i64 {
            let db = app.db.clone();
            let consumed = Arc::clone(&consumed);
            let rejected = Arc::clone(&rejected);
            handles.push(tokio::spawn(async move {
                for k in 0..24_i64 {
                    let pair = t * 24 + k;
                    match consume_and_accumulate(
                        &db,
                        &pair_tx(pair),
                        pair % 7,
                        "o-race",
                        amount_of(pair),
                        100 + pair,
                        1_000,
                    )
                    .await
                    {
                        Ok(ConsumeVerdict::Consumed) => {
                            consumed.fetch_add(1, Ordering::Relaxed);
                        }
                        Ok(_) => {
                            rejected.fetch_add(1, Ordering::Relaxed);
                        }
                        Err(e) => {
                            panic!("contention produced a DB error — BEGIN IMMEDIATE broken: {e}")
                        }
                    }
                }
            }));
        }
        for h in handles {
            h.await.expect("task panicked");
        }
    })
    .await
    .expect("Phase A deadlock / starvation — the 120 s budget expired");

    assert_eq!(consumed.load(Ordering::Relaxed), 1_200, "every distinct pair consumed");
    assert_eq!(rejected.load(Ordering::Relaxed), 0, "no legitimate consume was rejected");
    let o = app.db.find_order("o-race").await.unwrap().unwrap();
    assert_eq!(o.status, "PENDING", "accumulation never flips the stage");
    assert_eq!(
        o.paid_amount,
        Some(total),
        "every micro credited exactly once — zero double-spend, zero loss"
    );

    // Phase B — all 50 tasks race THE SAME 50 pairs: 2,500 attempts, every one
    // a replay the PK guard must reject without moving the money.
    consumed.store(0, Ordering::Relaxed);
    rejected.store(0, Ordering::Relaxed);
    tokio::time::timeout(Duration::from_secs(120), async {
        let mut handles = Vec::new();
        for _ in 0..50_i64 {
            let db = app.db.clone();
            let consumed = Arc::clone(&consumed);
            let rejected = Arc::clone(&rejected);
            handles.push(tokio::spawn(async move {
                for pair in 0..50_i64 {
                    match consume_and_accumulate(
                        &db,
                        &pair_tx(pair),
                        pair % 7,
                        "o-race",
                        amount_of(pair),
                        100 + pair,
                        2_000,
                    )
                    .await
                    {
                        Ok(ConsumeVerdict::AlreadyConsumed) => {
                            rejected.fetch_add(1, Ordering::Relaxed);
                        }
                        Ok(ConsumeVerdict::Consumed) => {
                            consumed.fetch_add(1, Ordering::Relaxed);
                        }
                        Ok(_) => {}
                        Err(e) => panic!("replay race produced a DB error: {e}"),
                    }
                }
            }));
        }
        for h in handles {
            h.await.expect("task panicked");
        }
    })
    .await
    .expect("Phase B deadlock / starvation");

    assert_eq!(consumed.load(Ordering::Relaxed), 0, "no replay may re-consume");
    assert_eq!(rejected.load(Ordering::Relaxed), 2_500, "every replay rejected, by race");
    let o = app.db.find_order("o-race").await.unwrap().unwrap();
    assert_eq!(o.paid_amount, Some(total), "paid_amount frozen under replay storms");

    // Phase C — 50 concurrent settles of one order: exactly one winner, one
    // outbox event, forty-nine clean no-ops.
    assert!(
        promote_accumulated(&app.db, "o-race", &pair_tx(9_999), 300, 3_000).await.unwrap(),
        "the gate-passing order must promote"
    );
    let wins = Arc::new(AtomicU64::new(0));
    let payload = json!({
        "order_id": "o-race",
        "product_id": "kit",
        "email": "buyer@example.com",
        "r2_key": "kits/kit.zip",
        "amount_micro": total,
        "tx_hash": pair_tx(9_999),
    });
    tokio::time::timeout(Duration::from_secs(120), async {
        let mut handles = Vec::new();
        for _ in 0..50_i64 {
            let db = app.db.clone();
            let wins = Arc::clone(&wins);
            let payload = payload.clone();
            handles.push(tokio::spawn(async move {
                match settle_in_flight(&db, "o-race", &payload, 4_000).await {
                    Ok(true) => {
                        wins.fetch_add(1, Ordering::Relaxed);
                    }
                    Ok(false) => {}
                    Err(e) => panic!("settle race produced a DB error: {e}"),
                }
            }));
        }
        for h in handles {
            h.await.expect("task panicked");
        }
    })
    .await
    .expect("Phase C deadlock / starvation");

    assert_eq!(wins.load(Ordering::Relaxed), 1, "exactly one settle won the race");
    let events = pending_outbox(&app.db, 16).await.unwrap();
    assert_eq!(events.len(), 1, "exactly one delivery event, never two");
    let event_id = events[0].id;

    // Phase D — cursor storm (50 tasks × distinct upserts) + publish storm
    // (50 tasks racing to mark the same event). Both stay consistent.
    tokio::time::timeout(Duration::from_secs(120), async {
        let mut handles = Vec::new();
        for t in 0..50_i64 {
            let db = app.db.clone();
            handles.push(tokio::spawn(async move {
                set_scanner_state(&db, CHAIN_BASE_MAINNET, 500 + t * 10, 900 + t * 10, 5_000)
                    .await
                    .expect("cursor upsert failed under contention");
            }));
        }
        for h in handles {
            h.await.expect("task panicked");
        }
        let cursor = get_scanner_state(&app.db, CHAIN_BASE_MAINNET).await.unwrap().unwrap();
        assert!(
            (500..=990).contains(&cursor.last_scanned_block) && cursor.last_scanned_block % 10 == 0,
            "the final cursor must be exactly one of the written values, got {}",
            cursor.last_scanned_block
        );
        assert_eq!(cursor.tip_block, cursor.last_scanned_block + 400);

        let mut handles = Vec::new();
        for _ in 0..50_i64 {
            let db = app.db.clone();
            handles.push(tokio::spawn(async move {
                mark_outbox_published(&db, &[event_id])
                    .await
                    .expect("publish race failed")
            }));
        }
        let mut published = 0_u64;
        for h in handles {
            published += h.await.expect("task panicked");
        }
        assert_eq!(published, 1, "the event is published exactly once");
        assert!(pending_outbox(&app.db, 16).await.unwrap().is_empty());
    })
    .await
    .expect("Phase D deadlock / starvation");

    // The full ledger stays coherent after everything attacked it at once.
    assert_eq!(
        consume_and_detect(&app.db, &pair_tx(0), 0, "o-race", 1, 999, 6_000).await.unwrap(),
        ConsumeVerdict::AlreadyConsumed,
        "the guard still holds after the storm"
    );
    let reverted = revert_orphaned_segment(&app.db, i64::MAX).await.unwrap(); // no-op smoke
    assert_eq!(
        (reverted.headers, reverted.pairs, reverted.detections),
        (0, 0, 0),
        "nothing above i64::MAX exists to revert"
    );
    assert_eq!(
        app.db.find_order("o-race").await.unwrap().unwrap().paid_amount,
        Some(total)
    );
}
