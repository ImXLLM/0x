//! The strict fail-closed environment contract — 11 variables (max 12).
//!
//! Bootstrap rule: every required variable must be present **and** valid;
//! anything else aborts the process with a complete list of problems (exit 2).
//! Secrets never enter `Debug` output — the [`Config`] `Debug` impl redacts them.

use std::fmt;
use store_money::evm;
use store_storage::R2Config;

/// Runtime mode — `dev` additionally routes `/api/dev/mock-settle`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Env {
    /// Development — mock settlement endpoint exists.
    Dev,
    /// Production — dev routes are never registered.
    Prod,
}

impl Env {
    /// Wire label.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Dev => "dev",
            Self::Prod => "prod",
        }
    }
}

impl fmt::Display for Env {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for Env {
    type Err = BootError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "dev" => Ok(Self::Dev),
            "prod" => Ok(Self::Prod),
            _ => Err(BootError::Invalid("0X_ENV", format!("must be dev|prod, got {s:?}"))),
        }
    }
}

/// Bootstrap failure — the process refuses to start on any of these.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BootError {
    /// Required variables absent or blank, listed by name.
    MissingVars(Vec<&'static str>),
    /// A variable is present but invalid — `(name, honest reason)`.
    Invalid(&'static str, String),
}

impl fmt::Display for BootError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingVars(vars) => write!(
                f,
                "missing required environment variables: {}",
                vars.join(", ")
            ),
            Self::Invalid(name, reason) => write!(f, "invalid {name}: {reason}"),
        }
    }
}

impl std::error::Error for BootError {}

/// The validated server configuration.
#[derive(Clone)]
pub struct Config {
    /// Runtime mode.
    pub env: Env,
    /// TCP bind address for the `api` binary.
    pub bind_addr: String,
    /// SQLite URL (Decision 4B: a `postgres://` swap lands here later).
    pub database_url: String,
    /// Admin capability — compared constant-time against `X-0X-Key`.
    pub admin_key: String,
    /// The store's USDT deposit address (EIP-55 validated at boot).
    pub deposit_address: String,
    /// Payment window in seconds (`60..=86_400`).
    pub order_ttl_secs: i64,
    /// Cloudflare R2 credentials for presigned delivery.
    pub r2: R2Config,
    /// Optional CORS origin for `apps/web` — `None` disables CORS headers.
    pub cors_origin: Option<String>,
}

impl fmt::Debug for Config {
    /// Secrets (`admin_key`, R2 secret) are never printed.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Config")
            .field("env", &self.env)
            .field("bind_addr", &self.bind_addr)
            .field("database_url", &self.database_url)
            .field("admin_key", &"<redacted>")
            .field("deposit_address", &self.deposit_address)
            .field("order_ttl_secs", &self.order_ttl_secs)
            .field("r2.account_id", &self.r2.account_id)
            .field("r2.bucket", &self.r2.bucket)
            .field("r2.access_key_id", &self.r2.access_key_id)
            .field("r2.secret_access_key", &"<redacted>")
            .field("cors_origin", &self.cors_origin)
            .finish()
    }
}

/// Read one required variable; blank/absent names land in `missing`.
fn required(missing: &mut Vec<&'static str>, name: &'static str) -> String {
    match std::env::var(name) {
        Ok(v) if !v.trim().is_empty() => v,
        _ => {
            missing.push(name);
            String::new()
        }
    }
}

