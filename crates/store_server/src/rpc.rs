//! The resilient JSON-RPC listener transport — Base Mainnet, zero web3 crates.
//!
//! * dual endpoint mandate: every call runs against `0X_RPC_URL_PRIMARY` and,
//!   once the primary exhausts its rounds, against `0X_RPC_URL_FALLBACK`;
//! * exponential backoff with random jitter on HTTP 429 / transport errors —
//!   the 2 s → 4 s → 8 s → 16 s → 30 s-cap schedule from the directive;
//! * the three methods the scanner needs: [`RpcClient::eth_block_number`],
//!   [`RpcClient::eth_get_logs`], [`RpcClient::eth_get_block_by_number`];
//! * hex quantities (`0x…`) are parsed natively — no ethers/alloy anywhere.
//!
//! Facts pinned from public sources (Uniswap default token list, chainlist):
//! Base Mainnet `chainId` = 8453, canonical USDT on Base =
//! `0xfde4C96c8593536E31F229EA8f37b2ADa2699bb2` with **6 decimals** — the
//! raw uint256 amount is already micro-USDT in our wire layer.

use std::fmt;
use std::time::Duration;

use serde_json::{json, Value};

use crate::config::BootError;

/// Base Mainnet chain id — the `scanner_state` key (chainlist / etherscan).
pub const CHAIN_BASE_MAINNET: i64 = 8_453;

/// Canonical USDT (Tether USD) on Base — Uniswap default token list, decimals 6.
/// Lowercase comparisons happen against [`RpcClient`]-normalized values.
pub const BASE_USDT_CONTRACT: &str = "0xfde4C96c8593536E31F229EA8f37b2ADa2699bb2";

/// Confirmation depth default — a detection settles after this many blocks.
pub const DEFAULT_CONFIRMATION_DEPTH: i64 = 3;

/// `balanceOf(address)` selector — `keccak("balanceOf(address)")[0..4]`, the
/// canonical ERC-20 read. Used by the Zero-Hot-Key treasury inspection: an
/// `eth_call` can never move funds, by protocol design.
pub const BALANCE_OF_SELECTOR: &str = "0x70a08231";

/// Backoff schedule bases (ms): 2 s, 4 s, 8 s, 16 s, then the 30 s hard cap.
const BACKOFF_BASE_MS: [u64; 5] = [2_000, 4_000, 8_000, 16_000, 30_000];

/// Backoff jitter half-width — ±25 % of the base delay.
const BACKOFF_JITTER_NUM: u64 = 1;
const BACKOFF_JITTER_DEN: u64 = 4;

/// JSON-RPC round trips per endpoint before switching to the fallback.
const ROUNDS_PER_ENDPOINT: u32 = 2;

/// Per-request HTTP timeout.
const HTTP_TIMEOUT: Duration = Duration::from_secs(10);

/// RPC-layer error — fail-closed, honest reasons only.
#[derive(Debug)]
pub enum RpcError {
    /// Malformed endpoint URL / unreachable client construction.
    Config(String),
    /// Transport failure after every round on both endpoints.
    Network(String),
    /// The node answered with a JSON-RPC error payload.
    Node(String),
    /// The node answered with something that is not a JSON-RPC result.
    Protocol(String),
    /// A hex quantity does not fit the target integer.
    Overflow(String),
}

impl fmt::Display for RpcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Config(m) => write!(f, "RPC configuration error: {m}"),
            Self::Network(m) => write!(f, "RPC unreachable on both endpoints: {m}"),
            Self::Node(m) => write!(f, "node rejected the call: {m}"),
            Self::Protocol(m) => write!(f, "unexpected JSON-RPC payload: {m}"),
            Self::Overflow(m) => write!(f, "hex quantity out of range: {m}"),
        }
    }
}

impl std::error::Error for RpcError {}

impl From<reqwest::Error> for RpcError {
    fn from(e: reqwest::Error) -> Self {
        Self::Network(e.to_string())
    }
}

