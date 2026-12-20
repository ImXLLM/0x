# 0x — digital goods store (Rust Steel Core)

Step 1 laid the **20% money-and-delivery kernel**; Step 2 wired the **50%
autonomous Zero-HITL pipeline**; Step 3 mounted the **70% hardened surface**:
the engine now has a real face — an embedded guest storefront with live EIP-681
QR payments and a Founder Flight Deck — served by the api binary itself.
Rust-only backend, zero Node/NPM, zero cloud SDKs, zero web3 crates.

Golden primitives are transplanted from [`ImXLLM/OneRing`](https://github.com/ImXLLM/OneRing)
(commit `51a8e8fe`) with their reference vectors intact.

## The purchase loop (all of it, now autonomous)

```
GET  /                        the storefront itself — embedded in the api binary
                              (dark storefront, floating-cent checkout, live QR)
POST /api/admin/products   admin seeds the catalog (X-0X-Key, constant-time)
POST /api/orders           guest checkout → order UUID + session token
                           + unique floating-cent amount (price + $0.01..$0.25)
                           + EIP-55 validated deposit address
worker (every 3 s)         scans Base (8453) USDT Transfer logs → deposit addr,
                           decodes topics natively (no ethers/alloy), matches the
                           floating-cent amount, consumes it double-spend-safe
                           PENDING → DETECTED → CONFIRMING → SETTLED (3 blocks)
GET  /api/orders/{id}      guest polls every 3 s (storefront does it live);
                           when SETTLED/DISPATCHED → presigned R2 GET, ≤ 300 s
worker                     drains the outbox → presigned delivery → DISPATCHED
worker (every 60 s)        janitor: expired PENDING → EXPIRED (auto-revival
                           on payment within 24 h)
GET  /admin                Founder Flight Deck: revenue, order stream,
                           scanner telemetry, product registration
GET  /api/admin/stats      the deck's backbone — settled volume, active
                           pipeline, worker heartbeat verdict (OK/STALE/NEVER)
POST /api/dev/mock-settle  dev-only simulation still available for smoke tests
```

Payment matching: the per-order cent-level jitter makes every on-chain USDT
amount uniquely identify its order (mobile wallets cannot type 6 decimals).
Settlement accepts `paid ≥ expected − 5¢` (spec 9B tolerance); under-tolerance
transfers accumulate as partial credits until the gate is crossed; overpayment
beyond every expectation is a tip. Replayed `(tx_hash, log_index)` pairs are
rejected by the `consumed_txs` primary key — atomically with the state flip.
A header-chain divergence halts the scanner fail-closed (re-org alarm).

## Layout

```
crates/store_money      Precise i128 decimal engine · micro-USDT wire math
                        · floating-cent jitter · spec-9B gate · EVM/EIP-55
                        · ERC-20 Transfer log decoder (proven topic0)
crates/store_db         sqlx/SQLite WAL kernel · BEGIN IMMEDIATE mutations
                        · transactional outbox · migrations 0001–0005
                        · scanner cursor + tip heartbeat · consumed_txs guard
                        · header chain
crates/store_storage    AWS SigV4 GET presigner for Cloudflare R2
                        (sha2 + hmac — no aws-sdk-s3) · 300 s hard cap
crates/store_server     Axum 0.8 router · embedded web surface (include_bytes!)
                        · resilient dual-endpoint JSON-RPC · autonomous
                        settlement engine · hardening middleware · bin/api ·
                        bin/worker
apps/web                the embedded frontend source: storefront, Founder
                        Flight Deck, zero-dependency QR engine (qr.src.js →
                        minified qr.js, decode-proven) — Zero-NPM doctrine
```

## Quick start

```bash
cp .env.example .env          # fill in the 12 variables (the ceiling, exactly)
cargo run --release -p store_server --bin api      # HTTP surface + embedded web
cargo run --release -p store_server --bin worker   # autonomous settlement engine
# open http://localhost:8080/        (storefront)
# open http://localhost:8080/admin   (Founder Flight Deck)
```

```bash
cargo clippy --workspace --all-targets -- -D warnings   # seal gate
cargo test --workspace                                  # 75 tests
```

## Environment contract — 12 variables (the ceiling, exactly)

| Variable | Purpose |
|---|---|
| `0X_ENV` | `dev` / `prod` — dev routes `/api/dev/mock-settle`, dev CORS `localhost:3000` |
| `0X_BIND_ADDR` | api TCP bind |
| `0X_DATABASE_URL` | `sqlite:` file URL (4B: `postgres://` later) |
| `0X_ADMIN_KEY` | `X-0X-Key` capability, ≥ 16 chars |
| `0X_DEPOSIT_ADDRESS` | USDT deposit address, EIP-55 validated at boot |
| `0X_R2_ACCOUNT_ID` | Cloudflare account id |
| `0X_R2_BUCKET` | delivery bucket |
| `0X_R2_ACCESS_KEY_ID` | R2 S3-API key id |
| `0X_R2_SECRET_ACCESS_KEY` | R2 S3-API secret |
| `0X_RPC_URL_PRIMARY` | Base Mainnet JSON-RPC (e.g. `https://mainnet.base.org`) |
| `0X_RPC_URL_FALLBACK` | independent failover endpoint |
| `0X_CONFIRMATION_DEPTH` | blocks before settlement (default 3, 1..=64) |

Step-2 ledger: `0X_ORDER_TTL_SECS` → product constant (1800 s);
`0X_CORS_ORIGIN` → dev-mode hardcode. **Step-3 ledger: +0** — the entire web
surface is `include_bytes!`-embedded and every new endpoint reuses the
existing contract; the ceiling holds at exactly 12. Bootstrap is strictly
fail-closed: any missing/invalid variable aborts startup with the complete
list (exit 2). Secrets are redacted from `Debug` output.

## Guarantees

- `#![forbid(unsafe_code)]` in every crate — audited via `Cargo.toml` lints
- release profile: `lto = "thin"`, `codegen-units = 1`, `panic = "abort"`,
  `strip = true`, `overflow-checks = true`
- crypto is battle-tested only: `tiny-keccak`, `sha2`, `hmac` — nothing rolled
  by hand; the ERC-20 topic0 constant is *proven* by our own keccak in tests
- no web3/ethers/alloy crates — JSON-RPC and event logs are decoded natively;
  the only Step-2 dependency addition is `reqwest` (pure-Rust rustls TLS)
- clippy `all deny + pedantic warn`, sealed with `-D warnings`
- money is `i64` micro-USDT end-to-end; floats are structurally absent
- admin/order-token comparisons are constant-time; session mismatch and
  missing order return the same 404 (no existence leak)
- presign expiry is hard-capped at exactly 300 s inside the engine
- portable SQL (TEXT/BIGINT/BOOLEAN) + sqlx migrations — Decision 4B keeps the
  PostgreSQL switch mechanical, not architectural

## Security posture (Step 3)

The Step-3 hardening wall — every response carries: `Content-Security-Policy`
(`default-src 'self'; script-src 'self'; style-src 'self'; img-src 'self'
data:; connect-src 'self'` — no inline script, no inline style, no CDN),
`X-Frame-Options: DENY`, `X-Content-Type-Options: nosniff`,
`Referrer-Policy: no-referrer`. Static serving is a whitelist (no filesystem,
no traversal). The public catalog projects only `slug/title/price`; the admin
order stream never ships the guest `session_token`; the founder key lives in
`sessionStorage` and rides only the constant-time `X-0X-Key` header; the deck
holds read-only R2 power (Decision 5A, least privilege).

Step-2 deliberate scope cuts, still listed honestly: no rate limiting yet,
single admin key, no TLS termination (reverse-proxy territory), re-org
handling halts and alarms rather than auto-rewriting consumed state, outbox
delivery is at-least-once (re-dispatch after a worker crash is possible,
duplicates are harmless for link delivery), and the RPC retry schedule yields
after two rounds per tick rather than blocking the loop for the full 30 s tail.

See `docs/STEP1_REPORT.md` (Steel Core), `docs/STEP2_REPORT.md` (Autonomous
Engine) and `docs/STEP3_REPORT.md` (Hardened Surface) for the full Layer-2
execution reports.
