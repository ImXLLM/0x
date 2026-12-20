//! The autonomous Zero-HITL settlement engine — Step 2's core.
//!
//! Pipeline per tick (3 s cadence, `bin/worker.rs`):
//!  1. **Scan** — cursor-based `eth_getLogs` over the canonical Base USDT
//!     contract, filtered to the store's deposit address, bounded by the
//!     50-block sliding window; every block header is stored and parent-checked
//!     (a divergence halts the scanner — fail-closed re-org protection).
//!  2. **Decode** — `store_money::evm::decode_erc20_transfer_log`, zero web3
//!     dependencies: topic0 is proven against our own keccak, the recipient
//!     rides in topics[2], the amount scales raw → micro via the 6-decimals
//!     identity.
//!  3. **Match** — the deterministic ladder ([`pick_match`]): single-shot
//!     settle band (`expected − 5¢ ≤ amount ≤ expected`), overpay-as-tip,
//!     partial credit to the closest-above order (chunks that later complete).
//!  4. **Consume** — every accepted transfer is spent atomically against the
//!     order (`consume_and_detect` / `consume_and_accumulate`): the
//!     `consumed_txs` PRIMARY KEY makes a replayed `(tx_hash, log_index)` a
//!     counted no-op — the anti-double-spend guard.
//!  5. **Confirm** — detections settle once the tip reaches
//!     `detected_block + confirmation_depth` (3 blocks by default), walking
//!     `DETECTED → CONFIRMING → SETTLED`; the settle + outbox enqueue is one
//!     `BEGIN IMMEDIATE` transaction.
//!  6. **Dispatch** — `ORDER_SETTLED` events become presigned R2 delivery
//!     lines and the order flips to `DISPATCHED`.
//!
//! The janitor (60 s) sweeps expired `PENDING` orders; payments arriving for
//! an order expired within the last 24 h revive it through the same machine.
//! No human decision exists anywhere on this path — Zero-HITL by construction.
//!
//! Re-orgs are recovered, not fatal (Step-4 chaos mandate): a header divergence
//! atomically reverts the suspect segment — headers forgotten, consumed pairs
//! rolled back with their credits subtracted from `paid_amount`, detections
//! flipped back to `PENDING` — and rewinds the cursor. The next tick re-scans:
//! a surviving transfer is re-detected fresh at its canonical height
//! (confirmation clock restarts, money re-credited once), an orphaned transfer
//! is never re-observed and never settles. A fork deeper than the divergence
//! point is healed by escalation: if the next scan diverges again at/below the
//! same height, the revert reaches one full scan window (50 blocks) deeper —
//! everything real is restored by the canonical re-consumption.

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};
use store_db::{
    consume_and_accumulate, consume_and_detect, count_order_stages, find_claimable_orders,
    find_in_flight_orders, get_scanner_state, mark_order_dispatched, pending_outbox,
    promote_accumulated, promote_order, record_block_header, revert_orphaned_segment,
    set_scanner_state, settle_in_flight, ConsumeVerdict, HeaderVerdict, OrderRow,
    ORDER_SETTLED_EVENT,
};
use store_money::evm;
use store_money::micro::{is_settlement_accepted, UNDERPAYMENT_TOLERANCE_MICROS};
use store_storage::MAX_PRESIGN_EXPIRY_SECS;

use crate::rpc::{RpcClient, CHAIN_BASE_MAINNET, BASE_USDT_CONTRACT};
use crate::state::AppState;
use crate::util;

/// Worker cadence — 3 s ticks (Step-2 directive).
pub const TICK_SECS: u64 = 3;

/// Janitor cadence — 60 s sweeps.
pub const JANITOR_SECS: u64 = 60;

/// The 50-block sliding window — the scanner never queries a wider range.
pub const SCAN_WINDOW_BLOCKS: i64 = 50;

/// Expired orders revive on payment within 24 h of their deadline.
pub const REVIVE_WINDOW_SECS: i64 = 86_400;

/// Maximum outbox events claimed per dispatch pass.
pub const OUTBOX_BATCH: i64 = 16;

// ── Step-1 compat tick — expiry + dispatch (the e2e seal test drives this) ──

/// One legacy worker tick: expire stale orders, then drain the outbox.
/// The autonomous engine uses [`WorkerEngine::scan_once`] /
/// [`WorkerEngine::janitor_sweep`] / [`dispatch_outbox`] individually.
pub async fn run_tick(state: &AppState) {
    let now = util::unix_now();
    match state.db.expire_stale_orders(now).await {
        Ok(n) if n > 0 => println!("[worker] expired {n} stale order(s)"),
        Ok(_) => {}
        Err(e) => eprintln!("[worker] expire sweep failed: {e}"),
    }
    dispatch_outbox(state).await;
}