/// The worker's RPC settings — parsed from the Step-2 environment contract.
#[derive(Debug, Clone)]
pub struct RpcConfig {
    /// Primary JSON-RPC endpoint (required).
    pub primary: String,
    /// Fallback JSON-RPC endpoint (required — the dual-endpoint mandate).
    pub fallback: String,
    /// Blocks a detection must stand before settlement (1..=64).
    pub confirmation_depth: i64,
}

impl RpcConfig {
    /// Fail-closed bootstrap of the worker's chain variables.
    /// `0X_RPC_URL_PRIMARY` / `0X_RPC_URL_FALLBACK` are required;
    /// `0X_CONFIRMATION_DEPTH` is optional and defaults to 3.
    ///
    /// # Errors
    /// [`BootError`] naming the offending variable with an honest reason.
    pub fn from_env() -> Result<Self, BootError> {
        let primary = std::env::var("0X_RPC_URL_PRIMARY").unwrap_or_default();
        let fallback = std::env::var("0X_RPC_URL_FALLBACK").unwrap_or_default();
        let mut missing: Vec<&'static str> = Vec::new();
        if primary.trim().is_empty() {
            missing.push("0X_RPC_URL_PRIMARY");
        }
        if fallback.trim().is_empty() {
            missing.push("0X_RPC_URL_FALLBACK");
        }
        if !missing.is_empty() {
            return Err(BootError::MissingVars(missing));
        }
        for (name, url) in [("\"0X_RPC_URL_PRIMARY\"", &primary), ("\"0X_RPC_URL_FALLBACK\"", &fallback)] {
            let u = url.trim();
            if !u.starts_with("https://") && !u.starts_with("http://") {
                return Err(BootError::Invalid(
                    "0X_RPC_URL_PRIMARY",
                    format!("{name} must be an http(s) endpoint, got {u:?}"),
                ));
            }
        }
        let depth = match std::env::var("0X_CONFIRMATION_DEPTH") {
            Ok(v) if !v.trim().is_empty() => v
                .trim()
                .parse::<i64>()
                .map_err(|_| BootError::Invalid("0X_CONFIRMATION_DEPTH", "must be an integer".into()))?,
            _ => DEFAULT_CONFIRMATION_DEPTH,
        };
        if !(1..=64).contains(&depth) {
            return Err(BootError::Invalid(
                "0X_CONFIRMATION_DEPTH",
                "must be 1..=64 blocks".into(),
            ));
        }
        Ok(Self {
            primary: primary.trim().to_owned(),
            fallback: fallback.trim().to_owned(),
            confirmation_depth: depth,
        })
    }
}

/// One JSON-RPC log entry the scanner consumes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RpcLog {
    /// Emitted contract (lowercased by the parser).
    pub address: String,
    /// Block height.
    pub block_number: i64,
    /// `0x` + 64-hex transaction hash.
    pub tx_hash: String,
    /// Log position inside the receipt.
    pub log_index: i64,
    /// Raw topics (`0x` + 64 hex each).
    pub topics: Vec<String>,
    /// Raw data word (`0x` + 64 hex for ERC-20 transfers).
    pub data: String,
}

/// One block header (hex fields already parsed).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RpcBlockHeader {
    /// Block height.
    pub number: i64,
    /// `0x` + 64-hex block hash.
    pub hash: String,
    /// `0x` + 64-hex parent hash.
    pub parent_hash: String,
}

/// The dual-endpoint JSON-RPC client — the only network-facing object of the
/// worker. All hex decoding is native (`hex` crate), all event decoding is
/// native ([`store_money::evm`]).
#[derive(Debug, Clone)]
pub struct RpcClient {
    primary: String,
    fallback: String,
    http: reqwest::Client,
}

impl RpcClient {
    /// Build a client over the two endpoints.
    ///
    /// # Errors
    /// [`RpcError::Config`] when either URL is not http(s) or the TLS client
    /// cannot be constructed.
    pub fn new(primary: &str, fallback: &str) -> Result<Self, RpcError> {
        for u in [primary, fallback] {
            let u = u.trim();
            if !u.starts_with("https://") && !u.starts_with("http://") {
                return Err(RpcError::Config(format!(
                    "endpoint must be http(s), got {u:?}"
                )));
            }
        }
        let http = reqwest::Client::builder()
            .timeout(HTTP_TIMEOUT)
            .build()
            .map_err(|e| RpcError::Config(format!("HTTP client construction failed: {e}")))?;
        Ok(Self {
            primary: primary.trim().to_owned(),
            fallback: fallback.trim().to_owned(),
            http,
        })
    }

