//! TRANSPLANT — `ImXLLM/OneRing` `crates/wallet/src/ccxt_core.rs` @ `6ff8f4c4`
//! (exact integer/micro-unit math engine → `store_money`).
//!
//! Pure-Rust port of the `ccxt/ccxt` precision bases, all with no float on money
//! or price. Only the money-math core travels into 0x; the throttler, order book,
//! market matrix and exchange-error taxonomy stay in `OneRing` (out of Step-1 scope).
//!
//!  * [`Precise`] — the scaled `i128` decimal number (`ts/src/base/Precise.ts`)
//!    with **forensic fix #1**: `TICK_SIZE` in `Round` mode is done 100% with
//!    `Precise` integer division/remainder — the ccxt `f64 %` fallback is
//!    bypassed and float drift on the `0.0001`/`0.05` ticks is removed.
//!  * [`decimal_to_precision`] + [`to_precision_tick_size`] — the
//!    `number.ts:7–243` precision surface, exact end-to-end.
//!
//! Deviation from the source: `thiserror` derives were replaced by a hand-rolled
//! `Display`/`Error` impl for [`PreciseError`] (Layer-0 dependency hygiene) —
//! the fail-closed semantics are byte-identical.

use std::fmt;

// ── Precision error ────────────────────────────────────────────────────────────────

/// Precision-engine error — fail-closed on overflow/parse; never returns a wrong value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreciseError {
    /// The input string is not a valid decimal number.
    Parse(String),
    /// `i128` overflow or the power-of-ten table — the operation is rejected.
    Overflow,
}

impl fmt::Display for PreciseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Parse(m) => write!(f, "precise parse error: {m}"),
            Self::Overflow => f.write_str("precise overflow: value out of i128/10^37 operating range"),
        }
    }
}

impl std::error::Error for PreciseError {}

/// The standard decimal-precision result.
pub type PreciseResult<T> = Result<T, PreciseError>;

// ── Precise ─────────────────────────────────────────────────────────────────

/// Compile-time power-of-10 table — `POW10[n] = 10^n` up to `10^37` (the `i128` cap).
pub const POW10: [i128; 38] = {
    let mut table = [1i128; 38];
    let mut i = 1;
    while i < 38 {
        table[i] = table[i - 1] * 10;
        i += 1;
    }
    table
};

/// Power of 10 with a range gate — outside `[0, 37]` it errors (fail-closed).
///
/// # Errors
/// [`PreciseError::Overflow`] for an exponent outside the table.
pub fn pow10_checked(exp: i32) -> PreciseResult<i128> {
    let idx = usize::try_from(exp).map_err(|_| PreciseError::Overflow)?;
    POW10.get(idx).copied().ok_or(PreciseError::Overflow)
}

/// Exact scaled decimal number — the value is always `coeff × 10^(−decimals)`.
///
/// Port of `Precise.ts` with `i128` instead of `BigInt`; operating range:
/// `|coeff| < i128::MAX` and `decimals ∈ [0, 37]`. Zero is always canonical
/// (`coeff == 0, decimals == 0`) — same as the upstream `reduce()`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Precise {
    /// The scaled integer coefficient.
    pub coeff: i128,
    /// Decimal count — value = `coeff / 10^decimals`.
    pub decimals: i32,
}

impl Precise {
    /// The canonical zero.
    #[must_use]
    pub const fn zero() -> Self {
        Self {
            coeff: 0,
            decimals: 0,
        }
    }

    /// A scaled integer from `i128`.
    #[must_use]
    pub const fn from_i128(v: i128) -> Self {
        Self {
            coeff: v,
            decimals: 0,
        }
    }

