//! # z8run-storage
//!
//! Dual SQLite/PostgreSQL persistence layer.
//! Provides a common abstraction that makes backend switching
//! transparent to the rest of the system.

pub mod credential_vault;
pub mod migration;
pub mod postgres;
pub mod repository;
pub mod sqlite;

use thiserror::Error;

/// Errors from the storage layer.
#[derive(Debug, Error)]
pub enum StorageError {
    #[error("Database error: {0}")]
    Database(String),

    #[error("Flow not found: {0}")]
    FlowNotFound(uuid::Uuid),

    #[error("User not found: {0}")]
    UserNotFound(String),

    #[error("Serialization error: {0}")]
    Serialization(String),

    #[error("Encryption error: {0}")]
    Encryption(String),

    #[error("Migration error: {0}")]
    Migration(String),

    #[error("Conflict: {0}")]
    Conflict(String),
    #[error("Integration binding not found: {0}")]
    IntegrationBindingNotFound(uuid::Uuid),

    #[error("Integration key not found: {0}")]
    IntegrationKeyNotFound(uuid::Uuid),
    #[error("Resonate promise not found: {0}")]
    ResonatePromiseNotFound(String),
}

/// Username given to an OIDC-only user: `oidc-` + lowercase SHA-256 hex of
/// `issuer + "\n" + subject`.
pub fn oidc_username(issuer: &str, subject: &str) -> String {
    use sha2::{Digest, Sha256};
    use std::fmt::Write;
    let digest = Sha256::digest(format!("{issuer}\n{subject}").as_bytes());
    digest.iter().fold(String::from("oidc-"), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

/// Maps a unique-constraint violation to `Conflict`, anything else to `Database`.
pub(crate) fn conflict_or_db(e: sqlx::Error, what: &str) -> StorageError {
    match &e {
        sqlx::Error::Database(d) if d.is_unique_violation() => {
            StorageError::Conflict(what.to_string())
        }
        _ => e.into(),
    }
}

impl From<sqlx::Error> for StorageError {
    fn from(e: sqlx::Error) -> Self {
        Self::Database(e.to_string())
    }
}

/// Storage backend type.
#[derive(Debug, Clone)]
pub enum StorageBackend {
    /// SQLite for standalone/edge (local file).
    Sqlite { path: String },
    /// PostgreSQL for cloud/multi-tenant.
    Postgres { url: String },
}

impl StorageBackend {
    /// Creates a SQLite backend with default path.
    pub fn sqlite_default() -> Self {
        Self::Sqlite {
            path: "./data/z8run.db".to_string(),
        }
    }

    /// Returns the connection URL for sqlx.
    pub fn connection_url(&self) -> String {
        match self {
            Self::Sqlite { path } => format!("sqlite://{}?mode=rwc", path),
            Self::Postgres { url } => url.clone(),
        }
    }
}
