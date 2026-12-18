//! Store DB error — fail-closed; the server layer maps these to HTTP.

use std::fmt;

/// Persistence-layer error.
#[derive(Debug)]
pub enum DbError {
    /// Invalid connection URL / filesystem preparation failure.
    Configuration(String),
    /// Underlying sqlx failure.
    Sqlx(sqlx::Error),
    /// Embedded migration run failure.
    Migration(String),
}

impl fmt::Display for DbError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Configuration(m) => write!(f, "database configuration error: {m}"),
            Self::Sqlx(e) => write!(f, "database error: {e}"),
            Self::Migration(m) => write!(f, "migration error: {m}"),
        }
    }
}

impl std::error::Error for DbError {}

impl From<sqlx::Error> for DbError {
    fn from(e: sqlx::Error) -> Self {
        Self::Sqlx(e)
    }
}

impl DbError {
    /// Is this a UNIQUE-constraint violation? Portable across the Decision-4B
    /// backends (SQLite wording and PostgreSQL wording are both recognized).
    #[must_use]
    pub fn is_unique_violation(&self) -> bool {
        match self {
            Self::Sqlx(sqlx::Error::Database(db)) => {
                let m = db.message();
                m.contains("UNIQUE constraint failed")
                    || m.contains("duplicate key value violates unique constraint")
            }
            _ => false,
        }
    }
}

/// Standard store-db result.
pub type DbResult<T> = Result<T, DbError>;
