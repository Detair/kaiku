//! Error types for bot operations.

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use thiserror::Error;

/// Errors that can occur during bot operations.
#[derive(Error, Debug)]
pub enum BotError {
    /// Database error.
    #[error("Database error: {0}")]
    Database(#[from] sqlx::Error),
    /// Application not found.
    #[error("Application not found")]
    NotFound,
    /// User does not own this application.
    #[error("Forbidden: you don't own this application")]
    Forbidden,
    /// Bot user already created for this application.
    #[error("Bot user already exists for this application")]
    BotAlreadyCreated,
    /// The application has no bot user yet.
    #[error("Bot user not created yet")]
    BotNotCreated,
    /// The token could not be hashed.
    #[error("Failed to hash token")]
    TokenHash(crate::auth::kdf::KdfError),
    /// Too many password and token checks run at once; try again.
    #[error("The server is busy. Please try again in a moment.")]
    Busy,
    /// Invalid application name.
    #[error("Application name must be between 2 and 100 characters")]
    InvalidName,
}

impl From<crate::auth::kdf::KdfError> for BotError {
    fn from(e: crate::auth::kdf::KdfError) -> Self {
        match e {
            crate::auth::kdf::KdfError::Busy => Self::Busy,
            e => Self::TokenHash(e),
        }
    }
}

impl IntoResponse for BotError {
    fn into_response(self) -> Response {
        match self {
            // The one busy answer, with its code and `Retry-After`.
            Self::Busy => crate::auth::AuthError::Busy.into_response(),
            e => <(StatusCode, String)>::from(e).into_response(),
        }
    }
}

impl From<BotError> for (StatusCode, String) {
    fn from(err: BotError) -> Self {
        match err {
            BotError::Database(e) => {
                tracing::error!("Database error: {}", e);
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Internal server error".to_string(),
                )
            }
            BotError::NotFound => (StatusCode::NOT_FOUND, err.to_string()),
            BotError::Forbidden => (StatusCode::FORBIDDEN, err.to_string()),
            BotError::BotAlreadyCreated => (StatusCode::CONFLICT, err.to_string()),
            BotError::BotNotCreated => (StatusCode::BAD_REQUEST, err.to_string()),
            BotError::TokenHash(ref e) => {
                tracing::error!("Failed to hash bot token: {}", e);
                (StatusCode::INTERNAL_SERVER_ERROR, err.to_string())
            }
            BotError::Busy => (StatusCode::SERVICE_UNAVAILABLE, err.to_string()),
            BotError::InvalidName => (StatusCode::BAD_REQUEST, err.to_string()),
        }
    }
}