    /// Parses any decimal/scientific string — `"0.00012300"`, `"-42.5"`, `"1e-6"`.
    /// Trailing zeros are automatically normalized with `reduce()`.
    ///
    /// # Errors
    /// [`PreciseError::Parse`] on a malformed shape; [`PreciseError::Overflow`]
    /// for values outside the `i128/10^37` range.
    pub fn parse(input: &str) -> PreciseResult<Self> {
        let s = input.trim();
        if s.is_empty() {
            return Err(PreciseError::Parse("empty input".into()));
        }
        // sign
        let (sign, body) = match s.as_bytes()[0] {
            b'-' => (-1i128, &s[1..]),
            b'+' => (1i128, &s[1..]),
            _ => (1i128, s),
        };
        // scientific exponent — at most one e/E
        let (mantissa, exp_str) = match body.split_once(['e', 'E']) {
            Some((m, e)) if !e.is_empty() && !e.contains(['e', 'E']) => (m, e),
            Some(_) => return Err(PreciseError::Parse("malformed exponent".into())),
            None => (body, ""),
        };
        let exp: i64 = if exp_str.is_empty() {
            0
        } else {
            exp_str
                .parse()
                .map_err(|_| PreciseError::Parse(format!("bad exponent {exp_str:?}")))?
        };
        // mantissa — at most one dot; all digits
        let (int_part, frac_part) = match mantissa.split_once('.') {
            Some((i, f)) if !i.contains('.') && !f.contains('.') => (i, f),
            Some(_) => return Err(PreciseError::Parse("multiple decimal points".into())),
            None => (mantissa, ""),
        };
        let all_digits = |x: &str| x.chars().all(|c| c.is_ascii_digit());
        if !all_digits(int_part)
            || !all_digits(frac_part)
            || (int_part.is_empty() && frac_part.is_empty())
        {
            return Err(PreciseError::Parse(format!(
                "malformed mantissa {mantissa:?}"
            )));
        }
        let digits = format!("{int_part}{frac_part}");
        let trimmed = digits.trim_start_matches('0');
        let frac_len = i64::try_from(frac_part.len()).map_err(|_| PreciseError::Overflow)?;
        let mut decimals = i128::from(frac_len) - i128::from(exp);
        if trimmed.is_empty() {
            return Ok(Self::zero());
        }
        let mut coeff: i128 = trimmed.parse().map_err(|_| PreciseError::Overflow)?;
        // large negative exponent → no coefficient; decimals above 37 → fail-closed
        if decimals > 37 {
            return Err(PreciseError::Overflow);
        }
        if decimals < 0 {
            let shift = u32::try_from(-decimals).map_err(|_| PreciseError::Overflow)?;
            if shift > 37 {
                return Err(PreciseError::Overflow);
            }
            let idx = usize::try_from(shift).map_err(|_| PreciseError::Overflow)?;
            coeff = coeff
                .checked_mul(POW10[idx])
                .ok_or(PreciseError::Overflow)?;
            decimals = 0;
        }
        let mut out = Self {
            coeff: sign * coeff,
            decimals: i32::try_from(decimals).map_err(|_| PreciseError::Overflow)?,
        };
        out.reduce();
        Ok(out)
    }

    /// Canonical normalization — strip trailing zeros and the signed zero.
    pub fn reduce(&mut self) {
        while self.decimals > 0 && self.coeff != 0 && self.coeff % 10 == 0 {
            self.coeff /= 10;
            self.decimals -= 1;
        }
        if self.coeff == 0 {
            self.decimals = 0;
        }
    }

    /// The reduced canonical copy — the object itself is not mutated.
    #[must_use]
    pub fn reduced(mut self) -> Self {
        self.reduce();
        self
    }

    /// Is it zero? — always correct on the canonical form.
    #[must_use]
    pub const fn is_zero(&self) -> bool {
        self.coeff == 0
    }

    /// Absolute value.
    #[must_use]
    pub fn abs(&self) -> Self {
        Self {
            coeff: self.coeff.abs(),
            decimals: self.decimals,
        }
    }

    /// Sign flip.
    #[must_use]
    pub const fn neg(&self) -> Self {
        Self {
            coeff: -self.coeff,
            decimals: self.decimals,
        }
    }

    /// Rescales two numbers to a shared maximum decimal count.
    ///
    /// # Errors
    /// [`PreciseError::Overflow`] if the decimal-count difference falls outside the power table.
    pub fn align(&self, other: &Self) -> PreciseResult<(i128, i128, i32)> {
        let d = self.decimals.max(other.decimals);
        let a = self.scale_to(d)?;
        let b = other.scale_to(d)?;
        Ok((a, b, d))
    }

    /// Coefficient scaled to the `target` decimal count.
    ///
    /// # Errors
    /// [`PreciseError::Overflow`].
    fn scale_to(&self, target: i32) -> PreciseResult<i128> {
        let diff = target - self.decimals;
        if diff >= 0 {
            let p = pow10_checked(diff)?;
            self.coeff.checked_mul(p).ok_or(PreciseError::Overflow)
        } else {
            let p = pow10_checked(-diff)?;
            // exact divisor — the canonical form does not guarantee divisibility;
            // for correct rescaling, the remainder must be zero.
            if self.coeff % p != 0 {
                return Err(PreciseError::Overflow);
            }
            Ok(self.coeff / p)
        }
    }

