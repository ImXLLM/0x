# 0x — Step 1 · 20% Steel Core · Layer-2 Execution Report

**Directive**: `HMAA-LAYER-2-EXECUTION` / `0X-EXEC-STEP-1-20PCT`
**Target**: `ImXLLM/0x` (initialized from scratch) · **Source**: `ImXLLM/OneRing` @ `51a8e8fe`
**Status**: **SEALED — 0 errors, 0 warnings, 38/38 tests green, runtime smoke PASSED**

## 1. What was built

| Step | Task | Delivered |
|---|---|---|
| 1 | SCAFFOLD_WORKSPACE | Cargo workspace, 4 crates, mandated release profile, `apps/web` clean client |
| 2 | TRANSPLANT_GOLDEN_PRIMITIVES | OneRing `Precise` i128 engine (`ccxt_core.rs` @ `6ff8f4c4`), strict `parse_usdt` + EIP-55 validation (`wallet/src/lib.rs` @ `4f04b564`), WAL pragma contract + transactional outbox (`kian-db` @ `5319f5d3`/`003012bc`) |
| 3 | DATABASE_SCHEMA | sqlx migrations `0001_products`, `0002_orders`, `0003_outbox` — portable TEXT/BIGINT/BOOLEAN |
| 4 | R2_PRESIGNED_ENGINE | Exact SigV4 query presigner over `sha2`+`hmac`; expiration hard-capped at exactly 300 s |
| 5 | HTTP_API_AND_ROUTING | Axum 0.8 router: `/health`, `POST /api/orders`, `GET /api/orders/{id}`, `POST /api/admin/products` (constant-time `X-0X-Key`), `POST /api/dev/mock-settle` (dev-only routing) + `bin/worker` outbox drainer |
| 6 | TEST_AND_SEAL | `tests/e2e_settle.rs` full lifecycle + 38 tests total; clippy `-D warnings` clean; release binaries build |

## 2. Layer-0 architectural corrections — all enforced

1. **No rolled crypto** — `tiny-keccak 2.0` (EIP-55), `sha2 0.10` + `hmac 0.12`
   (SigV4). OneRing's hand-rolled keccak-f was *not* carried over; the
   OneRing reference vectors (`""`, `"abc"`, 200-byte multi-block) prove the
   `tiny-keccak` output is identical.
2. **SQLx mandate** — `sqlx 0.8` (`sqlite`, `runtime-tokio`, `macros`,
   `migrate`, `uuid`, `default-features = false`). Standard `migrations/0001_*.sql`
   files; `BEGIN IMMEDIATE` via `Pool::begin_with`; Decision-4B portability
   kept (portable types, both SQLite/PG unique-violation wordings detected,
   the only known dialect fork is the outbox `id` autoincrement).
3. **Floating-cent jitter** — visible cents, `+$0.01..=+$0.25`
   (`10_000..=250_000` micro), CSPRNG-drawn per order; **spec 9B** enforced:
   `is_settlement_accepted(expected, paid)` accepts `paid ≥ expected − 50_000`
   (five cents), rejects below, accepts overpayment as tip. All unit-tested at
   the exact boundary.

## 3. Verification evidence

- `cargo clippy --workspace --all-targets -- -D warnings` → **clean** (clippy
  `all deny + pedantic warn` per-crate, mirroring the OneRing lint contract)
- `cargo test --workspace` → **38 passed, 0 failed**
  - `store_money` 18: Precise float-free ops, `decimal_to_precision` shapes,
    forensic fix #1 tick vectors, strict parse_usdt, cent-jitter window,
    spec-9B boundary, keccak OneRing vectors, EIP-55 spec vectors, ERC-20 decode
  - `store_db` 4: URL shapes, product lifecycle + unique-violation detection,
    atomic settle↔outbox, expiry sweep
  - `store_storage` 6: **independent Python golden vector** (hashlib/hmac)
    byte-identical URL, 300 s cap on adversarial expirations (301/3600/86400/u64::MAX),
    UTC date math, fail-closed key rejection, RFC 3986 encoding
  - `store_server` 7 + e2e 3: config redaction, error envelope, ct-eq, slug/email
    grammars, auth-before-body-validation ordering, prod route absence, expiry sweep
- **Runtime smoke** (release binary + real HTTP): `$25.00` product → order
  `25.182368` USDT (jitter +$0.182368 ∈ [0.01, 0.25]) → mock-settle → presigned
  R2 URL with `X-Amz-Expires=300` + 64-hex SigV4 signature
- **Fail-closed boot**: missing 9 env vars → single honest error line, exit 2

## 4. Dependency census

Direct dependencies: `tiny-keccak`, `sha2`, `hmac`, `hex`, `sqlx`, `serde_json`,
`serde`, `axum`, `tokio`, `uuid`, `getrandom` (+ `tower` dev-only for oneshot).
Lockfile: **209 packages** total (the `aws-sdk-s3` tree alone is ~300+; OneRing
as a whole exceeds 1000). No cloud SDK, no HTTP client, no TLS stack, no ORM,
no chrono (SigV4 date math is 20 lines), no tracing stack.

## 5. Binary outputs (release profile)

| Binary | Size | Notes |
|---|---|---|
| `api` | 3.84 MB | `lto=thin, codegen-units=1, panic=abort, strip, overflow-checks` |
| `worker` | 3.16 MB | same profile, shares the env contract |

## 6. Env contract

11 variables (ceiling 12) — see `.env.example`. Fail-closed validation includes
`0X_ENV ∈ {dev,prod}`, TTL `60..=86_400`, admin key ≥ 16 chars, EIP-55 deposit
address, http(s) CORS origin. `Config`'s `Debug` redacts both secrets.

## 7. Honest gaps (Step-2 backlog)

1. Chain verification absent — `mock-settle` is the only confirmation source
   (dev-only routing; the route is *never registered* in prod).
2. No rate limiting / abuse defense on `POST /api/orders`.
3. Outbox delivery is at-least-once; duplicate delivery lines are possible
   after a worker crash (harmless for presigned links, revisit for email).
4. Email delivery not wired — worker prints delivery lines; Step 3 adds SMTP.
5. Single admin key; no admin auth rotation.
6. SQLite single-writer ceiling — fine for Step-1 volume; 4B documents the PG exit.

## 8. Transplant ledger

| Destination | Source (OneRing @ 51a8e8fe) | Deviation |
|---|---|---|
| `store_money/src/ccxt_core.rs` | `crates/wallet/src/ccxt_core.rs` @ `6ff8f4c4` | throttler/orderbook/matrix dropped; `thiserror` → hand-rolled Display |
| `store_money/src/micro.rs` | `crates/wallet/src/lib.rs::parse_usdt` | jitter + spec-9B added per Layer-0 spec |
| `store_money/src/evm.rs` | `crates/wallet/src/lib.rs` `validate_bsc`/`eip55_checksum` | hand-rolled keccak → `tiny-keccak` (mandate) |
| `store_db` engine + outbox | `crates/db/src/store.rs`, `crates/db/src/outbox.rs` @ `5319f5d3`/`003012bc` | `published` BOOLEAN + `begin_with("BEGIN IMMEDIATE")` |