/// Drain the outbox: `ORDER_SETTLED` events become presigned delivery lines,
/// then flip to `published` (and the order to `DISPATCHED`). A crash between
/// dispatch and mark re-dispatches on restart — at-least-once, never silent.
pub async fn dispatch_outbox(state: &AppState) -> usize {
    let events = match pending_outbox(&state.db, OUTBOX_BATCH).await {
        Ok(v) => v,
        Err(e) => {
            eprintln!("[worker] outbox read failed: {e}");
            return 0;
        }
    };
    if events.is_empty() {
        return 0;
    }
    let mut delivered: Vec<i64> = Vec::new();
    let mut order_ids: Vec<String> = Vec::new();
    for ev in &events {
        if let Some((order_id, url)) = deliver_one(&state.presigner, ev) {
            println!("[delivery] order={order_id} url={url}");
            delivered.push(ev.id);
            order_ids.push(order_id);
        }
    }
    if delivered.is_empty() {
        return 0;
    }
    let marked = match store_db::mark_outbox_published(&state.db, &delivered).await {
        Ok(c) => usize::try_from(c).unwrap_or(0),
        Err(e) => {
            eprintln!("[worker] outbox mark failed (events will re-dispatch): {e}");
            return 0;
        }
    };
    for order_id in &order_ids {
        if let Err(e) = mark_order_dispatched(&state.db, order_id).await {
            eprintln!("[worker] DISPATCHED flip failed for {order_id}: {e}");
        }
    }
    marked
}

/// Deliver one event — returns `(order_id, presigned url)` when it must be
/// marked published.
fn deliver_one(
    presigner: &store_storage::Presigner,
    ev: &store_db::OutboxRow,
) -> Option<(String, String)> {
    if ev.event_type != ORDER_SETTLED_EVENT {
        eprintln!(
            "[worker] unknown outbox event kind {} (id {})",
            ev.event_type, ev.id
        );
        return None;
    }
    let payload: Value = match serde_json::from_str(&ev.payload) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("[worker] outbox {} has unreadable payload: {e}", ev.id);
            return None;
        }
    };
    let order_id = payload.get("order_id").and_then(Value::as_str)?.to_owned();
    let Some(r2_key) = payload.get("r2_key").and_then(Value::as_str) else {
        eprintln!("[worker] outbox {} payload misses r2_key", ev.id);
        return None;
    };
    match presigner.presign_get(r2_key, MAX_PRESIGN_EXPIRY_SECS, util::unix_now()) {
        Ok(url) => Some((order_id, url)),
        Err(e) => {
            eprintln!("[worker] presign failed for order {order_id}: {e}");
            None
        }
    }
}

// ── the matching ladder ─────────────────────────────────────────────────────

/// What one decoded transfer should do, decided purely from the claimable
/// snapshot — deterministic, unit-testable, and ordered by the directive's
/// rules. Candidate indices point into the (oldest-first) snapshot slice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MatchDecision {
    /// Single-shot settle: `expected − 5¢ ≤ amount ≤ expected` — the floating
    ///-cent jitter's exact band (or the spec-9B five-cent underpay).
    Settle(usize),
    /// Under the gate: credit as a partial payment to the closest-above
    /// order; a later chunk (or this one's cumulative) completes it.
    /// Checked before the tip rule — see [`pick_match`].
    Partial(usize),
    /// Overpay-as-tip: `amount > every claimable expected` — accepted,
    /// closest expected wins.
    Overpay(usize),
    /// No claimable order matches — funds stay parked at the deposit address
    /// and the log is never consumed.
    Unmatched,
}

/// The deterministic matching ladder over the claimable order snapshot.
#[must_use]
pub fn pick_match(candidates: &[OrderRow], amount: i64) -> MatchDecision {
    if amount <= 0 {
        return MatchDecision::Unmatched;
    }
    // 1. Single-shot settle band `[expected − 5¢, expected]` — oldest first.
    //    A guest's exact jittered amount always lands here; with the 5-cent
    //    margin, so does the spec-9B tolerated underpay.
    if let Some(i) = candidates.iter().position(|o| {
        o.expected_amount.saturating_sub(UNDERPAYMENT_TOLERANCE_MICROS) <= amount
            && amount <= o.expected_amount
    }) {
        return MatchDecision::Settle(i);
    }
    // 2. Partial credit — the closest-above expected absorbs the chunk.
    //    Ordered before the tip rule: a transfer below someone's expectation
    //    is more plausibly a chunked payment than a wildly oversized tip.
    let below = candidates
        .iter()
        .enumerate()
        .filter(|(_, o)| amount < o.expected_amount.saturating_sub(UNDERPAYMENT_TOLERANCE_MICROS))
        .min_by_key(|(_, o)| (o.expected_amount - amount, o.created_at, o.id.clone()));
    if let Some((i, _)) = below {
        return MatchDecision::Partial(i);
    }
    // 3. Overpay-as-tip — the transfer exceeds every claimable expectation;
    //    closest expected (largest below the amount), oldest first.
    let over = candidates
        .iter()
        .enumerate()
        .filter(|(_, o)| amount > o.expected_amount)
        .min_by_key(|(_, o)| (amount - o.expected_amount, o.created_at, o.id.clone()));
    if let Some((i, _)) = over {
        return MatchDecision::Overpay(i);
    }
    MatchDecision::Unmatched
}