    /// Exact addition.
    ///
    /// # Errors
    /// [`PreciseError::Overflow`].
    pub fn add(&self, other: &Self) -> PreciseResult<Self> {
        let (a, b, d) = self.align(other)?;
        let mut out = Self {
            coeff: a.checked_add(b).ok_or(PreciseError::Overflow)?,
            decimals: d,
        };
        out.reduce();
        Ok(out)
    }

    /// Exact subtraction (`self − other`).
    ///
    /// # Errors
    /// [`PreciseError::Overflow`].
    pub fn sub(&self, other: &Self) -> PreciseResult<Self> {
        self.add(&other.neg())
    }

    /// Exact multiplication — decimals add, coefficients multiply.
    ///
    /// # Errors
    /// [`PreciseError::Overflow`].
    pub fn mul(&self, other: &Self) -> PreciseResult<Self> {
        let coeff = self
            .coeff
            .checked_mul(other.coeff)
            .ok_or(PreciseError::Overflow)?;
        let decimals = self
            .decimals
            .checked_add(other.decimals)
            .ok_or(PreciseError::Overflow)?;
        let mut out = Self { coeff, decimals };
        out.reduce();
        Ok(out)
    }

    /// Exact division at `precision` decimals with half-away-from-zero rounding —
    /// 100% correct, no floats.
    ///
    /// # Errors
    /// [`PreciseError::Parse`] on division by zero; [`PreciseError::Overflow`].
    pub fn div(&self, other: &Self, precision: i32) -> PreciseResult<Self> {
        if other.coeff == 0 {
            return Err(PreciseError::Parse("division by zero".into()));
        }
        let d = precision.clamp(0, 37);
        let sign: i128 = self.coeff.signum() * other.coeff.signum();
        let n = self.coeff.unsigned_abs();
        let dd = other.coeff.unsigned_abs();
        // q = round_half_away(n × 10^(d + b.dec − a.dec) / dd)
        let shift = i64::from(d) + i64::from(other.decimals) - i64::from(self.decimals);
        let (num, den): (u128, u128) = if shift >= 0 {
            let p = pow10_checked(i32::try_from(shift).map_err(|_| PreciseError::Overflow)?)?;
            (
                n.checked_mul(u128::try_from(p).map_err(|_| PreciseError::Overflow)?)
                    .ok_or(PreciseError::Overflow)?,
                dd,
            )
        } else {
            let p = pow10_checked(i32::try_from(-shift).map_err(|_| PreciseError::Overflow)?)?;
            (
                n,
                dd.checked_mul(u128::try_from(p).map_err(|_| PreciseError::Overflow)?)
                    .ok_or(PreciseError::Overflow)?,
            )
        };
        let mut q = i128::try_from(num / den).map_err(|_| PreciseError::Overflow)?;
        let rem = num % den;
        // half-away-from-zero: 2·rem ≥ den ⟺ rem ≥ den − rem (overflow-free)
        if rem >= den.saturating_sub(rem) {
            q += 1;
        }
        let mut out = Self {
            coeff: sign * q,
            decimals: d,
        };
        out.reduce();
        Ok(out)
    }

    /// Decimal remainder — JavaScript `%` semantics (the dividend's sign).
    ///
    /// # Errors
    /// [`PreciseError::Parse`] on division by zero; [`PreciseError::Overflow`].
    pub fn mod_op(&self, other: &Self) -> PreciseResult<Self> {
        if other.coeff == 0 {
            return Err(PreciseError::Parse("modulo by zero".into()));
        }
        let (a, b, d) = self.align(other)?;
        let q = a / b; // rust: truncate toward zero — same as JS %
        let rem = a - q * b;
        let mut out = Self {
            coeff: rem,
            decimals: d,
        };
        out.reduce();
        Ok(out)
    }

    /// Exact ordering comparison.
    ///
    /// # Errors
    /// [`PreciseError::Overflow`] for a scale difference outside the table.
    pub fn cmp_precise(&self, other: &Self) -> PreciseResult<std::cmp::Ordering> {
        let (a, b, _) = self.align(other)?;
        Ok(a.cmp(&b))
    }

