//! Server utilities — wall clock, constant-time equality, input shape validators.

/// Unix seconds — the single wall-clock source for the whole server.
///
/// # Panics
/// Only on a machine whose clock is set before 1970 — fail-closed by design.
#[must_use]
pub fn unix_now() -> i64 {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("system clock before the Unix epoch")
        .as_secs();
    i64::try_from(secs).expect("u64 Unix seconds always fit i64")
}

/// Constant-time string equality — the length difference is folded into the
/// accumulator and the loop always runs to completion, so neither content nor
/// length leaks through early exits. Empty strings never match.
#[must_use]
pub fn ct_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    let mut acc = u32::try_from(a.len() ^ b.len()).unwrap_or(1);
    for i in 0..a.len().max(b.len()) {
        let x = a.get(i).copied().unwrap_or(0);
        let y = b.get(i).copied().unwrap_or(0);
        acc |= u32::from(x ^ y);
    }
    acc == 0 && !a.is_empty()
}

/// Slug grammar: `^[a-z0-9][a-z0-9-]{0,62}[a-z0-9]$` — no leading/trailing dash.
#[must_use]
pub fn is_valid_slug(slug: &str) -> bool {
    let b = slug.as_bytes();
    if b.is_empty() || b.len() > 64 {
        return false;
    }
    for (i, c) in b.iter().enumerate() {
        match c {
            b'a'..=b'z' | b'0'..=b'9' => {}
            b'-' if i > 0 && i + 1 < b.len() => {}
            _ => return false,
        }
    }
    true
}

/// Rough email shape — one `@`, non-empty local and dotted domain, ≤ 254 chars.
/// (Full RFC-5322 validation is deliberately out of Step-1 scope; the field is
/// optional and the delivery channel is the order status endpoint.)
#[must_use]
pub fn is_plausible_email(email: &str) -> bool {
    if email.len() > 254 || email.contains(' ') {
        return false;
    }
    match email.split_once('@') {
        Some((local, domain)) => {
            !local.is_empty()
                && !domain.is_empty()
                && domain.contains('.')
                && !domain.starts_with('.')
                && !domain.ends_with('.')
        }
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ct_eq_is_exact_and_fails_closed() {
        assert!(ct_eq("token-token", "token-token"));
        assert!(!ct_eq("token-token", "token-token2"));
        assert!(!ct_eq("token-token", "token-tokenx"));
        assert!(!ct_eq("", ""));
        assert!(!ct_eq("a", ""));
        assert!(!ct_eq("", "a"));
        assert!(!ct_eq("A", "a"));
    }

    #[test]
    fn slug_grammar_is_strict() {
        assert!(is_valid_slug("steel-core"));
        assert!(is_valid_slug("a"));
        assert!(is_valid_slug("kit-2-v3"));
        assert!(!is_valid_slug(""));
        assert!(!is_valid_slug("-lead"));
        assert!(!is_valid_slug("trail-"));
        assert!(!is_valid_slug("has space"));
        assert!(!is_valid_slug("UPPER"));
        assert!(!is_valid_slug("--"));
        assert!(!is_valid_slug(&"a".repeat(65)));
    }

    #[test]
    fn email_shape_is_plausible_only() {
        assert!(is_plausible_email("buyer@example.com"));
        assert!(is_plausible_email("a.b@sub.domain.io"));
        assert!(!is_plausible_email("no-at-sign"));
        assert!(!is_plausible_email("a@nodot"));
        assert!(!is_plausible_email("@domain.com"));
        assert!(!is_plausible_email("local@"));
        assert!(!is_plausible_email("two words@x.com"));
    }
}