// ── telemetry ───────────────────────────────────────────────────────────────

/// The worker's internal health state — mutated by the engine, read by the
/// binary's telemetry line (and by operators through the log stream).
#[derive(Debug, Clone, Default)]
pub struct WorkerHealth {
    /// Unix seconds of engine start.
    pub started_at: i64,
    /// Scan ticks executed.
    pub ticks: u64,
    /// Block headers walked since start.
    pub blocks_scanned: u64,
    /// Deposit-address Transfer logs decoded since start.
    pub logs_seen: u64,
    /// Orders pushed to `SETTLED`.
    pub settles: u64,
    /// `DETECTED → CONFIRMING` promotions.
    pub promotions: u64,
    /// Partial (under-tolerance) credits.
    pub partials: u64,
    /// `EXPIRED → DETECTED` revivals inside the 24 h window.
    pub revivals: u64,
    /// Replayed `(tx_hash, log_index)` pairs rejected by the guard.
    pub skipped_consumed: u64,
    /// Transfers parked (no claimable order).
    pub unmatched: u64,
    /// JSON-RPC failures after the full retry schedule.
    pub rpc_errors: u64,
    /// Persistence failures.
    pub db_errors: u64,
    /// Header-chain divergences.
    pub reorg_alerts: u64,
    /// Last observed chain tip.
    pub last_tip: i64,
    /// Last durable scanner cursor.
    pub cursor: i64,
    /// Stage counters — `(pending, in_flight, settled_or_dispatched)`.
    pub stage_counts: (i64, i64, i64),
    /// Last one-line error, if any.
    pub last_error: Option<String>,
}

impl WorkerHealth {
    /// Compact single-line telemetry.
    #[must_use]
    pub fn snapshot_line(&self) -> String {
        let (pending, in_flight, done) = self.stage_counts;
        format!(
            "tip={} cursor={} stages=P:{}/F:{}/D:{} ticks={} blocks={} logs={} \
             settles={} partials={} revivals={} replays={} parked={} \
             rpc_err={} db_err={} reorg={}{}",
            self.last_tip,
            self.cursor,
            pending,
            in_flight,
            done,
            self.ticks,
            self.blocks_scanned,
            self.logs_seen,
            self.settles,
            self.partials,
            self.revivals,
            self.skipped_consumed,
            self.unmatched,
            self.rpc_errors,
            self.db_errors,
            self.reorg_alerts,
            self.last_error
                .as_ref()
                .map_or_else(String::new, |e| format!(" last_err=\"{e}\"")),
        )
    }
}

// ── the engine ──────────────────────────────────────────────────────────────

/// One `scan_once` result — every counter the tick log and the integration
/// test assert on.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScanOutcome {
    /// Whether any block range was actually scanned this tick.
    pub scanned: bool,
    /// Inclusive scan range (equal when empty / already caught up).
    pub from: i64,
    pub to: i64,
    /// Observed tip (`0` when the RPC round failed).
    pub tip: i64,
    /// Transfer logs decoded this tick.
    pub logs_seen: u64,
    /// Orders settled this tick.
    pub settles: u64,
    /// `DETECTED → CONFIRMING` promotions this tick.
    pub promotions: u64,
    /// Partial credits this tick.
    pub partials: u64,
    /// Expired-revival detections this tick.
    pub revivals: u64,
    /// Replay rejections this tick.
    pub skipped_consumed: u64,
    /// Consume attempts rolled back because the order row moved first.
    pub not_claimable: u64,
    /// Parked transfers this tick.
    pub unmatched: u64,
    /// When a header divergence halted the scan: the offending block.
    pub reorg_at: Option<i64>,
    /// Errors swallowed (and counted) this tick.
    pub errors: u64,
    /// In-flight detections still awaiting canonical re-confirmation this
    /// tick (defensive: the recovery path reverts them to `PENDING`, so a
    /// well-formed ledger never carries an in-flight row without a block).
    pub awaiting_reconfirm: u64,
}