    /// `self > other`.
    ///
    /// # Errors
    /// [`PreciseError::Overflow`].
    pub fn gt(&self, other: &Self) -> PreciseResult<bool> {
        Ok(self.cmp_precise(other)? == std::cmp::Ordering::Greater)
    }

    /// `self ≥ other`.
    ///
    /// # Errors
    /// [`PreciseError::Overflow`].
    pub fn ge(&self, other: &Self) -> PreciseResult<bool> {
        Ok(self.cmp_precise(other)? != std::cmp::Ordering::Less)
    }

    /// `self < other`.
    ///
    /// # Errors
    /// [`PreciseError::Overflow`].
    pub fn lt(&self, other: &Self) -> PreciseResult<bool> {
        Ok(self.cmp_precise(other)? == std::cmp::Ordering::Less)
    }

    /// `self ≤ other`.
    ///
    /// # Errors
    /// [`PreciseError::Overflow`].
    pub fn le(&self, other: &Self) -> PreciseResult<bool> {
        Ok(self.cmp_precise(other)? != std::cmp::Ordering::Greater)
    }

    /// Value equality (not identity) — `0.10 == 0.1`.
    ///
    /// # Errors
    /// [`PreciseError::Overflow`].
    pub fn eq_val(&self, other: &Self) -> PreciseResult<bool> {
        Ok(self.cmp_precise(other)? == std::cmp::Ordering::Equal)
    }

    /// Exact minimum.
    ///
    /// # Errors
    /// [`PreciseError::Overflow`].
    pub fn min(&self, other: &Self) -> PreciseResult<Self> {
        if self.le(other)? {
            Ok(self.reduced())
        } else {
            Ok(other.reduced())
        }
    }

    /// Exact maximum.
    ///
    /// # Errors
    /// [`PreciseError::Overflow`].
    pub fn max(&self, other: &Self) -> PreciseResult<Self> {
        if self.ge(other)? {
            Ok(self.reduced())
        } else {
            Ok(other.reduced())
        }
    }

    /// Rounds/truncates to `d` decimals — the shared `decimal_to_precision` core.
    ///
    /// # Errors
    /// [`PreciseError::Overflow`].
    fn rounded_at(&self, target_decimals: i32, mode: RoundingMode) -> PreciseResult<Self> {
        let drop_digits = i64::from(self.decimals) - i64::from(target_decimals);
        let coeff = if drop_digits <= 0 {
            let scale =
                pow10_checked(i32::try_from(-drop_digits).map_err(|_| PreciseError::Overflow)?)?;
            self.coeff
                .checked_mul(scale)
                .ok_or(PreciseError::Overflow)?
        } else {
            let scale =
                pow10_checked(i32::try_from(drop_digits).map_err(|_| PreciseError::Overflow)?)?;
            let quotient = self.coeff / scale;
            match mode {
                // half-away-from-zero: |rem| ≥ scale − |rem| (overflow-free — |rem| < scale)
                RoundingMode::Round => {
                    let remainder = (self.coeff - quotient * scale).abs();
                    if remainder >= scale.saturating_sub(remainder) {
                        quotient + self.coeff.signum()
                    } else {
                        quotient
                    }
                }
                RoundingMode::Truncate => quotient,
            }
        };
        let mut out = Self {
            coeff,
            decimals: target_decimals,
        };
        out.reduce();
        Ok(out)
    }

    /// Decimal digit count of the coefficient's absolute value.
    #[must_use]
    fn digit_count(&self) -> u32 {
        if self.coeff == 0 {
            1
        } else {
            let mut v = self.coeff.abs();
            let mut n = 0u32;
            while v > 0 {
                v /= 10;
                n += 1;
            }
            n
        }
    }

    /// Semantic view for `PadWithZero` — exactly `d` decimals.
    ///
    /// # Errors
    /// [`PreciseError::Overflow`].
    fn padded_at(&self, d: i32) -> PreciseResult<Self> {
        let mut out = self.reduced();
        if out.decimals < d {
            let p = pow10_checked(d - out.decimals)?;
            out.coeff = out.coeff.checked_mul(p).ok_or(PreciseError::Overflow)?;
            out.decimals = d;
        }
        Ok(out)
    }
}

