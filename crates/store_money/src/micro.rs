//! The micro-USDT wire layer — 10⁻⁶ fixed-point money, zero floats.
//!
//! Wire contract (`OneRing` custody design): USDT amounts on the wire are decimal
//! strings with ≤ 6 decimal places; storage is scaled in `micro-USDT` (`i64`) —
//! "no float on money" is structural, not aspirational.
//!
//! Step-1 additions on top of the transplanted engine:
//!  * floating-cent payment jitter — a per-order visible-cent offset
//!    (+$0.01..=+$0.25, Layer-0 spec) so every order carries a unique on-chain
//!    amount that standard mobile wallets can actually type (they cannot type
//!    6-decimal micro amounts);
//!  * the spec-9B settlement gate — a five-cent underpayment tolerance.

use std::fmt;

/// Micro-units per whole USDT — `10⁻⁶` fixed point.
pub const MICROS_PER_UNIT: i64 = 1_000_000;

/// Floating-cent jitter floor — `+$0.01` (10,000 micro-USDT).
pub const JITTER_MIN_MICROS: i64 = 10_000;

/// Floating-cent jitter ceiling — `+$0.25` (250,000 micro-USDT).
pub const JITTER_MAX_MICROS: i64 = 250_000;

/// Spec-9B underpayment tolerance — five cents (50,000 micro-USDT).
/// A payment counts as settled when `paid ≥ expected − 50_000`; overpayment is a tip.
pub const UNDERPAYMENT_TOLERANCE_MICROS: i64 = 50_000;

/// Jitter window span — `240_001` distinct visible-cent offsets
/// (`JITTER_MAX_MICROS − JITTER_MIN_MICROS + 1`, unit-tested against the consts).
const JITTER_SPAN: u32 = 240_001;

/// Micro-layer error — fail-closed; never returns a wrong value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MicroError {
    /// The input is not a strict decimal USDT string.
    Parse(String),
    /// `i64`/`u128` overflow — the operation is rejected.
    Overflow,
    /// A semantically meaningless amount (zero/negative price).
    OutOfRange,
    /// Jitter outside the Step-1 visible-cent window `[$0.01, $0.25]`.
    BadJitter,
}

impl fmt::Display for MicroError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Parse(m) => write!(f, "invalid USDT amount: {m}"),
            Self::Overflow => f.write_str("micro-USDT overflow"),
            Self::OutOfRange => f.write_str("amount out of range"),
            Self::BadJitter => {
                f.write_str("jitter outside the visible-cent window [+0.01, +0.25] USDT")
            }
        }
    }
}

impl std::error::Error for MicroError {}

/// TRANSPLANT — `OneRing` `kian-wallet::parse_usdt` (crates/wallet/src/lib.rs @ `4f04b564`):
/// parse a USDT amount string — decimal with ≤ 6 decimal places and > 0; output micro-USDT.
/// No floats, no negatives, no zero, no exponent.
///
/// # Errors
/// [`MicroError::Parse`] on any malformed shape or out-of-range value.
pub fn parse_usdt(amount: &str) -> Result<i64, MicroError> {
    let fail = |d: &str| MicroError::Parse(d.to_owned());
    let (whole, frac) = amount.split_once('.').map_or((amount, ""), |(w, f)| (w, f));
    if whole.is_empty() && frac.is_empty() {
        return Err(fail("empty amount"));
    }
    if whole.chars().any(|c| !c.is_ascii_digit()) || frac.chars().any(|c| !c.is_ascii_digit()) {
        return Err(fail("not a decimal string"));
    }
    if frac.len() > 6 {
        return Err(fail("at most 6 decimal places"));
    }
    let whole_val: u64 = if whole.is_empty() {
        0
    } else {
        whole.parse().map_err(|_| fail("too large"))?
    };
    let mut micro: u128 = u128::from(whole_val) * 1_000_000;
    if !frac.is_empty() {
        let padded = format!("{frac:0<6}");
        micro += padded.parse::<u128>().map_err(|_| fail("too large"))?;
    }
    if micro == 0 {
        return Err(fail("zero amount is meaningless"));
    }
    i64::try_from(micro).map_err(|_| fail("out of range"))
}

/// Format micro-USDT as a canonical decimal string (trailing zeros stripped, ≤ 6 dp).
#[must_use]
pub fn format_micro(micro: i64) -> String {
    let sign = if micro < 0 { "-" } else { "" };
    let mag = micro.unsigned_abs();
    let scale = MICROS_PER_UNIT.unsigned_abs();
    let units = mag / scale;
    let frac = mag % scale;
    if frac == 0 {
        format!("{sign}{units}")
    } else {
        let mut f = format!("{frac:06}");
        while f.ends_with('0') {
            f.pop();
        }
        format!("{sign}{units}.{f}")
    }
}

/// Checked addition in micro space.
///
/// # Errors
/// [`MicroError::Overflow`].
pub fn add_micro(a: i64, b: i64) -> Result<i64, MicroError> {
    a.checked_add(b).ok_or(MicroError::Overflow)
}

/// Checked subtraction in micro space.
///
/// # Errors
/// [`MicroError::Overflow`].
pub fn sub_micro(a: i64, b: i64) -> Result<i64, MicroError> {
    a.checked_sub(b).ok_or(MicroError::Overflow)
}

/// Apply the Step-1 floating-cent payment jitter — the order's unique on-chain amount.
///
/// # Errors
/// [`MicroError::BadJitter`] outside `[$0.01, $0.25]`; [`MicroError::OutOfRange`]
/// for a non-positive price; [`MicroError::Overflow`].
pub fn apply_payment_jitter(price_micro: i64, jitter_micro: i64) -> Result<i64, MicroError> {
    if !(JITTER_MIN_MICROS..=JITTER_MAX_MICROS).contains(&jitter_micro) {
        return Err(MicroError::BadJitter);
    }
    if price_micro <= 0 {
        return Err(MicroError::OutOfRange);
    }
    price_micro
        .checked_add(jitter_micro)
        .ok_or(MicroError::Overflow)
}

