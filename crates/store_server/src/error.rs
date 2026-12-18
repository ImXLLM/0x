//! API error mapping — every failure leaves as a JSON envelope
//! `{"error": CODE, "message": honest reason}` with the right status code.

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::json;
use store_db::DbError;
use store_money::micro::MicroError;
use store_storage::StorageError;

/// The canonical API error — construct via [`ApiError::new`] or the `From` impls.
#[derive(Debug)]
pub struct ApiError {
    /// HTTP status.
    pub status: StatusCode,
    /// Stable machine code.
    pub code: &'static str,
    /// Honest, human-readable reason (never includes secrets).
    pub message: String,
}

impl ApiError {
    /// Build an error.
    #[must_use]
    pub fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (
            self.status,
            Json(json!({ "error": self.code, "message": self.message })),
        )
            .into_response()
    }
}

impl From<DbError> for ApiError {
    fn from(e: DbError) -> Self {
        eprintln!("[api] db error: {e}");
        Self::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "DB_ERROR",
            "internal storage error",
        )
    }
}

impl From<StorageError> for ApiError {
    fn from(e: StorageError) -> Self {
        eprintln!("[api] storage error: {e}");
        Self::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "STORAGE_ERROR",
            "internal delivery error",
        )
    }
}

impl From<MicroError> for ApiError {
    fn from(e: MicroError) -> Self {
        Self::new(StatusCode::UNPROCESSABLE_ENTITY, "INVALID_AMOUNT", e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_envelope_is_stable() {
        let e = ApiError::new(StatusCode::CONFLICT, "UNDERPAID", "paid too little");
        assert_eq!(e.status, StatusCode::CONFLICT);
        assert_eq!(e.code, "UNDERPAID");
        assert_eq!(e.message, "paid too little");
    }
}
