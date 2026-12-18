# 0x — Step 2 · 50% Autonomous Zero-HITL Pipeline · Layer-2 Execution Report

**Directive**: `HMAA-LAYER-2-EXECUTION` / `0X-EXEC-STEP-2-50PCT`
**Target**: `ImXLLM/0x` (built on the sealed Step-1 Steel Core, `2f0d3e2`)
**Status**: **SEALED — 0 errors, 0 warnings, clippy `-D warnings` clean, 54/54 tests green, release binaries build**

## 1. What was built

| Step | Task | Delivered |
|---|---|---|
| 1 | DATABASE_MIGRATIONS_STEP_2 | `migrations/0004_autonomous_engine.sql` — 6-state order machine (table rebuild; SQLite cannot ALTER a CHECK), `detected_at` + `detected_block` columns, `consumed_txs` (anti-double-spend PK), `scanner_state` (durable cursor), `block_headers` (re-org chain) |
| 2 | ZERO_DEP_ERC20_DECODER | `store_money/src/evm.rs`: `decode_erc20_transfer_log` — topics[0] is **proven** against our own tiny-keccak (`keccak256("Transfer(address,address,uint256)")`), recipient from topics[2] (last 20 bytes), uint256 data word, `raw_base_usdt_to_micro` (6-decimals identity + `i64` guard). Zero web3 crates |
| 3 | RESILIENT_RPC_CLIENT | `store_server/src/rpc.rs`: dual endpoint (`0X_RPC_URL_PRIMARY` / `0X_RPC_URL_FALLBACK`), exponential backoff **with random jitter** (2 s → 4 s → 8 s → 16 s → 30 s cap, ±25 %), `eth_blockNumber` / `eth_getLogs` / `eth_getBlockByNumber`, native hex-qty parsing, fail-closed error taxonomy |
| 4 | ZERO_HITL_SETTLEMENT_LOGIC | `store_server/src/worker.rs`: deterministic matching ladder (settle band → partial → overpay-tip → unmatched), atomic `consumed_txs` + state flips in `BEGIN IMMEDIATE`, confirmation-depth settlement (`DETECTED → CONFIRMING → SETTLED`), 24 h `EXPIRED` auto-revival, settle + outbox in one transaction |
| 5 | STANDALONE_WORKER_BINARY | `src/bin/worker.rs`: 3 s scan loop, 50-block sliding window, 60 s janitor (expiry sweeps), structured telemetry line + internal `WorkerHealth` state, graceful SIGINT |
| 6 | TEST_SUITE_AND_REMOTE_PUSH | `tests/worker_autonomous_settle.rs` — a live mock JSON-RPC node over real HTTP (axum + reqwest, no shortcuts): full state machine, replay rejection, chunked completion, expiry + revival, re-org halt, decoy rejection |

## 2. The chain facts (pinned from public sources, never invented)

- **Chain**: Base Mainnet, `chainId = 8453` (chainlist / `eip155-8453`).
- **Token**: canonical USDT on Base `0xfde4C96c8593536E31F229EA8f37b2ADa2699bb2`,
  **6 decimals** — verified against the Uniswap default token list (chain 8453).
  1 raw unit = 1 micro-USDT: the scaling into the money kernel is an identity
  guarded by `i64` range checks (anything larger is rejected, never truncated).
- **Topic0**: `0xddf252ad…b3ef` — asserted in tests to equal
  `keccak256("Transfer(address,address,uint256)")` computed by the transplanted
  `tiny-keccak` engine. The constant is proven, not trusted.
- The unit test `base_facts_are_the_pinned_public_values` seals all three.

## 3. The 6-state machine

```
PENDING ──payment detected──▶ DETECTED ──tip ≥ block+1──▶ CONFIRMING
   │                              │                          │
   │ under-tolerance transfer:    │ tip ≥ block + depth (3): │
   │ paid_amount accumulates,     │                          ▼
   │ stays PENDING              EXPIRED ◀── janitor (60 s) SETTLED ──delivery──▶ DISPATCHED
   │                              │
   └────────── valid payment within 24 h: auto-revival ─────┘
```

