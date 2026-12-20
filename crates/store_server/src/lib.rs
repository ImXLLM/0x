#![forbid(unsafe_code)]
//! `store_server` — the 0x Step-3 surface.
//!
//!  * [`config`] — the strict fail-closed environment contract (12 variables, the ceiling);
//!  * [`assets`] — the embedded web surface (`include_bytes!`, Zero-NPM doctrine);
//!  * [`rpc`] — the resilient dual-endpoint JSON-RPC listener transport
//!    (Base Mainnet, native hex decoding, jittered exponential backoff);
//!  * [`state`] — config + WAL persistence kernel + R2 presigner, booted as one unit;
//!  * [`routes`] — the Axum 0.8 router: embedded storefront + Founder Flight Deck,
//!    guest checkout, live order status, admin read APIs + stats telemetry,
//!    hardening middleware (CSP / anti-framing / nosniff / no-referrer);
//!  * [`worker`] — the autonomous Zero-HITL engine: Base-chain scanner,
//!    6-state settlement machine, anti-double-spend guard, janitor, outbox
//!    dispatch into presigned delivery lines;
//!  * [`util`] — clock, constant-time equality, input shape validators.
//!
//! Binary entry points: `src/bin/api.rs` (HTTP + web surface) and
//! `src/bin/worker.rs` (the autonomous settlement pipeline).

pub mod assets;
pub mod config;
pub mod error;
pub mod routes;
pub mod rpc;
pub mod state;
pub mod util;
pub mod worker;

pub use config::{BootError, Config, Env};
pub use error::ApiError;
pub use routes::build_router;
pub use rpc::{RpcClient, RpcConfig};
pub use state::AppState;
