//! Application state — one fail-closed bootstrap unit:
//! validated config + WAL persistence kernel + R2 presigner.

use std::sync::Arc;
use store_db::Db;
use store_storage::Presigner;

use crate::config::{BootError, Config};

/// Shared application state (`Arc`-cloned into the Axum router and the worker).
pub struct AppState {
    /// Validated configuration.
    pub cfg: Config,
    /// Persistence kernel (WAL pool, migrations applied).
    pub db: Db,
    /// R2 presigned-GET engine (300 s hard cap).
    pub presigner: Presigner,
}

impl AppState {
    /// Full bootstrap: open the WAL pool, run the embedded migrations, build
    /// the presigner — any failure aborts startup with the offending variable named.
    ///
    /// # Errors
    /// [`BootError::Invalid`] naming `0X_DATABASE_URL` / `0X_R2_CREDENTIALS`.
    pub async fn connect(cfg: Config) -> Result<Arc<Self>, BootError> {
        let db = Db::connect(&cfg.database_url)
            .await
            .map_err(|e| BootError::Invalid("0X_DATABASE_URL", e.to_string()))?;
        db.migrate()
            .await
            .map_err(|e| BootError::Invalid("0X_DATABASE_URL", format!("migration failed: {e}")))?;
        let presigner = Presigner::new(cfg.r2.clone())
            .map_err(|e| BootError::Invalid("0X_R2_CREDENTIALS", e.to_string()))?;
        Ok(Arc::new(Self {
            cfg,
            db,
            presigner,
        }))
    }
}
