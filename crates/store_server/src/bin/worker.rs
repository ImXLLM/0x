#![forbid(unsafe_code)]
//! `0x worker` — the outbox drainer: expires stale orders and dispatches
//! `ORDER_SETTLED` events into presigned delivery lines. Exit code 2 = env violation.

use std::time::Duration;
use store_server::{worker, AppState, Config};

#[tokio::main]
async fn main() {
    let cfg = match Config::from_env() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("0x worker bootstrap failed: {e}");
            std::process::exit(2);
        }
    };
    let env_label = cfg.env.as_str();
    let state = match AppState::connect(cfg).await {
        Ok(s) => s,
        Err(e) => {
            eprintln!("0x worker bootstrap failed: {e}");
            std::process::exit(2);
        }
    };
    println!("0x worker started (env={env_label}, tick={}s)", worker::TICK_SECS);

    let mut ticker = tokio::time::interval(Duration::from_secs(worker::TICK_SECS));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                println!("0x worker: SIGINT — stopping");
                break;
            }
            _ = ticker.tick() => worker::run_tick(&state).await,
        }
    }
    println!("0x worker stopped cleanly");
}
