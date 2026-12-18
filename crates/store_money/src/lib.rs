#![forbid(unsafe_code)]
//! `store_money` — the 0x money kernel.
//!
//! Golden primitives transplanted from `ImXLLM/OneRing` (commit `51a8e8fe`):
//!  * [`ccxt_core`] — the exact `Precise` `i128` decimal engine + `decimal_to_precision`
//!    (port of ccxt `Precise.ts` / `number.ts` — no float ever touches money or price).
//!  * [`micro`] — the micro-USDT wire layer: strict `parse_usdt` (`OneRing` custody
//!    contract), the Step-1 floating-cent payment jitter (visible cents:
//!    +$0.01..=+$0.25) and the spec-9B five-cent underpayment tolerance gate.
//!  * [`evm`] — EVM address validation with EIP-55 checksums (`OneRing` `validate_bsc`
//!    port; keccak-256 via `tiny-keccak` per the Layer-0 "do not roll your own
//!    crypto" mandate).
//!
//! Dependency hygiene note: `OneRing` carried `thiserror`; here the same fail-closed
//! error semantics are hand-rolled `Display` impls — zero proc-macro cost, same
//! guarantees, faster cold builds.

pub mod ccxt_core;
pub mod evm;
pub mod micro;