/// The engine's fixed view of the world — normalized (lowercase) identifiers.
#[derive(Debug, Clone)]
pub struct EngineConfig {
    /// EVM chain id (Base Mainnet = 8453).
    pub chain_id: i64,
    /// The store's deposit address, lowercase.
    pub deposit_address: String,
    /// The canonical USDT contract on Base, lowercase.
    pub usdt_contract: String,
    /// Blocks a detection must stand before settling (1..=64).
    pub confirmation_depth: i64,
}

impl EngineConfig {
    /// The production Base-Mainnet view over the store's deposit address —
    /// canonical USDT ([`BASE_USDT_CONTRACT`]) and chain id
    /// [`CHAIN_BASE_MAINNET`], everything normalized to lowercase.
    #[must_use]
    pub fn for_base_mainnet(deposit_address: &str, confirmation_depth: i64) -> Self {
        Self {
            chain_id: CHAIN_BASE_MAINNET,
            deposit_address: deposit_address.trim().to_ascii_lowercase(),
            usdt_contract: BASE_USDT_CONTRACT.to_ascii_lowercase(),
            confirmation_depth,
        }
    }
}

/// The autonomous settlement engine — owns the RPC client, the persistence
/// kernel and the health state; holds no locks across awaits except the
/// health mutex (std `Mutex`, never held across an `.await`).
pub struct WorkerEngine {
    state: Arc<AppState>,
    rpc: RpcClient,
    cfg: EngineConfig,
    health: Arc<Mutex<WorkerHealth>>,
    /// The last divergence height this process saw (`0` = none). Two
    /// consecutive divergences at/below the same height mean the fork is
    /// deeper than the cursor knew — the recovery escalates one full scan
    /// window deeper (the canonical re-scan restores everything real).
    last_reorg_at: AtomicI64,
}

impl WorkerEngine {
    /// Build the engine over the bootstrapped app state.
    #[must_use]
    pub fn new(state: Arc<AppState>, rpc: RpcClient, cfg: EngineConfig) -> Self {
        let health = Arc::new(Mutex::new(WorkerHealth {
            started_at: util::unix_now(),
            ..WorkerHealth::default()
        }));
        Self {
            state,
            rpc,
            cfg,
            health,
            last_reorg_at: AtomicI64::new(0),
        }
    }

    /// Telemetry snapshot (clone, never a shared reference).
    ///
    /// # Panics
    /// Only if the health mutex is poisoned — impossible while no thread
    /// panics while holding it, which the engine never does.
    #[must_use]
    pub fn health(&self) -> WorkerHealth {
        self.health.lock().expect("health mutex poisoned").clone()
    }

    /// Refresh the stage counters from the database (best effort — a read
    /// failure leaves the previous snapshot in place).
    pub async fn refresh_stage_counts(&self) {
        match count_order_stages(&self.state.db).await {
            Ok(c) => self.bump_health(|h| h.stage_counts = c),
            Err(e) => eprintln!("[worker] stage-count read failed: {e}"),
        }
    }

    /// Record one error into the health state and log it honestly.
    fn record_error(&self, context: &str, err: &str) {
        let mut h = self.health.lock().expect("health mutex poisoned");
        if context.contains("rpc") {
            h.rpc_errors += 1;
        }
        if context.contains("db") {
            h.db_errors += 1;
        }
        if context.contains("reorg") {
            h.reorg_alerts += 1;
        }
        h.last_error = Some(format!("{context}: {err}"));
        drop(h);
        eprintln!("[worker] {context}: {err}");
    }

    /// One full scan tick — steps 1-5 of the pipeline. Never panics; every
    /// failure is counted, logged, and retried by the next tick.
    pub async fn scan_once(&self) -> ScanOutcome {
        let now = util::unix_now();
        let mut out = ScanOutcome::default();
        self.bump_health(|h| h.ticks += 1);

        // 1. tip
        let tip = match self.rpc.eth_block_number().await {
            Ok(t) => t,
            Err(e) => {
                self.record_error("rpc block-number", &e.to_string());
                out.errors += 1;
                return out;
            }
        };
        out.tip = tip;
        self.bump_health(|h| h.last_tip = tip);

        // 2. window from the durable cursor (caught-up ticks still confirm).
        let Some((from, to)) = self.resolve_window(tip, &mut out, now).await else {
            return out;
        };

        // 3. headers — walk and parent-check; a divergence triggers the
        //    recovery path (revert + rewind, escalating on deep forks) and
        //    halts this tick.
        if !self.walk_headers(tip, from, to, &mut out, now).await {
            return out; // fail-closed: no cursor advance, no log reads
        }
        self.last_reorg_at.store(0, Ordering::Relaxed); // clean walk — reset

        // 4. logs — decode, ladder, atomic consumption.
        self.fetch_and_match_logs(from, to, &mut out, now).await;

        // 5. confirmations + cursor advance.
        self.run_confirmations(tip, &mut out, now).await;
        if out.reorg_at.is_none() {
            if let Err(e) = set_scanner_state(&self.state.db, self.cfg.chain_id, to, tip, now).await {
                self.record_error("db scanner-state write", &e.to_string());
                out.errors += 1;
            } else {
                self.bump_health(|h| h.cursor = to);
            }
        }
        out
    }

