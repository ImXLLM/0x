#![forbid(unsafe_code)]
//! `store_storage` — the 0x delivery engine.
//!
//! A lightweight AWS `SigV4` **query-string presigner** for Cloudflare R2 GETs,
//! built directly on `sha2` + `hmac` (Layer-0 mandate: battle-tested crypto,
//! no hand-rolled primitives) instead of the ~150-crate `aws-sdk-s3` tree.
//! The client downloads directly from R2; this crate only mints URLs.
//!
//! Hard contract: generated URL expiration is capped at exactly
//! [`MAX_PRESIGN_EXPIRY_SECS`] = 300 seconds (5 minutes) — the cap is enforced
//! inside [`Presigner::presign_get`] and cannot be exceeded by any caller.

use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};
use std::fmt::Write as _;
use std::fmt;

type HmacSha256 = Hmac<Sha256>;

/// Hard cap for presigned URL lifetime — exactly 300 seconds (5 minutes).
pub const MAX_PRESIGN_EXPIRY_SECS: u64 = 300;

/// `SigV4` service code for S3-compatible stores (R2 included).
pub const SERVICE: &str = "s3";

/// Cloudflare R2 region code — always `auto`.
pub const REGION: &str = "auto";

/// R2 connection settings (env-sourced, fail-closed at the config layer).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct R2Config {
    /// Cloudflare account id — `{account_id}.r2.cloudflarestorage.com`.
    pub account_id: String,
    /// Bucket holding the deliverable objects.
    pub bucket: String,
    /// R2 S3-API access key id.
    pub access_key_id: String,
    /// R2 S3-API secret access key.
    pub secret_access_key: String,
}

/// Storage-layer error — fail-closed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StorageError {
    /// An R2 setting is empty or malformed.
    Config(String),
    /// The object key is unusable (empty, traversal, whitespace, control chars).
    BadKey(String),
    /// Time-derived inputs are nonsensical (clock before the Unix epoch).
    Signing(String),
}

impl fmt::Display for StorageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Config(m) => write!(f, "R2 configuration error: {m}"),
            Self::BadKey(k) => write!(f, "unusable R2 object key: {k:?}"),
            Self::Signing(m) => write!(f, "SigV4 signing error: {m}"),
        }
    }
}

impl std::error::Error for StorageError {}

/// The R2 GET presigner — immutable, cheap to clone, no network I/O.
#[derive(Debug, Clone)]
pub struct Presigner {
    host: String,
    cfg: R2Config,
}

impl Presigner {
    /// Build a presigner; every field is validated here (fail-closed).
    ///
    /// # Errors
    /// [`StorageError::Config`] when any credential field is empty.
    pub fn new(cfg: R2Config) -> Result<Self, StorageError> {
        for (name, value) in [
            ("account_id", &cfg.account_id),
            ("bucket", &cfg.bucket),
            ("access_key_id", &cfg.access_key_id),
            ("secret_access_key", &cfg.secret_access_key),
        ] {
            if value.trim().is_empty() {
                return Err(StorageError::Config(format!("{name} is empty")));
            }
        }
        Ok(Self {
            host: format!("{}.r2.cloudflarestorage.com", cfg.account_id),
            cfg,
        })
    }

