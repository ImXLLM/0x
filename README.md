# 0x — digital goods store (Rust Steel Core)

Step 1 of the 0x rebuild: the **20% money-and-delivery kernel** that everything
else hangs off. Rust-only backend, static web surface, zero cloud SDKs.

Golden primitives are transplanted from [`ImXLLM/OneRing`](https://github.com/ImXLLM/OneRing)
(commit `51a8e8fe`) with their reference vectors intact.

## The purchase loop (all of it)

```
POST /api/admin/products   admin seeds the catalog (X-0X-Key, constant-time)
POST /api/orders           guest checkout → order UUID + session token
                           + unique floating-cent amount (price + $0.01..$0.25)
                           + EIP-55 validated deposit address
GET  /api/orders/{id}      guest polls (?session=… or X-Session-Token)
POST /api/dev/mock-settle  dev-only: simulates on-chain confirmation
                           (Step 2 replaces this with real chain verification)
GET  /api/orders/{id}      when SETTLED → presigned R2 GET URL, ≤ 300 s
worker                     drains the transactional outbox → delivery lines
```

Payment matching: the per-order cent-level jitter makes every on-chain USDT
amount uniquely identify its order (mobile wallets cannot type 6 decimals).
Settlement accepts `paid ≥ expected − 5¢` (spec 9B tolerance); overpayment is
a tip.

## Layout

```
crates/store_money      Precise i128 decimal engine · micro-USDT wire math
                        · floating-cent jitter · spec-9B gate · EVM/EIP-55
crates/store_db         sqlx/SQLite WAL kernel · BEGIN IMMEDIATE mutations
                        · transactional outbox · migrations 0001–0003
crates/store_storage    AWS SigV4 GET presigner for Cloudflare R2
                        (sha2 + hmac — no aws-sdk-s3) · 300 s hard cap
crates/store_server     Axum 0.8 router · fail-closed env contract
                        · bin/api · bin/worker
apps/web                dependency-free static checkout client
```

## Quick start

```bash
cp .env.example .env          # fill in the 11 variables
cargo run --release -p store_server --bin api      # HTTP surface
cargo run --release -p store_server --bin worker   # outbox drainer
cd apps/web && python3 -m http.server 3000         # static client (dev)
```

```bash
cargo clippy --workspace --all-targets -- -D warnings   # seal gate
cargo test --workspace                                  # 38 tests
```

## Environment contract — 11 variables (max 12)

| Variable | Purpose |
|---|---|
| `0X_ENV` | `dev` / `prod` — dev routes `/api/dev/mock-settle` |
| `0X_BIND_ADDR` | api TCP bind |
| `0X_DATABASE_URL` | `sqlite:` file URL (4B: `postgres://` later) |
| `0X_ADMIN_KEY` | `X-0X-Key` capability, ≥ 16 chars |
| `0X_DEPOSIT_ADDRESS` | USDT deposit address, EIP-55 validated at boot |
| `0X_ORDER_TTL_SECS` | payment window, `60..=86_400` |
| `0X_R2_ACCOUNT_ID` | Cloudflare account id |
| `0X_R2_BUCKET` | delivery bucket |
| `0X_R2_ACCESS_KEY_ID` | R2 S3-API key id |
| `0X_R2_SECRET_ACCESS_KEY` | R2 S3-API secret |
| `0X_CORS_ORIGIN` | optional web origin; empty disables CORS |

Bootstrap is strictly fail-closed: any missing/invalid variable aborts startup
with the complete list (exit 2). Secrets are redacted from `Debug` output.

## Guarantees

- `#![forbid(unsafe_code)]` in every crate — audited via `Cargo.toml` lints
- release profile: `lto = "thin"`, `codegen-units = 1`, `panic = "abort"`,
  `strip = true`, `overflow-checks = true`
- crypto is battle-tested only: `tiny-keccak`, `sha2`, `hmac` — nothing rolled by hand
- clippy `all deny + pedantic warn`, sealed with `-D warnings`
- money is `i64` micro-USDT end-to-end; floats are structurally absent
- admin/order-token comparisons are constant-time; session mismatch and
  missing order return the same 404 (no existence leak)
- presign expiry is hard-capped at exactly 300 s inside the engine
- portable SQL (TEXT/BIGINT/BOOLEAN) + sqlx migrations — Decision 4B keeps the
  PostgreSQL switch mechanical, not architectural

## Security posture (Step 1)

Deliberate scope cuts, listed honestly: no rate limiting yet, single admin key,
no TLS termination (reverse-proxy territory), mock settlement is the only
confirmation source until Step 2 wires real chain verification, outbox delivery
is at-least-once (re-dispatch after a worker crash is possible, duplicates are
harmless for link delivery).

See `docs/STEP1_REPORT.md` for the full Layer-0 execution report.