    /// Resolve the scan window from the durable cursor — `from = cursor + 1`,
    /// first boot bounded to the trailing 50-block window. `None` means
    /// nothing to scan (already caught up — confirmations still ran) or a
    /// blocking failure.
    async fn resolve_window(
        &self,
        tip: i64,
        out: &mut ScanOutcome,
        now: i64,
    ) -> Option<(i64, i64)> {
        let from = match get_scanner_state(&self.state.db, self.cfg.chain_id).await {
            Ok(Some(s)) => s.last_scanned_block + 1,
            Ok(None) => (tip - SCAN_WINDOW_BLOCKS + 1).max(0), // bounded first boot
            Err(e) => {
                self.record_error("db scanner-state read", &e.to_string());
                out.errors += 1;
                return None;
            }
        };
        if from > tip {
            self.run_confirmations(tip, out, now).await;
            self.bump_health(|h| h.cursor = from - 1);
            return None;
        }
        let to = tip.min(from + SCAN_WINDOW_BLOCKS - 1); // sliding-window bound
        out.from = from;
        out.to = to;
        Some((from, to))
    }

    /// Walk and parent-check every header of the window. Returns `false` when
    /// the scan must halt (re-org divergence, malformed header, rpc/db failure).
    /// On a divergence the recovery path runs before the halt: the rewritten
    /// history is purged, orphan-segment detections are suspended, and the
    /// cursor is rewound to the fork point so the next tick re-scans the fork.
    async fn walk_headers(&self, tip: i64, from: i64, to: i64, out: &mut ScanOutcome, now: i64) -> bool {
        for b in from..=to {
            let header = match self.rpc.eth_get_block_by_number(b).await {
                Ok(h) => h,
                Err(e) => {
                    self.record_error("rpc get-block", &e.to_string());
                    out.errors += 1;
                    return false;
                }
            };
            if !evm::is_valid_tx_hash(&header.hash) || !evm::is_valid_tx_hash(&header.parent_hash)
            {
                self.record_error(
                    "rpc header shape",
                    &format!("block {b} hash fields are not 0x+64 hex"),
                );
                out.errors += 1;
                return false; // refuse to advance past a lie
            }
            match record_block_header(&self.state.db, b, &header.hash, &header.parent_hash, now)
                .await
            {
                Ok(HeaderVerdict::Recorded | HeaderVerdict::Known) => {}
                Ok(HeaderVerdict::Reorg(n, stored)) => {
                    // The fork is the new truth — recover atomically, then
                    // halt this tick. [`revert_orphaned_segment`] forgets the
                    // rewritten headers, rolls back the suspect consumption
                    // ledger with its credits, and reverts the detections that
                    // rode the segment; the cursor rewinds so the next tick
                    // re-scans canonically. A second divergence at/below the
                    // same height means the fork is deeper than the cursor
                    // knew — the revert reaches one full scan window deeper;
                    // the canonical re-scan restores everything real.
                    let prev = self.last_reorg_at.load(Ordering::Relaxed);
                    let revert_from = if prev != 0 && n <= prev {
                        n - SCAN_WINDOW_BLOCKS
                    } else {
                        n
                    };
                    let revert_from = revert_from.max(0);
                    self.last_reorg_at.store(n, Ordering::Relaxed);
                    let reverted = match revert_orphaned_segment(&self.state.db, revert_from).await
                    {
                        Ok(v) => v,
                        Err(e) => {
                            self.record_error("reorg recovery revert", &e.to_string());
                            out.errors += 1;
                            return false;
                        }
                    };
                    if let Err(e) = set_scanner_state(
                        &self.state.db,
                        self.cfg.chain_id,
                        revert_from - 1,
                        tip,
                        now,
                    )
                    .await
                    {
                        self.record_error("reorg recovery rewind", &e.to_string());
                        out.errors += 1;
                        return false;
                    }
                    self.record_error(
                        "reorg",
                        &format!(
                            "block {n} diverges from stored history (stored parent/hash {stored}) \
                             — reverted from {revert_from}: {} header(s), {} pair(s), {} detection(s)",
                            reverted.headers, reverted.pairs, reverted.detections
                        ),
                    );
                    out.reorg_at = Some(n);
                    out.errors += 1;
                    return false;
                }
                Err(e) => {
                    self.record_error("db header write", &e.to_string());
                    out.errors += 1;
                    return false;
                }
            }
            out.scanned = true;
        }
        self.bump_health(|h| h.blocks_scanned += u64::try_from(to - from + 1).unwrap_or(0));
        true
    }

