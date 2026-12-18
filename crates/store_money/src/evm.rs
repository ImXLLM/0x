//! EVM address validation + EIP-55 checksums — TRANSPLANT of `OneRing`
//! `kian-wallet` (`validate_bsc` + `eip55_checksum`), keccak-256 via `tiny-keccak`
//! per the Layer-0 "do not roll your own crypto" mandate. `OneRing`'s hand-rolled
//! keccak-f was replaced; the reference vectors below prove identical output.
//!
//! The same rule as the source crate applies: "a wrong address is never recorded"
//! — the deposit address is checksum-validated at boot, before a satoshi moves.

use std::fmt;
use tiny_keccak::{Hasher, Keccak};

/// Ethereum's original keccak-256 (0x01 padding — not SHA3-256 with 0x06).
#[must_use]
pub fn keccak256(input: &[u8]) -> [u8; 32] {
    let mut k = Keccak::v256();
    k.update(input);
    let mut out = [0u8; 32];
    k.finalize(&mut out);
    out
}

/// EVM-layer error — fail-closed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EvmError {
    /// The address does not parse as `0x` + 40 hex chars.
    InvalidAddress(String),
    /// The mixed-case form fails the EIP-55 checksum.
    BadChecksum(String),
    /// Not a `0x` + 64-hex transaction hash.
    BadTxHash(String),
    /// Not an ERC-20 `transfer(address,uint256)` calldata blob.
    BadCalldata(String),
}

impl fmt::Display for EvmError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidAddress(m) => write!(f, "invalid EVM address: {m}"),
            Self::BadChecksum(m) => write!(f, "EIP-55 checksum failure: {m}"),
            Self::BadTxHash(m) => write!(f, "invalid transaction hash: {m}"),
            Self::BadCalldata(m) => write!(f, "invalid ERC-20 calldata: {m}"),
        }
    }
}

impl std::error::Error for EvmError {}

/// EIP-55 checksum over the hex form — input is 40 characters without `0x`, all lowercase.
fn eip55_checksum(lower_hex: &[u8]) -> String {
    let hash = keccak256(lower_hex);
    let mut out = String::with_capacity(40);
    for (i, b) in lower_hex.iter().enumerate() {
        let nibble = if i % 2 == 0 {
            hash[i / 2] >> 4
        } else {
            hash[i / 2] & 0x0f
        };
        match char::from(*b) {
            c @ 'a'..='f' => {
                if nibble >= 8 {
                    out.push(c.to_ascii_uppercase());
                } else {
                    out.push(c);
                }
            }
            c => out.push(c),
        }
    }
    out
}

/// EVM address validation (`OneRing` `validate_bsc` port): `0x` + 40 hex;
/// all-lowercase / all-uppercase accepted without checksum, mixed case only if
/// it reads as valid EIP-55.
///
/// # Errors
/// [`EvmError::InvalidAddress`] or [`EvmError::BadChecksum`] with an honest reason.
pub fn validate_eip55(addr: &str) -> Result<(), EvmError> {
    let fail = |d: &str| EvmError::InvalidAddress(d.to_owned());
    let trimmed = addr.trim();
    let body = trimmed.strip_prefix("0x").unwrap_or(trimmed);
    if body.len() != 40 || !body.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(fail("must be 0x + 40 hex chars"));
    }
    let lower = body.to_ascii_lowercase();
    let all_lower = body == lower;
    let all_upper = body == body.to_ascii_uppercase();
    if !all_lower && !all_upper {
        let canonical = eip55_checksum(lower.as_bytes());
        if body != canonical {
            return Err(EvmError::BadChecksum(format!(
                "mixed-case address {addr:?} does not match its EIP-55 checksum"
            )));
        }
    }
    Ok(())
}

/// Whether the string is a valid EVM address (uniform case or valid EIP-55 mixed case).
#[must_use]
pub fn is_valid_address(addr: &str) -> bool {
    validate_eip55(addr).is_ok()
}

/// Canonical EIP-55 form of an address — `0x` + checksummed 40 hex.
///
/// # Errors
/// [`EvmError::InvalidAddress`] when the shape is not 40 hex chars.
pub fn to_eip55(addr: &str) -> Result<String, EvmError> {
    let trimmed = addr.trim();
    let body = trimmed.strip_prefix("0x").unwrap_or(trimmed);
    if body.len() != 40 || !body.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(EvmError::InvalidAddress(format!(
            "must be 0x + 40 hex chars, got {addr:?}"
        )));
    }
    Ok(format!(
        "0x{}",
        eip55_checksum(body.to_ascii_lowercase().as_bytes())
    ))
}

/// Whether the string is a `0x` + 64-hex transaction hash.
#[must_use]
pub fn is_valid_tx_hash(hash: &str) -> bool {
    match hash.strip_prefix("0x") {
        Some(body) => body.len() == 64 && body.bytes().all(|b| b.is_ascii_hexdigit()),
        None => false,
    }
}

/// One decoded ERC-20 `transfer(address,uint256)` — `to` is the lowercase hex
/// address, `amount_raw` is the raw on-chain integer (USDT: 10⁻⁶ scale).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Erc20Transfer {
    /// Recipient address (`0x` + 40 lowercase hex).
    pub to: String,
    /// Raw on-chain amount (pre-decimals).
    pub amount_raw: u128,
}

