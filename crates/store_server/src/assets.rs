//! The embedded web surface — `include_bytes!` compile-time embedding, the
//! Zero-NPM doctrine: no node, no vite, no build step, no CDN. The api binary
//! IS the website; the bytes below are the complete frontend.
//!
//! Files live at the workspace root under `apps/web/` (path is relative to
//! this source file: `crates/store_server/src/` → repo root is three up).

#![forbid(unsafe_code)]

/// Guest storefront (`GET /`).
pub const INDEX_HTML: &[u8] = include_bytes!("../../../apps/web/index.html");

/// Founder Flight Deck (`GET /admin`).
pub const ADMIN_HTML: &[u8] = include_bytes!("../../../apps/web/admin.html");

/// Shared design system (both pages).
pub const STYLES_CSS: &[u8] = include_bytes!("../../../apps/web/styles.css");

/// Storefront logic (catalog, checkout modal, 3 s live status, countdown).
pub const APP_JS: &[u8] = include_bytes!("../../../apps/web/app.js");

/// Zero-dependency QR engine — byte-mode encoder, versions 1–10, EC L/M,
/// EIP-681 payment payloads, SVG renderer. Proven by decode round-trip.
pub const QR_JS: &[u8] = include_bytes!("../../../apps/web/qr.js");

/// Founder deck logic (key gate, product manager, order stream, telemetry).
pub const ADMIN_JS: &[u8] = include_bytes!("../../../apps/web/admin.js");