    /// Fetch the window's USDT transfer logs (deposit-address filtered on the
    /// node, re-verified here) and run each through the ladder.
    async fn fetch_and_match_logs(&self, from: i64, to: i64, out: &mut ScanOutcome, now: i64) {
        let topics = vec![
            json!(evm::TRANSFER_EVENT_TOPIC0),
            Value::Null,
            json!(padded_address(&self.cfg.deposit_address)),
        ];
        let mut logs = match self
            .rpc
            .eth_get_logs(from, to, &self.cfg.usdt_contract, &topics)
            .await
        {
            Ok(v) => v,
            Err(e) => {
                self.record_error("rpc get-logs", &e.to_string());
                out.errors += 1;
                return;
            }
        };
        logs.sort_by_key(|l| (l.block_number, l.log_index)); // chain order

        for log in logs {
            if log.address != self.cfg.usdt_contract
                || log.block_number < from
                || log.block_number > to
            {
                continue; // node noise outside the mandated filter
            }
            if let Err(reason) = self.process_log(&log, out, now).await {
                self.record_error("db match pipeline", &reason);
                out.errors += 1;
            }
        }
    }

    /// Decode one RPC log, run the ladder, and consume it atomically.
    async fn process_log(
        &self,
        log: &crate::rpc::RpcLog,
        out: &mut ScanOutcome,
        now: i64,
    ) -> Result<(), String> {
        let decoded = evm::decode_erc20_transfer_log(&log.topics, &log.data).map_err(|e| {
            format!("log {}/{} fails strict ABI shape: {e}", log.tx_hash, log.log_index)
        })?;
        if decoded.to != self.cfg.deposit_address {
            return Ok(()); // recipient filter, defense in depth
        }
        let amount = evm::raw_base_usdt_to_micro(decoded.amount_raw).map_err(|e| e.to_string())?;
        if amount <= 0 {
            self.park_transfer(log, amount, out);
            return Ok(()); // zero-value noise is parked, never consumed
        }
        out.logs_seen += 1;
        self.bump_health(|h| h.logs_seen += 1);

        let candidates = find_claimable_orders(
            &self.state.db,
            &self.cfg.deposit_address,
            now,
            REVIVE_WINDOW_SECS,
        )
        .await
        .map_err(|e| format!("claimable read failed: {e}"))?;
        match pick_match(&candidates, amount) {
            MatchDecision::Unmatched => {
                self.park_transfer(log, amount, out);
                Ok(())
            }
            MatchDecision::Partial(i) => {
                self.credit_partial(&candidates[i], log, amount, out, now).await
            }
            MatchDecision::Settle(i) | MatchDecision::Overpay(i) => {
                self.claim_transfer(&candidates[i], log, amount, out, now).await
            }
        }
    }

    /// Park a transfer no claimable order wants — logged, counted, never consumed.
    fn park_transfer(&self, log: &crate::rpc::RpcLog, amount: i64, out: &mut ScanOutcome) {
        out.unmatched += 1;
        self.bump_health(|h| h.unmatched += 1);
        println!(
            "[engine] parked transfer {}/{} amount={} — no claimable order",
            log.tx_hash, log.log_index, amount
        );
    }

    /// Partial (under-tolerance) credit — consume + accumulate in one
    /// transaction; when the cumulative crosses the gate, promote to DETECTED.
    async fn credit_partial(
        &self,
        order: &OrderRow,
        log: &crate::rpc::RpcLog,
        amount: i64,
        out: &mut ScanOutcome,
        now: i64,
    ) -> Result<(), String> {
        match consume_and_accumulate(
            &self.state.db,
            &log.tx_hash,
            log.log_index,
            &order.id,
            amount,
            log.block_number,
            now,
        )
        .await
        .map_err(|e| format!("accumulate failed: {e}"))?
        {
            ConsumeVerdict::Consumed => {
                out.partials += 1;
                self.bump_health(|h| h.partials += 1);
                // Completion check: has the cumulative crossed the gate?
                let refreshed = self
                    .state
                    .db
                    .find_order(&order.id)
                    .await
                    .map_err(|e| format!("refresh failed: {e}"))?
                    .ok_or_else(|| format!("order {} vanished", order.id))?;
                let paid = refreshed.paid_amount.unwrap_or(0);
                if is_settlement_accepted(refreshed.expected_amount, paid) {
                    let promoted = promote_accumulated(
                        &self.state.db,
                        &order.id,
                        &log.tx_hash,
                        log.block_number,
                        now,
                    )
                    .await
                    .map_err(|e| format!("completion promote failed: {e}"))?;
                    if promoted {
                        println!(
                            "[engine] order {} completed by chunks — DETECTED at block {}",
                            order.id, log.block_number
                        );
                    }
                } else {
                    println!(
                        "[engine] order {} partial credit {} (cumulative {}, keeps PENDING)",
                        order.id, amount, paid
                    );
                }
                Ok(())
            }
            v => {
                self.note_verdict(&v, out);
                Ok(())
            }
        }
    }