    /// One JSON-RPC call with the full resilience policy: `ROUNDS_PER_ENDPOINT`
    /// rounds per endpoint, alternating primary → fallback, with the
    /// jittered exponential schedule between rounds on 429/transport errors.
    /// A JSON-RPC *error payload* is deterministic — returned immediately as
    /// [`RpcError::Node`], the worker tick simply retries next round.
    ///
    /// # Errors
    /// [`RpcError::Network`] after every round on both endpoints,
    /// [`RpcError::Node`] / [`RpcError::Protocol`] on honest node answers.
    pub async fn call(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        let body = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": method,
            "params": params,
        });
        let mut last_err = String::from("no attempt made");
        for round in 0..ROUNDS_PER_ENDPOINT {
            for endpoint in [&self.primary, &self.fallback] {
                match self.try_call(endpoint, &body).await {
                    Ok(v) => return Ok(v),
                    Err(RpcError::Node(m)) => return Err(RpcError::Node(m)),
                    Err(RpcError::Network(m)) => last_err = m,
                    Err(e) => last_err = e.to_string(),
                }
            }
            if round + 1 < ROUNDS_PER_ENDPOINT {
                let rand = draw_rand_u32().map_err(|e| RpcError::Network(e.to_string()))?;
                tokio::time::sleep(Duration::from_millis(backoff_delay_millis(round, rand))).await;
            }
        }
        Err(RpcError::Network(last_err))
    }

    /// Single request/response round against one endpoint.
    async fn try_call(&self, endpoint: &str, body: &Value) -> Result<Value, RpcError> {
        let resp = self
            .http
            .post(endpoint)
            .header("content-type", "application/json")
            .body(body.to_string())
            .send()
            .await?;
        let status = resp.status();
        if status.as_u16() == 429 || status.is_server_error() {
            return Err(RpcError::Network(format!("HTTP {status} from {endpoint}")));
        }
        if !status.is_success() {
            return Err(RpcError::Protocol(format!(
                "HTTP {status} from {endpoint} — non-429 client failure"
            )));
        }
        let payload: Value = serde_json::from_str(&resp.text().await?).map_err(|e| {
            RpcError::Protocol(format!("non-JSON body from {endpoint}: {e}"))
        })?;
        if let Some(err) = payload.get("error") {
            return Err(RpcError::Node(
                err.get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown node error")
                    .to_owned(),
            ));
        }
        match payload.get("result") {
            Some(v) => Ok(v.clone()),
            None => Err(RpcError::Protocol(format!(
                "payload carries neither result nor error from {endpoint}"
            ))),
        }
    }

    /// `eth_blockNumber()` — current tip.
    ///
    /// # Errors
    /// Anything [`RpcClient::call`] raises, plus [`RpcError::Overflow`].
    pub async fn eth_block_number(&self) -> Result<i64, RpcError> {
        let result = self.call("eth_blockNumber", json!([])).await?;
        let qty = result
            .as_str()
            .ok_or_else(|| RpcError::Protocol("eth_blockNumber result is not a string".into()))?;
        parse_hex_qty(qty)
    }

    /// `eth_getLogs(from, to, address, topics)` — logs of `address` matching
    /// `topics` (use `Value::Null` for a wildcard topic position).
    ///
    /// # Errors
    /// Anything [`RpcClient::call`] raises, plus [`RpcError::Protocol`] on
    /// malformed log fields.
    pub async fn eth_get_logs(
        &self,
        from_block: i64,
        to_block: i64,
        address: &str,
        topics: &[Value],
    ) -> Result<Vec<RpcLog>, RpcError> {
        let params = json!([{
            "fromBlock": hex_qty(from_block)?,
            "toBlock": hex_qty(to_block)?,
            "address": address,
            "topics": topics,
        }]);
        let arr = self
            .call("eth_getLogs", params)
            .await?
            .as_array()
            .cloned()
            .ok_or_else(|| RpcError::Protocol("eth_getLogs result is not an array".into()))?;
        let mut logs = Vec::with_capacity(arr.len());
        for raw in arr {
            let topics: Vec<String> = raw
                .get("topics")
                .and_then(Value::as_array)
                .map_or_default(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect());
            let address = raw
                .get("address")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::Protocol("log without address".into()))?
                .to_ascii_lowercase();
            let tx_hash = raw
                .get("transactionHash")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::Protocol("log without transactionHash".into()))?
                .to_owned();
            let data = raw
                .get("data")
                .and_then(Value::as_str)
                .unwrap_or("0x")
                .to_owned();
            logs.push(RpcLog {
                address,
                block_number: parse_hex_qty(
                    raw.get("blockNumber")
                        .and_then(Value::as_str)
                        .ok_or_else(|| RpcError::Protocol("log without blockNumber".into()))?,
                )?,
                tx_hash,
                log_index: parse_hex_qty(
                    raw.get("logIndex")
                        .and_then(Value::as_str)
                        .ok_or_else(|| RpcError::Protocol("log without logIndex".into()))?,
                )?,
                topics,
                data,
            });
        }
        Ok(logs)
    }

    /// `eth_getBlockByNumber(number, false)` — header only, no receipts.
    ///
    /// # Errors
    /// Anything [`RpcClient::call`] raises, plus [`RpcError::Protocol`] on
    /// malformed header fields.
    pub async fn eth_get_block_by_number(&self, number: i64) -> Result<RpcBlockHeader, RpcError> {
        let raw = self
            .call("eth_getBlockByNumber", json!([hex_qty(number)?, false]))
            .await?;
        if raw.is_null() {
            return Err(RpcError::Protocol(format!("block {number} not found on the node")));
        }
        Ok(RpcBlockHeader {
            number: parse_hex_qty(
                raw.get("number")
                    .and_then(Value::as_str)
                    .ok_or_else(|| RpcError::Protocol("header without number".into()))?,
            )?,
            hash: raw
                .get("hash")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::Protocol("header without hash".into()))?
                .to_owned(),
            parent_hash: raw
                .get("parentHash")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::Protocol("header without parentHash".into()))?
                .to_owned(),
        })
    }

    /// `eth_call(to, data, "latest")` — a read-only contract invocation: it
    /// executes against the node's state and can never emit a transaction,
    /// spend gas, or move funds. The backbone of the Zero-Hot-Key treasury.
    ///
    /// # Errors
    /// Anything [`RpcClient::call`] raises, plus [`RpcError::Protocol`] on a
    /// non-string result.
    pub async fn eth_call(&self, to: &str, data: &str) -> Result<String, RpcError> {
        let result = self
            .call("eth_call", json!([{"to": to, "data": data}, "latest"]))
            .await?;
        result
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| RpcError::Protocol("eth_call result is not a string".into()))
    }

    /// Read-only ERC-20 `balanceOf` on the canonical Base USDT for the store's
    /// deposit address. The raw result is already micro-USDT (6 decimals — the
    /// scaling identity), guarded into the i64 wire range. Strict word shape:
    /// anything but a full `0x` + 64-hex word is a protocol error.
    ///
    /// # Errors
    /// Anything [`RpcClient::eth_call`] raises, plus [`RpcError::Overflow`].
    pub async fn usdt_balance_of(&self, deposit_address: &str) -> Result<i64, RpcError> {
        let raw = self
            .eth_call(BASE_USDT_CONTRACT, &balance_of_calldata(deposit_address))
            .await?;
        if raw.len() != 66 || !raw[2..].bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(RpcError::Protocol(format!(
                "balanceOf returned a {}-char word, expected 0x + 64 hex",
                raw.len()
            )));
        }
        parse_hex_qty(&raw)
    }
}