/// Map one `u32` of CSPRNG output onto the visible-cent jitter window.
/// Modulo bias against `2³²` is `≈ 2.8 × 10⁻⁵` — negligible for payment matching.
#[must_use]
pub fn jitter_from_u32(rand: u32) -> i64 {
    JITTER_MIN_MICROS + i64::from(rand % JITTER_SPAN)
}

/// Spec-9B settlement gate — accepted when `paid ≥ expected − 50_000` (five cents).
/// Zero/negative paid or expected is always rejected; overpayment is accepted (tip).
#[must_use]
pub fn is_settlement_accepted(expected_micro: i64, paid_micro: i64) -> bool {
    if expected_micro <= 0 || paid_micro <= 0 {
        return false;
    }
    paid_micro >= expected_micro.saturating_sub(UNDERPAYMENT_TOLERANCE_MICROS)
}

// ── tests ───────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_usdt_is_strict() {
        // OneRing transplant vectors
        assert_eq!(parse_usdt("1").unwrap(), 1_000_000);
        assert_eq!(parse_usdt("0.5").unwrap(), 500_000);
        assert_eq!(parse_usdt("1.234567").unwrap(), 1_234_567);
        assert!(parse_usdt("0.1234567").is_err(), "more than 6 decimals");
        assert!(parse_usdt("0").is_err(), "zero amount is meaningless");
        assert!(parse_usdt("-1").is_err());
        assert!(parse_usdt("").is_err());
        assert!(parse_usdt("1e3").is_err());
        assert!(parse_usdt("abc").is_err());
        assert_eq!(parse_usdt(".5").unwrap(), 500_000);
        assert_eq!(parse_usdt("10.00").unwrap(), 10_000_000);
        assert_eq!(parse_usdt("0.000001").unwrap(), 1);
    }

    #[test]
    fn format_micro_is_canonical() {
        assert_eq!(format_micro(10_000_000), "10");
        assert_eq!(format_micro(10_250_000), "10.25");
        assert_eq!(format_micro(1_234_567), "1.234567");
        assert_eq!(format_micro(500_000), "0.5");
        assert_eq!(format_micro(1), "0.000001");
        assert_eq!(format_micro(-1_000), "-0.001");
        assert_eq!(format_micro(0), "0");
    }

    #[test]
    fn parse_format_round_trip_is_lossless() {
        for micro in [1_i64, 999, 1_000_000, 10_000_000, 10_010_000, 10_250_000, 999_999_999] {
            let s = format_micro(micro);
            assert_eq!(parse_usdt(&s).unwrap(), micro, "round trip failed for {s}");
        }
    }

    #[test]
    fn floating_cent_jitter_is_visible_cent_level() {
        let price = 10_000_000_i64; // 10 USDT
        assert_eq!(apply_payment_jitter(price, JITTER_MIN_MICROS).unwrap(), 10_010_000);
        assert_eq!(apply_payment_jitter(price, JITTER_MAX_MICROS).unwrap(), 10_250_000);
        // outside the window — fail-closed
        assert!(apply_payment_jitter(price, JITTER_MIN_MICROS - 1).is_err());
        assert!(apply_payment_jitter(price, JITTER_MAX_MICROS + 1).is_err());
        assert!(apply_payment_jitter(price, 0).is_err());
        assert!(apply_payment_jitter(0, JITTER_MIN_MICROS).is_err());
        assert!(apply_payment_jitter(-1_000_000, JITTER_MIN_MICROS).is_err());
    }

    #[test]
    fn jitter_from_u32_stays_inside_the_window() {
        for rand in [0_u32, 1, 100, 240_000, u32::MAX, u32::MAX - 1] {
            let j = jitter_from_u32(rand);
            assert!(
                (JITTER_MIN_MICROS..=JITTER_MAX_MICROS).contains(&j),
                "jitter {j} escaped the window for rand {rand}"
            );
        }
        assert_eq!(jitter_from_u32(0), JITTER_MIN_MICROS);
        // the span const must match the window consts — structural guarantee
        assert_eq!(
            u32::try_from(JITTER_MAX_MICROS - JITTER_MIN_MICROS + 1).unwrap(),
            JITTER_SPAN
        );
    }

    #[test]
    fn spec_9b_settlement_gate_enforces_five_cent_margin() {
        let expected = 10_250_000_i64; // 10.25 USDT after jitter
        assert!(is_settlement_accepted(expected, expected), "exact pay");
        assert!(
            is_settlement_accepted(expected, expected + 1),
            "overpayment is a tip — accepted"
        );
        assert!(
            is_settlement_accepted(expected, expected - UNDERPAYMENT_TOLERANCE_MICROS),
            "boundary: exactly −5 cents accepted"
        );
        assert!(
            !is_settlement_accepted(expected, expected - UNDERPAYMENT_TOLERANCE_MICROS - 1),
            "−5 cents − 1 micro rejected"
        );
        assert!(!is_settlement_accepted(expected, 0));
        assert!(!is_settlement_accepted(expected, -1));
        assert!(!is_settlement_accepted(0, expected));
    }

    #[test]
    fn checked_math_never_panics() {
        assert_eq!(add_micro(1, 2).unwrap(), 3);
        assert!(add_micro(i64::MAX, 1).is_err());
        assert_eq!(sub_micro(3, 2).unwrap(), 1);
        assert!(sub_micro(i64::MIN, 1).is_err());
    }
}