    /// Full-payment claim — consume + DETECTED flip (or EXPIRED revival) in
    /// one transaction.
    async fn claim_transfer(
        &self,
        order: &OrderRow,
        log: &crate::rpc::RpcLog,
        amount: i64,
        out: &mut ScanOutcome,
        now: i64,
    ) -> Result<(), String> {
        let revived = order.status == "EXPIRED";
        match consume_and_detect(
            &self.state.db,
            &log.tx_hash,
            log.log_index,
            &order.id,
            amount,
            log.block_number,
            now,
        )
        .await
        .map_err(|e| format!("consume+detect failed: {e}"))?
        {
            ConsumeVerdict::Consumed => {
                if revived {
                    out.revivals += 1;
                    self.bump_health(|h| h.revivals += 1);
                    println!(
                        "[engine] order {} REVIVED from EXPIRED (within 24 h) — DETECTED",
                        order.id
                    );
                }
                println!(
                    "[engine] order {} DETECTED: {} micro at block {} tx {}/{}",
                    order.id, amount, log.block_number, log.tx_hash, log.log_index
                );
                Ok(())
            }
            v => {
                self.note_verdict(&v, out);
                Ok(())
            }
        }
    }
    /// Count the non-consumed verdicts (replays, moved rows) into telemetry.
    fn note_verdict(&self, verdict: &ConsumeVerdict, out: &mut ScanOutcome) {
        match verdict {
            ConsumeVerdict::AlreadyConsumed => {
                out.skipped_consumed += 1;
                self.bump_health(|h| h.skipped_consumed += 1);
            }
            ConsumeVerdict::OrderNotClaimable => {
                out.not_claimable += 1;
            }
            ConsumeVerdict::Consumed => {}
        }
    }

    fn bump_health(&self, f: impl FnOnce(&mut WorkerHealth)) {
        let mut h = self.health.lock().expect("health mutex poisoned");
        f(&mut h);
    }

    /// Step 5 of the pipeline — walk `DETECTED`/`CONFIRMING` orders against
    /// the tip and settle at `detected_block + confirmation_depth`.
    async fn run_confirmations(&self, tip: i64, out: &mut ScanOutcome, now: i64) {
        let in_flight = match find_in_flight_orders(&self.state.db).await {
            Ok(v) => v,
            Err(e) => {
                self.record_error("db in-flight read", &e.to_string());
                out.errors += 1;
                return;
            }
        };
        for order in in_flight {
            let Some(detected_block) = order.detected_block else {
                // Suspended by re-org recovery: the detection rode a segment
                // that the chain rewrote. It must NOT settle until the canonical
                // chain re-observes the transfer and re-arms the clock
                // (the replay path in [`WorkerEngine::rearm_from_replay`]).
                out.awaiting_reconfirm += 1;
                continue;
            };
            if tip >= detected_block + self.cfg.confirmation_depth {
                match self.settle_order(&order, now).await {
                    Ok(true) => {
                        out.settles += 1;
                        self.bump_health(|h| h.settles += 1);
                        println!(
                            "[engine] order {} SETTLED at depth {} (detected at block {detected_block})",
                            order.id, self.cfg.confirmation_depth
                        );
                    }
                    Ok(false) => {}
                    Err(e) => {
                        self.record_error("db settle", &e.to_string());
                        out.errors += 1;
                    }
                }
            } else if tip > detected_block && order.status == "DETECTED" {
                match promote_order(&self.state.db, &order.id, now).await {
                    Ok(true) => {
                        out.promotions += 1;
                        self.bump_health(|h| h.promotions += 1);
                    }
                    Ok(false) => {}
                    Err(e) => {
                        self.record_error("db promote", &e.to_string());
                        out.errors += 1;
                    }
                }
            }
        }
    }

    /// Settle one in-flight order — payload mirrors the mock-settle contract
    /// so the delivery path is byte-identical across both settlement sources.
    async fn settle_order(&self, order: &OrderRow, now: i64) -> store_db::DbResult<bool> {
        let product = self
            .state
            .db
            .find_product_by_id(&order.product_id)
            .await?
            .ok_or_else(|| {
                store_db::DbError::Configuration(format!(
                    "product {} behind order {} disappeared",
                    order.product_id, order.id
                ))
            })?;
        let payload = json!({
            "order_id": order.id,
            "product_id": product.id,
            "email": order.email,
            "r2_key": product.r2_key,
            "amount_micro": order.paid_amount.unwrap_or(order.expected_amount),
            "tx_hash": order.tx_hash,
        });
        settle_in_flight(&self.state.db, &order.id, &payload, now).await
    }

