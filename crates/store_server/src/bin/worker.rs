#![forbid(unsafe_code)]
//! `0x worker` — the autonomous Zero-HITL settlement engine.
//!
//! Loop anatomy (Step-2 directive):
//!  * **3 s scan tick** — cursor-based Base-Mainnet scanner (50-block sliding
//!    window), deterministic matching ladder, anti-double-spend consumption,
//!    confirmation-depth settlement, outbox dispatch into presigned delivery;
//!  * **60 s janitor** — expired `PENDING` orders sweep to `EXPIRED`;
//!  * **telemetry** — one structured health line per tick: tip, cursor, stage
//!    counters, and every failure class the engine can hit.
//!
//! Exit code 2 = environment contract violation (12-variable shared contract
//! plus the worker's `0X_RPC_URL_PRIMARY` / `0X_RPC_URL_FALLBACK` /
//! `0X_CONFIRMATION_DEPTH`).

use std::time::Duration;

use store_server::rpc::{RpcClient, RpcConfig};
use store_server::worker::{EngineConfig, WorkerEngine};
use store_server::{AppState, Config};

#[tokio::main]
async fn main() {
    let cfg = match Config::from_env() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("0x worker bootstrap failed: {e}");
            std::process::exit(2);
        }
    };
    let rpc_cfg = match RpcConfig::from_env() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("0x worker bootstrap failed: {e}");
            std::process::exit(2);
        }
    };
    let state = match AppState::connect(cfg).await {
        Ok(s) => s,
        Err(e) => {
            eprintln!("0x worker bootstrap failed: {e}");
            std::process::exit(2);
        }
    };
    let rpc = match RpcClient::new(&rpc_cfg.primary, &rpc_cfg.fallback) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("0x worker bootstrap failed: {e}");
            std::process::exit(2);
        }
    };
    let engine = WorkerEngine::new(
        state.clone(),
        rpc,
        EngineConfig::for_base_mainnet(&state.cfg.deposit_address, rpc_cfg.confirmation_depth),
    );

    println!(
        "0x worker started (env={}, scan={}s janitor={}s window={} blocks depth={} blocks)",
        state.cfg.env.as_str(),
        store_server::worker::TICK_SECS,
        store_server::worker::JANITOR_SECS,
        store_server::worker::SCAN_WINDOW_BLOCKS,
        rpc_cfg.confirmation_depth
    );
    println!(
        "0x worker chain=Base(8453) usdt={} deposit={}",
        store_server::rpc::BASE_USDT_CONTRACT,
        state.cfg.deposit_address
    );

    let mut ticker = tokio::time::interval(Duration::from_secs(store_server::worker::TICK_SECS));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut last_janitor = tokio::time::Instant::now() - Duration::from_secs(store_server::worker::JANITOR_SECS);

    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                println!("0x worker: SIGINT — stopping");
                break;
            }
            _ = ticker.tick() => {
                // The autonomous pipeline: scan → consume → confirm → settle.
                let outcome = engine.scan_once().await;
                // Delivery of what settled (and DISPATCHED flip afterwards).
                let delivered = store_server::worker::dispatch_outbox(&state).await;
                // The janitor runs on its own 60 s cadence inside the 3 s loop.
                if last_janitor.elapsed() >= Duration::from_secs(store_server::worker::JANITOR_SECS) {
                    engine.janitor_sweep().await;
                    last_janitor = tokio::time::Instant::now();
                }
                engine.refresh_stage_counts().await;
                let h = engine.health();
                println!(
                    "[tick] scanned={} range={}..={} logs={} settles={} delivered={} reorg={:?} | {}",
                    outcome.scanned, outcome.from, outcome.to, outcome.logs_seen,
                    outcome.settles, delivered, outcome.reorg_at,
                    h.snapshot_line()
                );
            }
        }
    }
    println!("0x worker stopped cleanly");
}
