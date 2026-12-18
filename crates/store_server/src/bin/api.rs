#![forbid(unsafe_code)]
//! `0x api` — fail-closed bootstrap, Axum 0.8 serve with graceful shutdown.
//!
//! Exit codes: 2 = environment contract violation, 3 = bind failure,
//! 4 = runtime server error.

use store_server::{build_router, AppState, Config};

#[tokio::main]
async fn main() {
    let cfg = match Config::from_env() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("0x api bootstrap failed: {e}");
            std::process::exit(2);
        }
    };
    let state = match AppState::connect(cfg).await {
        Ok(s) => s,
        Err(e) => {
            eprintln!("0x api bootstrap failed: {e}");
            std::process::exit(2);
        }
    };
    let app = build_router(state.clone());
    let listener = match tokio::net::TcpListener::bind(&state.cfg.bind_addr).await {
        Ok(l) => l,
        Err(e) => {
            eprintln!("0x api cannot bind {}: {e}", state.cfg.bind_addr);
            std::process::exit(3);
        }
    };
    println!(
        "0x api listening on {} (env={})",
        state.cfg.bind_addr,
        state.cfg.env.as_str()
    );
    if let Err(e) = axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await
    {
        eprintln!("0x api server error: {e}");
        std::process::exit(4);
    }
    println!("0x api shut down cleanly");
}

async fn shutdown_signal() {
    let _ = tokio::signal::ctrl_c().await;
    println!("0x api: SIGINT — draining connections");
}