impl fmt::Display for Precise {
    /// Canonical display — no float drift; `decimals ≤ 0` yields trailing integer zeros.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.coeff == 0 {
            if self.decimals > 0 {
                let d_usz = usize::try_from(self.decimals).map_err(|_| fmt::Error)?;
                return f.write_str(&format!("0.{}", "0".repeat(d_usz)));
            }
            return f.write_str("0");
        }
        let neg = self.coeff < 0;
        let mag = self.coeff.unsigned_abs().to_string();
        let d = self.decimals;
        let body = if d <= 0 {
            let mut s = mag;
            for _ in 0..(-d) {
                s.push('0');
            }
            s
        } else {
            let d_usz = usize::try_from(d).map_err(|_| fmt::Error)?;
            if mag.len() <= d_usz {
                format!("0.{}{}", "0".repeat(d_usz - mag.len()), mag)
            } else {
                let (i, frac) = mag.split_at(mag.len() - d_usz);
                format!("{i}.{frac}")
            }
        };
        if neg {
            f.write_str("-")?;
        }
        f.write_str(&body)
    }
}

impl std::str::FromStr for Precise {
    type Err = PreciseError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

// ── decimal_to_precision ────────────────────────────────────────────────────

/// Precision parsing — the three `number.ts:7–243` cases.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CountingMode {
    /// Decimal digit count (may be negative — decade rounding).
    DecimalPlaces,
    /// Significant digit count (`≥ 1`).
    SignificantDigits,
    /// Price tick — `precision` means the decimal count of the unit tick `10^−p`.
    /// For an arbitrary string tick see [`to_precision_tick_size`].
    TickSize,
}

/// Round or truncate — the two upstream modes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoundingMode {
    /// Half-away-from-zero rounding (`ROUND`).
    Round,
    /// Truncation toward zero (`TRUNCATE`).
    Truncate,
}

/// String output padding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaddingMode {
    /// No padding — the reduced canonical form.
    NoPadding,
    /// Zero-padding to the requested precision.
    PadWithZero,
}

/// Port of `decimalToPrecision` — 100% exact decimal.
///
/// # Errors
/// [`PreciseError::Parse`] on invalid input / a meaningless mode;
/// [`PreciseError::Overflow`].
pub fn decimal_to_precision(
    x: &str,
    rounding: RoundingMode,
    precision: i32,
    counting: CountingMode,
    padding: PaddingMode,
) -> PreciseResult<String> {
    let v = Precise::parse(x)?;
    let out = match counting {
        CountingMode::DecimalPlaces => v.rounded_at(precision, rounding)?,
        CountingMode::SignificantDigits => {
            if precision < 1 {
                return Err(PreciseError::Parse(
                    "significant digits must be >= 1".into(),
                ));
            }
            if v.is_zero() {
                return Ok("0".to_owned());
            }
            // first-digit exponent: e = (digits − 1) − decimals
            let e = i64::from(v.digit_count() - 1) - i64::from(v.decimals);
            let d = i64::from(precision - 1) - e;
            let d = i32::try_from(d).map_err(|_| PreciseError::Overflow)?;
            v.rounded_at(d, rounding)?
        }
        CountingMode::TickSize => {
            // the 10^−p unit tick — the 100% Precise path (fix #1);
            // an arbitrary string tick → [`to_precision_tick_size`].
            let ap = precision.unsigned_abs();
            if ap > 37 {
                return Err(PreciseError::Overflow);
            }
            let idx = ap as usize; // widening — lossless
            let tick = if precision >= 0 {
                Precise {
                    coeff: 1,
                    decimals: precision,
                }
            } else {
                Precise {
                    coeff: POW10[idx],
                    decimals: 0,
                }
            };
            tick_round(&v, &tick, rounding)?
        }
    };
    match (counting, padding) {
        (CountingMode::DecimalPlaces, PaddingMode::PadWithZero) if precision >= 0 => {
            Ok(out.padded_at(precision)?.to_string())
        }
        (CountingMode::SignificantDigits, PaddingMode::PadWithZero) => {
            let mut p = out.reduced();
            if !p.is_zero() {
                let have = i64::from(p.digit_count());
                let want = i64::from(precision);
                if have < want {
                    let p10 = pow10_checked(
                        i32::try_from(want - have).map_err(|_| PreciseError::Overflow)?,
                    )?;
                    p.coeff = p.coeff.checked_mul(p10).ok_or(PreciseError::Overflow)?;
                    p.decimals += i32::try_from(want - have).map_err(|_| PreciseError::Overflow)?;
                }
            }
            Ok(p.to_string())
        }
        _ => Ok(out.to_string()),
    }
}