/// Decode an ERC-20 `transfer` calldata blob (`0xa9059bbb` + padded address + uint256).
/// The Step-2 chain verifier will run this against real transaction receipts.
///
/// # Errors
/// [`EvmError::BadCalldata`] on any wrong shape or selector.
pub fn decode_erc20_transfer(calldata: &str) -> Result<Erc20Transfer, EvmError> {
    let fail = |d: &str| EvmError::BadCalldata(d.to_owned());
    let body = calldata
        .trim()
        .strip_prefix("0x")
        .ok_or_else(|| fail("missing 0x prefix"))?
        .to_ascii_lowercase();
    if body.len() != 8 + 64 + 64 {
        return Err(fail("calldata must be 136 hex chars"));
    }
    if !body.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(fail("not a hex string"));
    }
    if !body.starts_with("a9059bbb") {
        return Err(fail("selector is not ERC-20 transfer (a9059bbb)"));
    }
    let to = &body[32..72];
    let amount_raw = u128::from_str_radix(&body[72..136], 16)
        .map_err(|_| fail("amount does not fit u128"))?;
    Ok(Erc20Transfer {
        to: format!("0x{to}"),
        amount_raw,
    })
}

// ── tests ───────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keccak_matches_onering_reference_vectors() {
        // Reference vectors carried over from OneRing (validated against pycryptodome)
        let h = |b: &[u8]| hex::encode(keccak256(b));
        assert_eq!(
            h(b""),
            "c5d2460186f7233c927e7db2dcc703c0e500b653ca82273b7bfad8045d85a470"
        );
        assert_eq!(
            h(b"abc"),
            "4e03657aea45a94fc7d47ba826c8d667c0d1e6e33a64a036ec44f58fa12d6c45"
        );
        // Multi-block — 200 bytes > the 136 rate (covers the streaming absorb path)
        assert_eq!(
            h(&[b'a'; 200]),
            "96ea54061def936c4be90b518992fdc6f12f535068a256229aca54267b4d084d"
        );
    }

    #[test]
    fn eip55_checksum_matches_spec_vectors() {
        // The four official EIP-55 vectors (carried over from OneRing)
        for v in [
            "0x5aAeb6053F3E94C9b9A09f33669435E7Ef1BeAed",
            "0xfB6916095ca1df60bB79Ce92cE3Ea74c37c5d359",
            "0xdbF03B407c01E7cD3CBea99509d93f8DDDC8C6FB",
            "0xD1220A0cf47c7B9Be7A2E6BA89F429762e7b9aDb",
        ] {
            assert!(validate_eip55(v).is_ok(), "{v} must pass");
        }
        // Corrupt one checksum letter — must be rejected
        assert!(validate_eip55("0x5AAEB6053F3E94C9b9A09f33669435E7Ef1BeAed").is_err());
        // Uniform case is checksum-exempt
        assert!(validate_eip55("55d398326f99059ff775485246999027b3197955").is_ok());
        assert!(validate_eip55("0x55D398326F99059FF775485246999027B3197955").is_ok());
        // Junk shapes rejected
        assert!(validate_eip55("0x123").is_err());
        assert!(validate_eip55("0xzzd398326f99059ff775485246999027b3197955").is_err());
        assert!(validate_eip55("").is_err());
        assert!(is_valid_address("0x55d398326f99059fF775485246999027B3197955"));
    }

    #[test]
    fn to_eip55_produces_the_canonical_form() {
        // OneRing's canonical USDT BEP20 contract is self-consistent
        let usdt_bep20 = "0x55d398326f99059fF775485246999027B3197955";
        assert_eq!(to_eip55(usdt_bep20).unwrap(), usdt_bep20);
        // All-lowercase form normalizes to the checksummed spec vector
        assert_eq!(
            to_eip55("d1220a0cf47c7b9be7a2e6ba89f429762e7b9adb").unwrap(),
            "0xD1220A0cf47c7B9Be7A2E6BA89F429762e7b9aDb"
        );
        assert!(to_eip55("0x123").is_err());
    }

    #[test]
    fn tx_hash_shape_is_strict() {
        let h = format!("0x{}", hex::encode([7_u8; 32]));
        assert!(is_valid_tx_hash(&h));
        // the 0x prefix is strictly lowercase (OneRing wire contract)
        assert!(!is_valid_tx_hash(&format!("0X{}", hex::encode([7_u8; 32]))));
        assert!(!is_valid_tx_hash(&hex::encode([7_u8; 32])), "missing 0x");
        assert!(!is_valid_tx_hash("0x1234"), "too short");
        assert!(!is_valid_tx_hash(&format!("0x{}", hex::encode([7_u8; 31]))));
        assert!(!is_valid_tx_hash(&format!("0x{}g", "0".repeat(63))));
    }

    #[test]
    fn erc20_transfer_decode_is_exact() {
        // transfer(0x…dead, 1_000_000) — constructed per the ABI packing rules
        let calldata = format!(
            "0xa9059bbb{}{}{:064x}",
            "000000000000000000000000",
            "000000000000000000000000000000000000dead",
            1_000_000_u128
        );
        let t = decode_erc20_transfer(&calldata).unwrap();
        assert_eq!(t.to, "0x000000000000000000000000000000000000dead");
        assert_eq!(t.amount_raw, 1_000_000);
        // wrong selector / length / junk — fail-closed
        assert!(decode_erc20_transfer(&format!("0x23b872dd{}", &calldata[10..])).is_err());
        assert!(decode_erc20_transfer("0xa9059bbb").is_err());
        assert!(decode_erc20_transfer("a9059bbb").is_err());
        assert!(decode_erc20_transfer(&format!("0xa9059bbb{}", "z".repeat(128))).is_err());
    }
}
