# 0x — Step 3 · 70% Hardened Surface · Layer-2 Execution Report

**Directive**: `HMAA-LAYER-2-EXECUTION` / `0X-EXEC-STEP-3-70PCT`
**Base commit**: `8f729fc` (sealed Step-2 Autonomous Engine, landed on `main`)
**Decision lock**: `1A - 2A - 3A - 4A - 5A` (Zero-NPM · smart polling · client QR ·
sessionStorage key · direct R2 keys)
**Status**: **SEALED — clippy `-D warnings` clean · 75/75 tests green · release
binaries build · live runtime smoke 22/22 · browser-verified end-to-end**

## 1. What was built

| Step | Task | Delivered |
|---|---|---|
| 1/5 | ADMIN_API_EXPANSION_AND_SERVER_EMBED | `assets.rs` — the whole frontend embedded via `include_bytes!` (no rust-embed crate, no build step); `GET /api/admin/products`, `GET /api/admin/orders` (last 50), `GET /api/admin/stats` (revenue, order stages, worker heartbeat verdict); public `GET /api/products` (strict projection — no `r2_key`, no ids); fallback routing `GET /` → storefront, `GET /admin` → deck, `GET /static/{file}` → whitelist-only assets with strict MIME |
| 2/5 | GUEST_CHECKOUT_UI | `index.html` + `app.js`: dark storefront, dynamic catalog cards, checkout modal (optional email), exact floating-cent display with the micro-USDT identity note, address + one-click copy, **countdown derived from the server's `expires_at` with response-`Date`-header clock-skew correction (zero hardcoded TTL)**, live 5-stage status ladder via 3 s polling stopped on terminal states, presigned download with 300 s freshness note |
| 3/5 | ZERO_DEP_QR_ENGINE | `qr.js`: full byte-mode QR encoder, versions 1–10, EC L/M, 8-mask penalty search, SVG renderer — **6,111 bytes shipped** (readable source `qr.src.js`, deterministic local minifier `scripts/minify_qr.py`, zero npm). Payload: `ethereum:0xfde4C96c8593536E31F229EA8f37b2ADa2699bb2@8453/transfer?address=<deposit>&uint256=<expected_amount>` with a wallet/raw-address toggle |
| 4/5 | FOUNDER_FLIGHT_DECK | `admin.html` + `admin.js`: key gate validating against `/api/admin/stats` (sessionStorage, dies with the tab), KPI cards (settled revenue, settled orders, active pipeline, catalog), Base scanner telemetry (cursor, tip, **block lag = tip − cursor**, heartbeat age, `OK/STALE/NEVER` verdict), product registration by R2 object key, last-50 order stream with basescan.org links and exact micro→decimal rendering |
| 5/5 | SECURITY_HARDENING_AND_SEAL | hardening middleware on **every** response: CSP `default-src 'self'; script-src 'self'; style-src 'self'; img-src 'self' data:; connect-src 'self'`, `X-Frame-Options: DENY`, `X-Content-Type-Options: nosniff`, `Referrer-Policy: no-referrer`; 15-test integration suite `tests/step3_surface.rs`; `STEP3_REPORT.md` (this file) |

## 2. The empirical gates (PASS/FAIL, evidence-first)

| Gate | Result | Evidence |
|---|---|---|
| `cargo clippy --workspace --all-targets -- -D warnings` | **PASS** | zero diagnostics |
| `cargo test --workspace` | **PASS — 75 passed / 0 failed** (floor was ≥ 70) | 15 new Step-3 integration tests + the sealed Step-1/2 suites |
| QR decode round-trip | **PASS — 6/6 payloads, two independent decoders** (OpenCV + zbar/pyzbar), byte-for-byte | `scripts/qr_roundtrip.mjs` + `scripts/qr_decode_check.py` — v1 short, v2 address, EIP-681 typical/big, exact v10/M capacity (213 B), M→L fallback (230 B); over-capacity (272 B) correctly throws |
| QR size contract | **PASS — 6,111 B < 6 KB shipped** | `wc -c apps/web/qr.js` |
| Release footprint | **PASS — api 3.94 MB · worker 5.70 MB** (Step 2: 3.85 / 5.70 — the whole frontend cost ≈ 90 KB) | `cargo build --release` |
| Live runtime smoke | **PASS — 22/22** on the real release `api` binary over HTTP: assets, MIME, headers, admin gates (401/401/200), product create, catalog projection (r2_key hidden), guest order lifecycle | `scripts/runtime_smoke_step3.sh` |
| Browser verification | **PASS** | real Chrome (agent-browser): storefront renders, checkout modal opens, order created, **QR SVG rendered live by the embedded engine**, deck unlocked via key gate, KPIs + order stream live; two layout defects caught and fixed during verification (fixed-table CSS) |