/// Rounds to a tick multiple with 100% integer division/remainder — forensic fix #1.
///
/// `q = val / tick`; in `Round`: `2·|rem| ≥ |tick| → q += sign(rem)`;
/// result = `q_rounded × tick`. No `f64 %` anywhere in the path.
///
/// # Errors
/// [`PreciseError::Parse`] on a zero/negative tick or invalid input;
/// [`PreciseError::Overflow`].
pub fn to_precision_tick_size(
    x: &str,
    tick: &str,
    rounding: RoundingMode,
) -> PreciseResult<String> {
    let v = Precise::parse(x)?;
    let t = Precise::parse(tick)?;
    if t.coeff <= 0 {
        return Err(PreciseError::Parse("tick size must be positive".into()));
    }
    Ok(tick_round(&v, &t, rounding)?.to_string())
}

/// The shared tick core — parsed inputs.
///
/// # Errors
/// [`PreciseError::Overflow`].
fn tick_round(val: &Precise, tick: &Precise, rounding: RoundingMode) -> PreciseResult<Precise> {
    let (va, vb, _) = val.align(tick)?;
    let quot = va / vb; // truncate toward zero on the co-scaled coefficient
    let rem = va - quot * vb;
    let quot = match rounding {
        // half-away-from-zero: |rem| ≥ |vb| − |rem| (|rem| < |vb| — overflow-free)
        RoundingMode::Round => {
            let ra = rem.abs();
            let ba = vb.abs();
            if ra >= ba.saturating_sub(ra) {
                quot + rem.signum()
            } else {
                quot
            }
        }
        RoundingMode::Truncate => quot,
    };
    let coeff = quot.checked_mul(tick.coeff).ok_or(PreciseError::Overflow)?;
    let mut out = Precise {
        coeff,
        decimals: tick.decimals,
    };
    out.reduce();
    Ok(out)
}

/// The ccxt core signature — the transplant fingerprint kept from `OneRing`.
pub const CCXT_CORE_SIGNATURE: &str = "ccxt-core-rs-v1";