/// The ABI calldata for `balanceOf(address)` — the 4-byte selector plus one
/// left-padded 32-byte address word (72 hex chars after `0x`).
#[must_use]
pub fn balance_of_calldata(address: &str) -> String {
    let body = address.trim().trim_start_matches("0x").to_ascii_lowercase();
    format!("{BALANCE_OF_SELECTOR}{}{body}", "0".repeat(24))
}

/// Draw 32 bits of OS entropy for the backoff jitter.
fn draw_rand_u32() -> Result<u32, getrandom::Error> {
    let mut buf = [0_u8; 4];
    getrandom::fill(&mut buf)?;
    Ok(u32::from_le_bytes(buf))
}

/// Native hex quantity parser — `0x` + hex into `i64`, fail-closed on empty,
/// non-hex, or overflowing payloads (never wraps, never truncates).
///
/// # Errors
/// [`RpcError::Overflow`] with an honest reason.
pub fn parse_hex_qty(s: &str) -> Result<i64, RpcError> {
    let body = s
        .trim()
        .strip_prefix("0x")
        .ok_or_else(|| RpcError::Overflow(format!("{s:?} lacks the 0x prefix")))?;
    if body.is_empty() {
        return Err(RpcError::Overflow("empty hex quantity".into()));
    }
    let mag = u64::from_str_radix(body, 16)
        .map_err(|_| RpcError::Overflow(format!("{s:?} is not a hex quantity")))?;
    i64::try_from(mag).map_err(|_| RpcError::Overflow(format!("{s:?} exceeds i64")))
}