    /// Mint a presigned GET URL. `expires_secs` is silently clamped to
    /// [`MAX_PRESIGN_EXPIRY_SECS`] (300 s) — callers cannot mint longer-lived links.
    ///
    /// # Errors
    /// [`StorageError::BadKey`] for traversal/whitespace keys;
    /// [`StorageError::Signing`] for a pre-epoch clock.
    pub fn presign_get(
        &self,
        key: &str,
        expires_secs: u64,
        unix_now: i64,
    ) -> Result<String, StorageError> {
        if key.is_empty()
            || key.starts_with('/')
            || key.ends_with('/')
            || key.split('/').any(|seg| seg.is_empty() || seg == "." || seg == "..")
            || key
                .bytes()
                .any(|b| b.is_ascii_control() || b == b' ' || b == b'\\')
        {
            return Err(StorageError::BadKey(key.to_owned()));
        }
        let expires = expires_secs.min(MAX_PRESIGN_EXPIRY_SECS);
        // `amz_date_parts` returns (date-only, full): the scope and key derivation
        // use the date-only stamp, the wire `X-Amz-Date` uses the full timestamp.
        let (date_stamp, amz_date) = amz_date_parts(unix_now)?;
        let scope = format!("{date_stamp}/{REGION}/{SERVICE}/aws4_request");
        let canonical_uri = format!("/{}/{}", self.cfg.bucket, uri_encode_path(key));
        let credential = format!("{}/{scope}", self.cfg.access_key_id);
        // Canonical query — sorted by key name (SigV4 requirement); the credential's
        // slashes are %-encoded per the canonical-query rules.
        let canonical_query = format!(
            "X-Amz-Algorithm=AWS4-HMAC-SHA256&X-Amz-Credential={}&X-Amz-Date={amz_date}\
             &X-Amz-Expires={expires}&X-Amz-SignedHeaders=host",
            uri_encode_query(&credential),
        );
        let canonical_headers = format!("host:{}\n", self.host);
        let canonical_request = format!(
            "GET\n{canonical_uri}\n{canonical_query}\n{canonical_headers}\nhost\nUNSIGNED-PAYLOAD"
        );
        let canonical_request_hash = hex::encode(sha256(canonical_request.as_bytes()));
        let string_to_sign = format!(
            "AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{canonical_request_hash}"
        );
        let signing_key = derive_signing_key(&self.cfg.secret_access_key, &date_stamp);
        let signature = hex::encode(hmac_bytes(&signing_key, string_to_sign.as_bytes()));
        Ok(format!(
            "https://{}{canonical_uri}?{canonical_query}&X-Amz-Signature={signature}",
            self.host
        ))
    }
}

/// `(YYYYMMDD, YYYYMMDDThhmmssZ)` from Unix seconds — pure date math, no chrono.
///
/// # Errors
/// [`StorageError::Signing`] for negative (pre-epoch) inputs.
fn amz_date_parts(unix_secs: i64) -> Result<(String, String), StorageError> {
    if unix_secs < 0 {
        return Err(StorageError::Signing("clock before the Unix epoch".into()));
    }
    let days = unix_secs.div_euclid(86_400);
    let secs_of_day = unix_secs.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    Ok((
        format!("{y:04}{m:02}{d:02}"),
        format!(
            "{y:04}{m:02}{d:02}T{:02}{:02}{:02}Z",
            secs_of_day / 3_600,
            (secs_of_day % 3_600) / 60,
            secs_of_day % 60
        ),
    ))
}

/// Howard Hinnant's `civil_from_days` — days since 1970-01-01 → `(y, m, d)` (proleptic Gregorian).
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // d ∈ [1,31], m ∈ [1,12] — bounded by construction
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097); // [0, 146_096]
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32; // [1, 31] — truncation impossible
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32; // [1, 12] — truncation impossible
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// RFC 3986 path encoding — unreserved characters kept, `/` preserved.
fn uri_encode_path(s: &str) -> String {
    uri_encode(s, true)
}

/// RFC 3986 query-value encoding — `/` is encoded (`%2F`) per the `SigV4` canonical query rules.
fn uri_encode_query(s: &str) -> String {
    uri_encode(s, false)
}

fn uri_encode(s: &str, keep_slash: bool) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(char::from(b));
            }
            b'/' if keep_slash => out.push('/'),
            _ => {
                let _ = write!(out, "%{b:02X}");
            }
        }
    }
    out
}

/// SHA-256 over the whole input.
fn sha256(data: &[u8]) -> [u8; 32] {
    Sha256::digest(data).into()
}

/// HMAC-SHA256 — `Hmac::new_from_slice` accepts any key length, so this cannot fail.
fn hmac_bytes(key: &[u8], msg: &[u8]) -> [u8; 32] {
    let mut mac = HmacSha256::new_from_slice(key).expect("HMAC accepts every key length");
    mac.update(msg);
    mac.finalize().into_bytes().into()
}

/// The `SigV4` signing-key chain:
/// `AWS4<secret>` → date → region → service → `"aws4_request"`.
fn derive_signing_key(secret: &str, date_stamp: &str) -> [u8; 32] {
    let k_secret = format!("AWS4{secret}");
    let k_date = hmac_bytes(k_secret.as_bytes(), date_stamp.as_bytes());
    let k_region = hmac_bytes(&k_date, REGION.as_bytes());
    let k_service = hmac_bytes(&k_region, SERVICE.as_bytes());
    hmac_bytes(&k_service, b"aws4_request")
}