// ── tests ───────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> Precise {
        Precise::parse(s).unwrap()
    }

    #[test]
    fn pow10_table_is_exact() {
        assert_eq!(POW10[0], 1);
        assert_eq!(POW10[18], 1_000_000_000_000_000_000);
        assert_eq!(
            POW10[37],
            10_000_000_000_000_000_000_000_000_000_000_000_000
        );
        assert!(pow10_checked(38).is_err());
        assert!(pow10_checked(-1).is_err());
    }

    #[test]
    fn precise_parses_and_normalizes_trailing_zeros() {
        assert_eq!(p("0.00012300").to_string(), "0.000123");
        assert_eq!(p("-42.5").to_string(), "-42.5");
        assert_eq!(p("1e-6").to_string(), "0.000001");
        assert_eq!(p("1500e-2").to_string(), "15");
        assert_eq!(p("2.5E+3").to_string(), "2500");
        assert_eq!(p("0").to_string(), "0");
        assert_eq!(p("-0").to_string(), "0");
        assert_eq!(p(".5").to_string(), "0.5");
        assert_eq!(p("1.").to_string(), "1");
        assert!(Precise::parse("1.2.3").is_err());
        assert!(Precise::parse("abc").is_err());
        assert!(Precise::parse("").is_err());
        assert!(Precise::parse("1e").is_err());
        assert!(
            Precise::parse("1e-40").is_err(),
            "decimals > 37 fail-closed"
        );
    }

    #[test]
    fn precise_ops_are_float_free_exact() {
        // IEEE-754 classic: 0.1 + 0.2 = 0.30000000000000004 — here 0.3
        assert_eq!(p("0.1").add(&p("0.2")).unwrap().to_string(), "0.3");
        assert_eq!(p("0.3").sub(&p("0.1")).unwrap().to_string(), "0.2");
        assert_eq!(p("0.000001").mul(&p("1000")).unwrap().to_string(), "0.001");
        assert_eq!(p("-42.5").abs().to_string(), "42.5");
        assert_eq!(p("7").neg().to_string(), "-7");
        // division at 18-digit precision + half-away-from-zero rounding
        assert_eq!(
            p("1").div(&p("3"), 18).unwrap().to_string(),
            "0.333333333333333333"
        );
        assert_eq!(p("2").div(&p("3"), 6).unwrap().to_string(), "0.666667");
        assert_eq!(p("-2").div(&p("3"), 6).unwrap().to_string(), "-0.666667");
        assert_eq!(p("10").div(&p("4"), 18).unwrap().to_string(), "2.5");
        assert!(p("1").div(&p("0"), 18).is_err());
        assert_eq!(p("7.5").mod_op(&p("2")).unwrap().to_string(), "1.5");
        assert_eq!(p("-7.5").mod_op(&p("2")).unwrap().to_string(), "-1.5");
        // comparisons
        assert!(p("0.10").eq_val(&p("0.1")).unwrap());
        assert!(p("1.00001").gt(&p("1")).unwrap());
        assert!(p("1").le(&p("1.0")).unwrap());
        assert!(p("2").lt(&p("3")).unwrap());
        assert!(p("3").ge(&p("3")).unwrap());
        assert_eq!(p("2.5").max(&p("3")).unwrap().to_string(), "3");
        assert_eq!(p("2.5").min(&p("3")).unwrap().to_string(), "2.5");
    }

    #[test]
    fn decimal_to_precision_matches_reference_shapes() {
        use CountingMode::{DecimalPlaces as DP, SignificantDigits as SD, TickSize as TS};
        use PaddingMode::{NoPadding as NP, PadWithZero as PZ};
        use RoundingMode::{Round, Truncate};
        let dtp = decimal_to_precision;
        // DecimalPlaces
        assert_eq!(dtp("12.5465", Round, 2, DP, NP).unwrap(), "12.55");
        assert_eq!(dtp("12.5465", Truncate, 2, DP, NP).unwrap(), "12.54");
        assert_eq!(dtp("12.5465", Round, 0, DP, NP).unwrap(), "13");
        assert_eq!(dtp("-12.5465", Round, 2, DP, NP).unwrap(), "-12.55");
        // negative precision — decades
        assert_eq!(dtp("1234.567", Round, -2, DP, NP).unwrap(), "1200");
        assert_eq!(dtp("1234.567", Round, -2, DP, PZ).unwrap(), "1200");
        // SignificantDigits
        assert_eq!(dtp("0.000123456", Round, 3, SD, NP).unwrap(), "0.000123");
        assert_eq!(dtp("123.456", Round, 3, SD, NP).unwrap(), "123");
        assert_eq!(dtp("9.99", Round, 2, SD, NP).unwrap(), "10");
        assert_eq!(dtp("0.999", Round, 1, SD, NP).unwrap(), "1");
        assert_eq!(dtp("123.456", Truncate, 3, SD, PZ).unwrap(), "123");
        assert_eq!(dtp("0.000123456", Truncate, 3, SD, PZ).unwrap(), "0.000123");
        assert_eq!(dtp("0", Round, 5, SD, NP).unwrap(), "0");
        // the 10^−p TickSize
        assert_eq!(dtp("1.23456", Round, 4, TS, NP).unwrap(), "1.2346");
        assert_eq!(dtp("1.23456", Truncate, 4, TS, NP).unwrap(), "1.2345");
        // padding
        assert_eq!(dtp("12.5", Round, 4, DP, PZ).unwrap(), "12.5000");
        assert_eq!(dtp("12.5", Round, 4, DP, NP).unwrap(), "12.5");
    }

    #[test]
    fn forensic_fix_1_tick_size_round_is_pure_precise_no_float_drift() {
        use RoundingMode::{Round, Truncate};
        // the upstream `f64 %` fallback drifts on 0.0001; here the exactly-computed correct
        // results are:
        assert_eq!(
            to_precision_tick_size("0.2857", "0.0001", Round).unwrap(),
            "0.2857"
        );
        assert_eq!(
            to_precision_tick_size("123.456", "0.0001", Round).unwrap(),
            "123.456"
        );
        // half-roundings
        assert_eq!(
            to_precision_tick_size("0.125", "0.05", Round).unwrap(),
            "0.15"
        );
        assert_eq!(
            to_precision_tick_size("0.125", "0.05", Truncate).unwrap(),
            "0.1"
        );
        assert_eq!(
            to_precision_tick_size("1.0049", "0.05", Round).unwrap(),
            "1"
        );
        // negative/zero tick forbidden
        assert!(to_precision_tick_size("1", "0", Round).is_err());
        assert!(to_precision_tick_size("1", "-0.01", Round).is_err());
    }

    #[test]
    fn signature_is_preserved_from_the_source() {
        assert_eq!(CCXT_CORE_SIGNATURE, "ccxt-core-rs-v1");
    }
}
