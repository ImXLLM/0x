//! STEP-4 PROPERTY TESTS — `store_money` under fuzz with shrinking.
//!
//! Deterministic unit tests pin the vectors; the properties below pin the
//! LAWS: parse/format is a lossless bijection over every representable micro
//! amount, the floating-cent jitter never escapes its visible-cent window no
//! matter what entropy says, the spec-9B gate agrees with its own boundary
//! definition for every `(expected, paid)` pair, and the checked math wraps
//! nothing, ever.

#![forbid(unsafe_code)]

use proptest::prelude::*;
use store_money::micro::{
    add_micro, apply_payment_jitter, format_micro, is_settlement_accepted, jitter_from_u32,
    parse_usdt, sub_micro, MicroError, JITTER_MAX_MICROS, JITTER_MIN_MICROS,
    UNDERPAYMENT_TOLERANCE_MICROS,
};

proptest! {
    /// Every representable micro amount survives the wire round trip exactly.
    #[test]
    fn parse_format_round_trip_never_loses_a_micro(micro in 1..=i64::MAX) {
        let wire = format_micro(micro);
        prop_assert!(wire.split('.').all(|part| part.bytes().all(|b| b.is_ascii_digit())));
        prop_assert_eq!(parse_usdt(&wire).unwrap(), micro);
    }

    /// Whatever the entropy draws, the jitter stays inside [+0.01, +0.25] and
    /// the applied total lands exactly `price + jitter` (or refuses to wrap).
    #[test]
    fn jitter_always_lands_inside_the_visible_cent_window(
        rand in proptest::prelude::any::<u32>(),
        price in 1..=1_000_000_000_000_i64,
    ) {
        let j = jitter_from_u32(rand);
        prop_assert!((JITTER_MIN_MICROS..=JITTER_MAX_MICROS).contains(&j), "jitter {j} escaped the window");
        match apply_payment_jitter(price, j) {
            Ok(total) => {
                prop_assert_eq!(total, price + j);
                prop_assert!(total > price, "the jitter is a positive visible-cent offset");
            }
            Err(MicroError::Overflow) => prop_assert!(false, "price {price} + {j} cannot overflow"),
            Err(e) => prop_assert!(false, "unexpected error {e:?}"),
        }
    }

    /// The settlement gate IS its boundary definition — for every pair.
    #[test]
    fn spec_9b_gate_matches_its_boundary_definition(
        expected in 1..=i64::MAX,
        paid in i64::MIN..=i64::MAX,
    ) {
        let accepted = is_settlement_accepted(expected, paid);
        let defined = paid > 0 && paid >= expected.saturating_sub(UNDERPAYMENT_TOLERANCE_MICROS);
        prop_assert_eq!(accepted, defined);
    }

    /// Checked math: exactly the `checked_*` semantics, never a panic, never a wrap.
    #[test]
    fn checked_math_never_panics_and_never_wraps(a in i64::MIN..=i64::MAX, b in i64::MIN..=i64::MAX) {
        match add_micro(a, b) {
            Ok(v) => prop_assert_eq!(v, a.checked_add(b).unwrap()),
            Err(MicroError::Overflow) => prop_assert!(a.checked_add(b).is_none()),
            Err(e) => prop_assert!(false, "unexpected {e:?}"),
        }
        match sub_micro(a, b) {
            Ok(v) => prop_assert_eq!(v, a.checked_sub(b).unwrap()),
            Err(MicroError::Overflow) => prop_assert!(a.checked_sub(b).is_none()),
            Err(e) => prop_assert!(false, "unexpected {e:?}"),
        }
    }

    /// The wire parser accepts exactly the strict decimal shapes (a leading
    /// `.` is the decimal separator, not junk) and refuses everything else —
    /// fuzzed across arbitrary ASCII junk prefixes.
    #[test]
    fn parse_usdt_accepts_exactly_the_strict_decimal_shapes(
        junk_prefix in "(e|-|\\+|[a-z])*",
        whole in "[0-9]{0,12}",
        dot in proptest::bool::ANY,
        frac in "[0-9]{0,6}",
    ) {
        let candidate = format!("{junk_prefix}{whole}{}{frac}", if dot { "." } else { "" });
        match parse_usdt(&candidate) {
            Ok(micro) => {
                prop_assert!(junk_prefix.is_empty(), "junk prefix must reject: {candidate}");
                prop_assert!(micro > 0, "zero is meaningless: {candidate}");
                let reconstructed = format_micro(micro);
                prop_assert_eq!(parse_usdt(&reconstructed).unwrap(), micro);
            }
            Err(MicroError::Parse(_)) => {
                // rejection must be justified: junk present, empty, > 6 dp,
                // all-zero, or a magnitude that cannot fit the i64 micro range
                let (w, _) = candidate
                    .split_once('.')
                    .unwrap_or((candidate.as_str(), ""));
                let overflow_justified = match w.parse::<u128>() {
                    Ok(v) => v.saturating_mul(1_000_000) > i64::MAX as u128,
                    Err(_) => true, // more digits than u64 — unrepresentable
                };
                let justified = !junk_prefix.is_empty()
                    || (whole.is_empty() && frac.is_empty())
                    || frac.len() > 6
                    || candidate.bytes().all(|b| b == b'0' || b == b'.')
                    || overflow_justified;
                prop_assert!(justified, "unjustified rejection of {candidate:?}");
            }
            Err(e) => prop_assert!(false, "unexpected {e:?} for {candidate:?}"),
        }
    }
}