## 3. The QR engine — proven, not trusted

Two defects were caught **by the decode gate** during construction, exactly the
failure mode the doctrine exists for:

1. **Char-count width bug** — the count field was initially pushed with the full
   header width (12 bits) instead of 8, shifting every data bit by 4. Symptom:
   decoders read `mode=byte, count=0`. Fixed by splitting `headBits` (12/20)
   from `countBits` (8/16).
2. **Alignment table typo** — version 10 was tabulated `[6, 28, 52]`; the ISO
   formula yields `[6, 28, 50]`. Verified programmatically for v2–v10 against
   the formula, then proven by decode.

Tables are ISO/IEC 18004 facts cross-checked against the MIT-licensed
`qrcodegen` reference; the shipped minified file re-passes the full gate.

## 4. Pinned chain facts (sealing test in the suite)

- **Canonical Base USDT**: `0xfde4C96c8593536E31F229EA8f37b2ADa2699bb2` (6 decimals) —
  the same token whose Transfer logs the Step-2 engine watches. The QR payload
  references exactly this contract; `payment_qr_surface_pins_the_canonical_base_usdt`
  seals it at the binary level.
- **Note on the directive text**: the Step-3 directive's example payload showed
  `0x833589fCD6eDb6E08f4c7C32D4f71b54bdA02913` — that is **USDC** on Base. A QR
  encoding that contract would make wallets prompt a USDC transfer the scanner
  can never see. The build uses the pinned USDT contract (the Step-2 sealed
  fact) and flags this substitution here, explicitly.

## 5. Capability hygiene (what never leaves the server)

- Public catalog: `slug`, `title`, `price_usdt`, `price_usdt_display` — no
  `r2_key`, no product UUIDs (test-enforced).
- Admin order stream: `session_token` is **never** serialized — even the
  founder's browser cannot receive a guest capability (test-enforced).
- Admin auth: constant-time `X-0X-Key`, checked before any body validation;
  401 shapes distinguish missing vs invalid without leaking anything else.
- Scanner health: the worker is a separate process — the api judges it purely
  from the durable `scanner_state` heartbeat (updated every 3 s tick; > 60 s →
  `STALE`, never written → `NEVER`).

## 6. Schema delta

`migrations/0005_telemetry.sql` — one line: `scanner_state` gains
`tip_block INTEGER NOT NULL DEFAULT 0`. The worker writes it every tick; the
cursor write doubles as the worker's durable heartbeat. Fresh databases apply
0001→0005; existing Step-2 databases ALTER in place. No other schema change;
`expires_at` was already the countdown source of truth.

## 7. Browser compatibility

Baseline: evergreen browsers with ES2021 numeric-separator support —
Chrome/Edge 79+, Firefox 74+, Safari 13.1+. Plain scripts (no modules), no
`eval`, no optional chaining, no inline styles (CSP-clean by construction).
`navigator.clipboard` requires a secure context (HTTPS or localhost) — the
copy button degrades silently where unavailable. No external fonts, CDNs, or
requests of any kind: `connect-src 'self'` is the whole network policy.

## 8. Honest scope notes

- The dev storefront's mock-settle button was retired from the UI: the Step-3
  storefront is the real guest surface; `/api/dev/mock-settle` remains an API-only
  dev tool (prod never registers it).
- The deck polls every 5 s (stats + orders + products in parallel); there is no
  push channel by design (Decision 2A).
- `sessionStorage` exposes the admin key to XSS in principle; the strict CSP
  (no inline script, self-only sources) is the mitigation, same trade-off the
  directive's Decision 4A chose.
- The floating-cent `uint256` in the EIP-681 URI is the raw micro-USDT integer —
  wallet UIs round to 6 decimals by nature, which is exactly the identity the
  engine matches.