// ── tests ───────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn presigner() -> Presigner {
        Presigner::new(R2Config {
            account_id: "e2eaccountid".to_owned(),
            bucket: "0x-e2e-bucket".to_owned(),
            access_key_id: "AKIDE2EACCESSKEY".to_owned(),
            secret_access_key: "e2e-secret-access-key-0123456789abcdef".to_owned(),
        })
        .unwrap()
    }

    /// Golden vector — independently computed with Python
    /// (`hashlib` + `hmac`, the same `SigV4` reference algorithm).
    #[test]
    fn presign_matches_the_independent_golden_vector() {
        let url = presigner()
            .presign_get("kits/steel-core.zip", 300, 1_767_225_600)
            .unwrap();
        assert_eq!(
            url,
            "https://e2eaccountid.r2.cloudflarestorage.com/0x-e2e-bucket/kits/steel-core.zip?\
X-Amz-Algorithm=AWS4-HMAC-SHA256&X-Amz-Credential=AKIDE2EACCESSKEY%2F20260101%2Fauto%2Fs3%2Faws4_request\
&X-Amz-Date=20260101T000000Z&X-Amz-Expires=300&X-Amz-SignedHeaders=host\
&X-Amz-Signature=10cafb2de05d7f81ec30085afa659fd21312d3aa431844627cc59e3ff3f012a0"
        );
    }

    #[test]
    fn expiration_is_hard_capped_at_300_seconds() {
        let p = presigner();
        for requested in [301_u64, 3_600, 86_400, u64::MAX] {
            let url = p.presign_get("kits/kit.zip", requested, 1_767_225_600).unwrap();
            let marker = "X-Amz-Expires=";
            let start = url.find(marker).unwrap() + marker.len();
            let end = url[start..].find('&').unwrap_or(url.len() - start) + start;
            let on_wire: u64 = url[start..end].parse().unwrap();
            assert_eq!(on_wire, MAX_PRESIGN_EXPIRY_SECS, "cap enforced for {requested}");
            assert_eq!(on_wire, 300);
        }
    }

    #[test]
    fn amz_date_parts_match_utc_reference() {
        let (date, full) = amz_date_parts(1_767_225_600).unwrap();
        assert_eq!(date, "20260101");
        assert_eq!(full, "20260101T000000Z");
        // known mid-day instant: 2026-06-15T13:54:15Z = 1781531655 (Python-verified)
        let (date, full) = amz_date_parts(1_781_531_655).unwrap();
        assert_eq!(date, "20260615");
        assert_eq!(full, "20260615T135415Z");
        // pre-epoch — fail-closed
        assert!(amz_date_parts(-1).is_err());
        assert_eq!(amz_date_parts(0).unwrap().1, "19700101T000000Z");
    }

    #[test]
    fn bad_keys_are_rejected_fail_closed() {
        let p = presigner();
        for key in [
            "",
            "/abs/key.zip",
            "trailing/",
            "double//slash",
            "../escape",
            "kits/../escape.zip",
            "with space.zip",
            "back\\slash.zip",
        ] {
            assert!(p.presign_get(key, 300, 1_767_225_600).is_err(), "key {key:?}");
        }
    }

    #[test]
    fn presigner_config_is_fail_closed() {
        assert!(Presigner::new(R2Config {
            account_id: "  ".to_owned(),
            bucket: "b".to_owned(),
            access_key_id: "k".to_owned(),
            secret_access_key: "s".to_owned(),
        })
        .is_err());
    }

    #[test]
    fn uri_encoding_follows_rfc3986() {
        assert_eq!(uri_encode_path("kits/steel-core.zip"), "kits/steel-core.zip");
        assert_eq!(uri_encode_path("kits/steel core+1.zip"), "kits/steel%20core%2B1.zip");
        assert_eq!(
            uri_encode_query("AKID/20260101/auto/s3/aws4_request"),
            "AKID%2F20260101%2Fauto%2Fs3%2Faws4_request"
        );
        assert_eq!(uri_encode_path("a~b-c_d.e"), "a~b-c_d.e");
    }
}