/// Format an `i64` as a JSON-RPC hex quantity.
fn hex_qty(n: i64) -> Result<String, RpcError> {
    if n < 0 {
        return Err(RpcError::Overflow(format!("negative block number {n}")));
    }
    Ok(format!("0x{n:x}"))
}

/// The jittered exponential backoff schedule — pure function so the timing
/// policy is unit-testable without a network: base 2 s → 4 s → 8 s → 16 s →
/// 30 s cap, each delayed by ±25 % of its base from fresh OS entropy.
#[must_use]
pub fn backoff_delay_millis(round: u32, rand: u32) -> u64 {
    let base = BACKOFF_BASE_MS
        .get(round as usize)
        .copied()
        .unwrap_or(BACKOFF_BASE_MS[BACKOFF_BASE_MS.len() - 1]);
    // rand spread over [-25 %, +25 %): scale 0..=u32::MAX onto ±base/4.
    let span = base * BACKOFF_JITTER_NUM / BACKOFF_JITTER_DEN; // 25 % of base
    let offset = u64::from(rand) % (2 * span + 1);
    (base - span).saturating_add(offset)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base_facts_are_the_pinned_public_values() {
        // Chain id + canonical USDT (Uniswap default token list @ chain 8453).
        assert_eq!(CHAIN_BASE_MAINNET, 8_453);
        assert_eq!(
            BASE_USDT_CONTRACT.to_ascii_lowercase(),
            "0xfde4c96c8593536e31f229ea8f37b2ada2699bb2"
        );
        assert_eq!(DEFAULT_CONFIRMATION_DEPTH, 3);
    }

    #[test]
    fn hex_qty_parsing_is_native_and_strict() {
        assert_eq!(parse_hex_qty("0x0").unwrap(), 0);
        assert_eq!(parse_hex_qty("0x10").unwrap(), 16);
        assert_eq!(parse_hex_qty("0x2105").unwrap(), 8_453);
        assert_eq!(parse_hex_qty(" 0x2a ").unwrap(), 42);
        assert!(parse_hex_qty("16").is_err(), "missing 0x");
        assert!(parse_hex_qty("0x").is_err(), "empty body");
        assert!(parse_hex_qty("0xg").is_err(), "non-hex");
        assert!(parse_hex_qty("0xFFFFFFFFFFFFFFFF").is_err(), "> i64");
        assert!(parse_hex_qty("").is_err());
    }

    #[test]
    fn hex_qty_formatting_round_trips() {
        for n in [0_i64, 1, 8_453, 123_456_789] {
            assert_eq!(parse_hex_qty(&hex_qty(n).unwrap()).unwrap(), n);
        }
        assert!(hex_qty(-1).is_err());
    }

    #[test]
    fn backoff_schedule_is_2_4_8_16_30_with_jitter() {
        // Bases (jitter collapses to the base itself at the extremes we test):
        assert_eq!(backoff_delay_millis(0, 0), 1_500); // 2 s − 25 %
        assert!(backoff_delay_millis(0, u32::MAX) <= 2_500); // 2 s + 25 %
        assert_eq!(backoff_delay_millis(1, 0), 3_000);
        assert_eq!(backoff_delay_millis(2, 0), 6_000);
        assert_eq!(backoff_delay_millis(3, 0), 12_000);
        assert_eq!(backoff_delay_millis(4, 0), 22_500); // 30 s − 25 %
        // Everything stays inside ±25 % of its base and the schedule caps.
        for round in 0..8_u32 {
            for rand in [0_u32, 1, 7, 123_456, u32::MAX] {
                let base = BACKOFF_BASE_MS
                    .get(round as usize)
                    .copied()
                    .unwrap_or(30_000);
                let d = backoff_delay_millis(round, rand);
                assert!(d >= base * 3 / 4 && d <= base + base / 4, "round {round} rand {rand} → {d}");
            }
        }
    }

    #[test]
    fn rpc_config_boot_fails_closed() {
        // Absent both → named.
        std::env::remove_var("0X_RPC_URL_PRIMARY");
        std::env::remove_var("0X_RPC_URL_FALLBACK");
        std::env::remove_var("0X_CONFIRMATION_DEPTH");
        let e = RpcConfig::from_env().unwrap_err();
        assert!(e.to_string().contains("0X_RPC_URL_PRIMARY"));
        assert!(e.to_string().contains("0X_RPC_URL_FALLBACK"));
        // Bad scheme → named with reason.
        std::env::set_var("0X_RPC_URL_PRIMARY", "ftp://nope");
        std::env::set_var("0X_RPC_URL_FALLBACK", "https://ok.example");
        let e = RpcConfig::from_env().unwrap_err();
        assert!(e.to_string().contains("must be an http(s) endpoint"));
        // Depth bounds.
        std::env::set_var("0X_RPC_URL_PRIMARY", "https://a.example");
        std::env::set_var("0X_CONFIRMATION_DEPTH", "0");
        assert!(RpcConfig::from_env().is_err());
        std::env::set_var("0X_CONFIRMATION_DEPTH", "65");
        assert!(RpcConfig::from_env().is_err());
        // Happy path + default depth.
        std::env::remove_var("0X_CONFIRMATION_DEPTH");
        let cfg = RpcConfig::from_env().unwrap();
        assert_eq!(cfg.confirmation_depth, 3);
        assert_eq!(cfg.fallback, "https://ok.example");
        std::env::remove_var("0X_RPC_URL_PRIMARY");
        std::env::remove_var("0X_RPC_URL_FALLBACK");
    }

    #[test]
    fn client_rejects_non_http_endpoints() {
        assert!(RpcClient::new("https://a.example", "https://b.example").is_ok());
        assert!(RpcClient::new("http://127.0.0.1:1", "http://127.0.0.1:2").is_ok());
        assert!(RpcClient::new("ftp://a.example", "https://b.example").is_err());
        assert!(RpcClient::new("", "https://b.example").is_err());
    }

    #[test]
    fn balance_of_calldata_encodes_the_canonical_shape() {
        let cd = balance_of_calldata("0xD1220A0cf47c7B9Be7A2E6BA89F429762e7b9aDb");
        assert_eq!(cd.len(), 2 + 8 + 64, "0x + selector + one padded word");
        assert!(cd.starts_with(BALANCE_OF_SELECTOR));
        assert_eq!(&cd[10..34], "0".repeat(24).as_str(), "12 zero bytes of address padding");
        assert_eq!(
            &cd[34..],
            "d1220a0cf47c7b9be7a2e6ba89f429762e7b9adb",
            "the address body is lowercased, no 0x"
        );
        // uniform-case addresses pass through unchanged
        let lower = balance_of_calldata("0xd1220a0cf47c7b9be7a2e6ba89f429762e7b9adb");
        assert_eq!(lower, cd);
    }
}