impl Config {
    /// Strict fail-closed bootstrap — collect **all** problems before failing.
    ///
    /// # Errors
    /// [`BootError::MissingVars`] and/or [`BootError::Invalid`] with honest reasons.
    pub fn from_env() -> Result<Self, BootError> {
        let mut missing: Vec<&'static str> = Vec::new();
        let env_s = required(&mut missing, "0X_ENV");
        let bind_addr = required(&mut missing, "0X_BIND_ADDR");
        let database_url = required(&mut missing, "0X_DATABASE_URL");
        let admin_key = required(&mut missing, "0X_ADMIN_KEY");
        let deposit_address = required(&mut missing, "0X_DEPOSIT_ADDRESS");
        let order_ttl_s = required(&mut missing, "0X_ORDER_TTL_SECS");
        let account_id = required(&mut missing, "0X_R2_ACCOUNT_ID");
        let bucket = required(&mut missing, "0X_R2_BUCKET");
        let access_key_id = required(&mut missing, "0X_R2_ACCESS_KEY_ID");
        let secret_access_key = required(&mut missing, "0X_R2_SECRET_ACCESS_KEY");
        let cors_raw = std::env::var("0X_CORS_ORIGIN")
            .ok()
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty());
        if !missing.is_empty() {
            return Err(BootError::MissingVars(missing));
        }

        let env = env_s.parse::<Env>()?;
        let order_ttl_secs: i64 = order_ttl_s
            .trim()
            .parse()
            .map_err(|_| BootError::Invalid("0X_ORDER_TTL_SECS", "must be an integer".into()))?;
        if !(60..=86_400).contains(&order_ttl_secs) {
            return Err(BootError::Invalid(
                "0X_ORDER_TTL_SECS",
                "must be 60..=86_400 seconds".into(),
            ));
        }
        if admin_key.trim().len() < 16 {
            return Err(BootError::Invalid(
                "0X_ADMIN_KEY",
                "must be at least 16 characters".into(),
            ));
        }
        evm::validate_eip55(deposit_address.trim())
            .map_err(|e| BootError::Invalid("0X_DEPOSIT_ADDRESS", e.to_string()))?;
        if let Some(origin) = &cors_raw {
            if !origin.starts_with("http://") && !origin.starts_with("https://") {
                return Err(BootError::Invalid(
                    "0X_CORS_ORIGIN",
                    "must be an http(s) origin".into(),
                ));
            }
        }

        Ok(Self {
            env,
            bind_addr: bind_addr.trim().to_owned(),
            database_url,
            admin_key,
            deposit_address: deposit_address.trim().to_owned(),
            order_ttl_secs,
            r2: R2Config {
                account_id,
                bucket,
                access_key_id,
                secret_access_key,
            },
            cors_origin: cors_raw,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_parses_the_two_modes_only() {
        assert_eq!("dev".parse::<Env>().unwrap(), Env::Dev);
        assert_eq!("PROD".parse::<Env>().unwrap(), Env::Prod);
        assert_eq!(" dev ".parse::<Env>().unwrap(), Env::Dev);
        assert!("staging".parse::<Env>().is_err());
    }

    #[test]
    fn boot_error_display_is_honest() {
        let e = BootError::MissingVars(vec!["0X_ADMIN_KEY", "0X_R2_BUCKET"]);
        assert!(e.to_string().contains("0X_ADMIN_KEY"));
        assert!(e.to_string().contains("0X_R2_BUCKET"));
        let e = BootError::Invalid("0X_ENV", "must be dev|prod".into());
        assert!(e.to_string().contains("invalid 0X_ENV"));
    }

    #[test]
    fn config_debug_redacts_secrets() {
        let cfg = Config {
            env: Env::Dev,
            bind_addr: "127.0.0.1:8080".to_owned(),
            database_url: "sqlite:data/0x.db".to_owned(),
            admin_key: "super-secret-admin-key".to_owned(),
            deposit_address: "0xd1220a0cf47c7b9be7a2e6ba89f429762e7b9adb".to_owned(),
            order_ttl_secs: 1_800,
            r2: R2Config {
                account_id: "acc".to_owned(),
                bucket: "b".to_owned(),
                access_key_id: "ak".to_owned(),
                secret_access_key: "super-secret-r2-key".to_owned(),
            },
            cors_origin: None,
        };
        let dbg = format!("{cfg:?}");
        assert!(!dbg.contains("super-secret"), "secrets must be redacted: {dbg}");
        assert!(dbg.contains("<redacted>"));
    }
}
