//! STEP-4 PROPERTY TESTS — the `SigV4` presigner under fuzz with shrinking.
//!
//! The unit tests pin the golden vector; the properties pin the LAWS: every
//! minted URL is deterministic and well-formed, the canonical query is
//! alphabetically sorted (the `SigV4` requirement), the 300 s expiry cap holds
//! for every requested lifetime, the date stamps are valid UTC for the whole
//! supported epoch, and hostile keys fail closed — always, by construction.

#![forbid(unsafe_code)]

use proptest::prelude::*;
use store_storage::{Presigner, R2Config, MAX_PRESIGN_EXPIRY_SECS};

fn presigner() -> Presigner {
    Presigner::new(R2Config {
        account_id: "propaccountid".to_owned(),
        bucket: "0x-prop-bucket".to_owned(),
        access_key_id: "AKIDPROPACCESSKEY".to_owned(),
        secret_access_key: "prop-secret-access-key-0123456789abcdef".to_owned(),
    })
    .unwrap()
}

/// Keys that start with an alnum can never be empty, "/"-framed, or "."-shaped.
fn valid_key() -> impl Strategy<Value = String> {
    proptest::collection::vec("[a-zA-Z0-9][a-zA-Z0-9._-]{0,15}", 1..=4)
        .prop_map(|segments| segments.join("/"))
}

/// The presigner's own key contract, restated for the property to verify.
fn key_is_usable(key: &str) -> bool {
    !key.is_empty()
        && !key.starts_with('/')
        && !key.ends_with('/')
        && key.split('/').all(|seg| !seg.is_empty() && seg != "." && seg != "..")
        && !key.bytes().any(|b| b.is_ascii_control() || b == b' ' || b == b'\\')
}

proptest! {
    /// Same inputs → byte-identical URL; different instant → different
    /// signature; the signature is always 64 hex characters.
    #[test]
    fn presigned_urls_are_deterministic_with_a_64hex_signature(
        key in valid_key(),
        now in 0..=4_000_000_000_i64,
    ) {
        let p = presigner();
        let u1 = p.presign_get(&key, MAX_PRESIGN_EXPIRY_SECS, now).unwrap();
        let u2 = p.presign_get(&key, MAX_PRESIGN_EXPIRY_SECS, now).unwrap();
        prop_assert_eq!(&u1, &u2, "presigning must be a pure function");
        let sig = u1.rsplit("X-Amz-Signature=").next().unwrap().to_owned();
        prop_assert_eq!(sig.len(), 64, "SHA-256 hex is 64 characters");
        prop_assert!(sig.bytes().all(|b| b.is_ascii_hexdigit()));
        let u3 = p.presign_get(&key, MAX_PRESIGN_EXPIRY_SECS, now + 1).unwrap();
        prop_assert_ne!(&u1, &u3, "a different instant must mint a different signature");
    }

    /// The canonical query is alphabetically sorted — the SigV4 mandate — and
    /// the signature is appended AFTER it (the signature is never part of the
    /// string it signs).
    #[test]
    fn canonical_query_params_are_alphabetically_sorted(
        key in valid_key(),
        now in 0..=4_000_000_000_i64,
        expires in 1..=1000_u64,
    ) {
        let url = presigner().presign_get(&key, expires, now).unwrap();
        let query = url.split('?').nth(1).unwrap();
        let names: Vec<&str> = query.split('&').map(|p| p.split('=').next().unwrap()).collect();
        prop_assert_eq!(names.len(), 6, "five signed params + the appended signature");
        prop_assert_eq!(names[5], "X-Amz-Signature", "the signature rides last, unsigned");
        let canonical = &names[..5];
        let mut sorted = canonical.to_vec();
        sorted.sort_unstable();
        prop_assert_eq!(canonical, sorted, "the signed query must be sorted by name");
    }

    /// The expiry is hard-capped at 300 s for every requested lifetime, and
    /// the credential scope carries the same date stamp as the wire X-Amz-Date.
    #[test]
    fn expiry_cap_and_date_scope_are_guarantees(
        key in valid_key(),
        now in 0..=4_000_000_000_i64,
        expires in 0..=100_000_u64,
    ) {
        let url = presigner().presign_get(&key, expires, now).unwrap();
        let on_wire = url
            .split("X-Amz-Expires=")
            .nth(1)
            .unwrap()
            .split('&')
            .next()
            .unwrap()
            .parse::<u64>()
            .unwrap();
        prop_assert_eq!(on_wire, expires.min(MAX_PRESIGN_EXPIRY_SECS), "cap is clamped, never exceeded");

        let stamp = url.split("X-Amz-Date=").nth(1).unwrap().split('&').next().unwrap();
        prop_assert_eq!(stamp.len(), 16, "YYYYMMDDThhmmssZ");
        prop_assert!(stamp.ends_with('Z'));
        let date = &stamp[..8];
        prop_assert!(date.bytes().all(|b| b.is_ascii_digit()));
        let scope_date = url
            .split("X-Amz-Credential=")
            .nth(1)
            .unwrap()
            .split('&')
            .next()
            .unwrap()
            .split("%2F")
            .nth(1)
            .unwrap();
        prop_assert_eq!(scope_date, date, "scope and wire stamp share the same UTC day");
        let y: i64 = date[..4].parse().unwrap();
        let m: i64 = date[4..6].parse().unwrap();
        let d: i64 = date[6..].parse().unwrap();
        prop_assert!((1970..=2100).contains(&y) && (1..=12).contains(&m) && (1..=31).contains(&d));
    }

    /// Hostile keys fail closed — every poison shape, on every body.
    #[test]
    fn hostile_keys_always_fail_closed(prefix in ".*", suffix in ".*", poison in 0..7_usize) {
        let key = match poison {
            0 => format!("/{prefix}{suffix}"),           // absolute
            1 => format!("{prefix}{suffix}/"),           // trailing slash
            2 => format!("{prefix}//{suffix}"),          // empty segment
            3 => format!("{prefix}/../{suffix}"),        // traversal
            4 => format!("{prefix}{suffix} "),           // whitespace
            5 => format!("{prefix}\\{suffix}"),          // backslash
            _ => format!("{prefix}\u{7}{suffix}"),       // control character
        };
        prop_assert!(!key_is_usable(&key), "the poison must be fatal for {key:?}");
        prop_assert!(
            presigner().presign_get(&key, 300, 1_767_225_600).is_err(),
            "fail-closed for {key:?}"
        );
    }

    /// Keys the contract accepts always mint; the encoded path preserves `/`
    /// and percent-encodes everything unreserved-hostile.
    #[test]
    fn accepted_keys_always_mint_wellformed_urls(key in valid_key(), now in 0..=4_000_000_000_i64) {
        let p = presigner();
        prop_assert!(key_is_usable(&key), "strategy keys must satisfy the contract");
        let url = p.presign_get(&key, 300, now).unwrap();
        let expected_uri = format!("https://propaccountid.r2.cloudflarestorage.com/0x-prop-bucket/{key}");
        prop_assert!(
            url.starts_with(&expected_uri),
            "path must carry the bucket and the raw key: {url}"
        );
    }
}