    /// The janitor — sweep every `PENDING` order past its payment window.
    pub async fn janitor_sweep(&self) -> u64 {
        let now = util::unix_now();
        match self.state.db.expire_stale_orders(now).await {
            Ok(n) => {
                if n > 0 {
                    println!("[janitor] expired {n} stale order(s)");
                }
                n
            }
            Err(e) => {
                self.record_error("db janitor", &e.to_string());
                0
            }
        }
    }
}

/// Pad a 20-byte address into a 32-byte log topic for node-side filtering.
fn padded_address(addr_lower: &str) -> String {
    let body = addr_lower.trim_start_matches("0x");
    format!("0x{}{body}", "0".repeat(24))
}

#[cfg(test)]
mod tests {
    use super::*;
    use store_money::micro::MICROS_PER_UNIT;

    fn order(id: &str, expected: i64, paid: Option<i64>, created: i64) -> OrderRow {
        OrderRow {
            id: id.to_owned(),
            product_id: "p".to_owned(),
            email: None,
            status: "PENDING".to_owned(),
            expected_amount: expected,
            paid_amount: paid,
            deposit_address: "0xdead".to_owned(),
            tx_hash: None,
            session_token: "tok".to_owned(),
            created_at: created,
            expires_at: created + 1_800,
            detected_at: None,
            detected_block: None,
        }
    }

    #[test]
    fn ladder_settles_the_exact_jitter_band_first() {
        let a = order("a", 10_034_567, None, 1);
        let b = order("b", 10_034_568, None, 2);
        let cands = [a, b];
        // exact
        assert_eq!(pick_match(&cands, 10_034_568), MatchDecision::Settle(1));
        // within the five-cent margin → settle the oldest
        assert_eq!(pick_match(&cands, 10_034_520), MatchDecision::Settle(0));
        assert_eq!(
            pick_match(&cands, 10_034_567 - UNDERPAYMENT_TOLERANCE_MICROS),
            MatchDecision::Settle(0)
        );
        // one micro below the margin → partial to closest-above
        assert_eq!(
            pick_match(&cands, 10_034_567 - UNDERPAYMENT_TOLERANCE_MICROS - 1),
            MatchDecision::Partial(0)
        );
    }

    #[test]
    fn ladder_accepts_overpay_as_tip_and_credits_partials() {
        let a = order("a", 10_000_000, None, 1);
        let b = order("b", 12_500_000, None, 2);
        let cands = [a, b];
        // A chunk toward a higher order beats a tip interpretation
        assert_eq!(pick_match(&cands, 12_400_000), MatchDecision::Partial(1));
        assert_eq!(pick_match(&cands, 11_000_000), MatchDecision::Partial(1));
        // A transfer above every expectation is a tip on the closest below
        assert_eq!(pick_match(&cands, 13_000_000), MatchDecision::Overpay(1));
        // Single order, pure tip above it
        let solo = [order("s", 10_000_000, None, 1)];
        assert_eq!(pick_match(&solo, 11_000_000), MatchDecision::Overpay(0));
        // one USDT against a ten-USDT order is a chunk, never a settle
        assert_eq!(pick_match(&cands, MICROS_PER_UNIT), MatchDecision::Partial(0));
        // zero-value noise parks
        assert_eq!(pick_match(&cands, 0), MatchDecision::Unmatched);
        assert_eq!(pick_match(&cands, -1), MatchDecision::Unmatched);
        assert_eq!(pick_match(&[], 5), MatchDecision::Unmatched);
    }

    #[test]
    fn ladder_completes_chunked_payments_on_cumulative() {
        // Guest pays 19_990_000 then 50_000 (completing within the 5¢ margin):
        // chunk 1 → Partial, chunk 2 → Partial again (gate checked on cumulative).
        let a = order("a", 20_000_000, Some(19_990_000), 1);
        let cands = [a];
        assert_eq!(pick_match(&cands, 50_000), MatchDecision::Partial(0));
        assert_eq!(pick_match(&cands, 19_000_000), MatchDecision::Partial(0));
        // a single transfer inside the band settles in one shot
        assert_eq!(pick_match(&cands, 20_000_000), MatchDecision::Settle(0));
    }

    #[test]
    fn padded_address_pads_to_the_topic_shape() {
        assert_eq!(
            padded_address("0xd1220a0cf47c7b9be7a2e6ba89f429762e7b9adb"),
            format!("0x{}d1220a0cf47c7b9be7a2e6ba89f429762e7b9adb", "0".repeat(24))
        );
        assert_eq!(
            padded_address("0xdead"),
            format!("0x{}dead", "0".repeat(24))
        );
    }
}