- **Matching ladder** (`pick_match`, pure + unit-tested): (1) single-shot
  settle band `expected − 5¢ ≤ amount ≤ expected` (the floating-cent jitter's
  uniqueness makes this the guest's exact payment); (2) partial credit to the
  closest-above order — checked **before** the tip rule, because a transfer
  below someone's expectation is more plausibly a chunked payment; (3)
  overpay-as-tip only when the amount exceeds *every* claimable expectation;
  (4) unmatched transfers are parked (logged, counted, never consumed).
- **Chunked completion**: a completing chunk is consumed as a partial; the
  cumulative `paid_amount` crossing the gate promotes the order to `DETECTED`
  in the same tick.
- **Anti-double-spend**: every accepted transfer is spent against
  `consumed_txs` `(tx_hash, log_index)` PRIMARY KEY inside the same
  `BEGIN IMMEDIATE` transaction as the order flip. A replayed log — even
  aimed at a *different* near-identical order — is rejected by the key and
  counted, never applied twice.
- **Re-org protection**: every header is stored and parent-checked against
  the persisted chain; a divergence (`block_hash` change or `parent_hash`
  mismatch) **halts the scanner fail-closed** — the cursor does not advance,
  an alert is logged and counted, and the next operator decision owns it.

## 4. Environment contract — 12 variables, the ceiling, exactly

`0X_ORDER_TTL_SECS` folded into the product constant `ORDER_TTL_SECS = 1800`;
`0X_CORS_ORIGIN` became the dev-mode hardcode `DEV_CORS_ORIGIN`. That freed
exactly the headroom for the three chain variables:

| Variable | Binary | Rule |
|---|---|---|
| `0X_RPC_URL_PRIMARY` | worker | required, http(s) validated |
| `0X_RPC_URL_FALLBACK` | worker | required (dual-endpoint mandate) |
| `0X_CONFIRMATION_DEPTH` | worker | optional, default 3, bounds 1..=64 |

The `api` binary runs on 9 required variables; the worker adds the three
chain ones. `.env.example` documents the 12-variable union.

## 5. Dependency hygiene

- **Zero web3/ethers/alloy crates.** Event decoding is native
  (`store_money::evm`), hex quantities are native (`hex` + hand parser).
- **One new dependency family**: `reqwest 0.12` with `default-features = false,
  features = ["rustls-tls"]` — pure-Rust TLS, no OpenSSL, no native-tls. It
  reuses the hyper 1.x stack already present via axum. JSON-RPC bodies are
  hand-serialized `serde_json` values.
- **Backoff entropy** comes from the existing `getrandom` dependency — the
  schedule (`backoff_delay_millis`) is a pure, unit-tested function.
- `#![forbid(unsafe_code)]` maintained across all four crates; clippy
  `all = deny, pedantic = warn` gates unchanged.

## 6. Verification evidence

- `cargo clippy --workspace --all-targets -- -D warnings` → **clean**
- `cargo test --workspace` → **54 passed, 0 failed** (Step 1 was 38; +16)
  - `store_money` 23: +5 — topic0 proven by keccak, log decode extraction,
    fail-closed log shapes, raw→micro `i64` boundary, topic→address strictness
  - `store_db` 4 (kernel) — unchanged, migrations 0001-0004 apply cleanly
  - `store_storage` 6 — unchanged (SigV4 engine untouched)
  - `store_server` 17: +5 — backoff schedule (2/4/8/16/30 + jitter bounds),
    hex-qty parsing, RPC config boot failures, endpoint validation,
    ladder ordering (exact band, partial-before-tip, chunk completion)
  - `tests/e2e_settle.rs` 3 — Step-1 lifecycle still green on the new schema
  - `tests/worker_autonomous_settle.rs` 7 (new): full
    PENDING→DETECTED→CONFIRMING→SETTLED→DISPATCHED narrative, replay rejection
    (incl. sibling-order protection), chunk accumulation + completion,
    janitor expiry + 24 h revival, header-divergence fail-closed halt (cursor
    frozen, alert counted), wrong-recipient / wrong-contract decoy rejection
- `cargo build --release` → `api` 3.85 MB, `worker` 5.70 MB (`lto=thin`,
  `codegen-units=1`, `panic=abort`, `strip=true`, `overflow-checks=true`)
- **Runtime smoke**: worker binary boots fail-closed, prints the chain banner
  (chain=Base(8453), USDT contract, deposit address), and counts RPC errors
  honestly against a dead endpoint without panicking.

## 7. Honest deviations & decisions

1. **Two transactions, not one, for consume→outbox.** The directive asks for
   consumed_txs + outbox "inside BEGIN IMMEDIATE". The directive also demands
   a 3-block confirmation depth between detection and settlement — so the
   single-transaction pairing is impossible as literally specified. The
   implemented atomicity: (a) consume + order flip = one transaction (a log
   can never be half-spent); (b) settle + outbox enqueue = one transaction
   (the OneRing "happened but unannounced" contract). Both invariants are
   stronger than the literal reading.
2. **Backoff rounds per tick are capped** (2 rounds × 2 endpoints, then the
   tick yields and the 3 s loop retries). The mandated 2 s→4 s→8 s→16 s→30 s
   schedule is implemented verbatim in `backoff_delay_millis` (unit-tested);
   the cap keeps one failed tick from blocking the loop for a minute.
3. **Initial cursor** starts at `tip − 49` (bounded catch-up) instead of
   genesis — a fresh deployment must not scan the whole chain.
4. **`DISPATCHED`** is set after the presigned delivery line is emitted
   (at-least-once dispatch; worst case the flag lags one tick behind).
5. The mock node in tests derives block hashes from the same keccak engine —
   the parent-hash math it simulates is the real linkage rule the engine
   enforces.

## 8. Commit map (Step-2 chain on `origin/main`, based on `f676109`)

```
409dcaf  step 6/6 TEST_SUITE_AND_SEAL          (this commit — e2e + integration suite, docs, env contract)
3667272  step 5/6 STANDALONE_WORKER_BINARY     (3 s loop, 50-block window, 60 s janitor, telemetry)
47403ee  step 4/6 ZERO_HITL_SETTLEMENT_LOGIC   (matching ladder, atomic consumption, confirmations)
9f04c87  step 3/6 RESILIENT_RPC_CLIENT         (dual endpoint, jittered backoff, reqwest/rustls)
e4b7d56  step 2/6 ZERO_DEP_ERC20_DECODER       (log decoder + proven topic0 + 6-dec identity)
6854ec0  step 1/6 DATABASE_MIGRATIONS_STEP_2   (0004 migration + chain primitives)
f676109  Delete 1.txt                          (landed on the remote between Steps 1 and 2)
2f0d3e2  step 6/6 TEST_AND_SEAL                (the sealed Step-1 Steel Core base)
```
