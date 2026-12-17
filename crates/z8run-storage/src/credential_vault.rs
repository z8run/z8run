//! Encrypted credentials vault (AES-256-GCM).
//!
//! Stores API keys, tokens, and secrets securely.
//! WASM nodes only receive temporary tokens, never the actual key.

use aes_gcm::{
    aead::{Aead, AeadCore, KeyInit, OsRng, Payload},
    Aes256Gcm, Nonce,
};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::StorageError;

/// Trait for the credentials vault.
///
/// Secrets are isolated per workspace: a key name is unique inside a
/// workspace, two workspaces may reuse it independently, and no operation can
/// read, overwrite, or delete another workspace's secret.
#[async_trait::async_trait]
pub trait CredentialVault: Send + Sync {
    /// Stores an encrypted credential in a workspace. `created_by` is
    /// attribution stored on insert only.
    async fn store_in_workspace(
        &self,
        workspace_id: Uuid,
        key: &str,
        value: &str,
        created_by: Option<Uuid>,
    ) -> Result<(), StorageError>;

    /// Retrieves a decrypted credential of a workspace.
    async fn retrieve_in_workspace(
        &self,
        workspace_id: Uuid,
        key: &str,
    ) -> Result<String, StorageError>;

    /// Deletes a credential of a workspace.
    async fn delete_in_workspace(&self, workspace_id: Uuid, key: &str) -> Result<(), StorageError>;

    /// Lists the keys of a workspace (without values).
    async fn list_keys_in_workspace(&self, workspace_id: Uuid)
        -> Result<Vec<String>, StorageError>;

    /// Issues a short-lived temporary token for a WASM node, scoped to the
    /// credential's workspace.
    async fn issue_temporary_token_in_workspace(
        &self,
        workspace_id: Uuid,
        credential_key: &str,
        ttl_seconds: u64,
    ) -> Result<String, StorageError>;
}

/// AES-256-GCM encryption helper.
pub struct VaultCrypto {
    cipher: Aes256Gcm,
}

impl VaultCrypto {
    /// Creates a new VaultCrypto from a 32-byte key.
    /// Panics if the key is not exactly 32 bytes. Use `from_secret` for
    /// arbitrary-length passphrases (it hashes them to 32 bytes via SHA-256).
    pub fn new(key: &[u8]) -> Self {
        assert!(
            key.len() == 32,
            "AES-256-GCM key must be exactly 32 bytes, got {}",
            key.len()
        );
        let cipher = Aes256Gcm::new_from_slice(key).expect("AES-256-GCM key must be 32 bytes");
        Self { cipher }
    }

    /// Derives a vault key from a string secret (e.g. JWT secret or env var).
    pub fn from_secret(secret: &str) -> Self {
        let hash = Sha256::digest(secret.as_bytes());
        Self::new(&hash)
    }

    /// Encrypts plaintext. Returns (ciphertext, nonce).
    pub fn encrypt(&self, plaintext: &[u8]) -> Result<(Vec<u8>, Vec<u8>), StorageError> {
        // A fresh random 96-bit nonce from the OS for every encryption.
        let nonce = Aes256Gcm::generate_nonce(&mut OsRng);

        let ciphertext = self
            .cipher
            .encrypt(&nonce, plaintext)
            .map_err(|e| StorageError::Encryption(format!("Encryption failed: {}", e)))?;

        Ok((ciphertext, nonce.to_vec()))
    }

    /// Decrypts ciphertext using the provided nonce.
    pub fn decrypt(&self, ciphertext: &[u8], nonce: &[u8]) -> Result<Vec<u8>, StorageError> {
        if nonce.len() != 12 {
            return Err(StorageError::Encryption("Invalid nonce length".to_string()));
        }
        let nonce = Nonce::from_slice(nonce);

        self.cipher
            .decrypt(nonce, ciphertext)
            .map_err(|e| StorageError::Encryption(format!("Decryption failed: {}", e)))
    }

    /// Encrypts plaintext with authenticated but unencrypted contextual data.
    pub fn encrypt_with_aad(
        &self,
        plaintext: &[u8],
        aad: &[u8],
    ) -> Result<(Vec<u8>, Vec<u8>), StorageError> {
        let nonce = Aes256Gcm::generate_nonce(&mut OsRng);
        let ciphertext = self
            .cipher
            .encrypt(
                &nonce,
                Payload {
                    msg: plaintext,
                    aad,
                },
            )
            .map_err(|error| StorageError::Encryption(format!("Encryption failed: {error}")))?;
        Ok((ciphertext, nonce.to_vec()))
    }

    /// Decrypts ciphertext only when its authenticated context matches.
    pub fn decrypt_with_aad(
        &self,
        ciphertext: &[u8],
        nonce: &[u8],
        aad: &[u8],
    ) -> Result<Vec<u8>, StorageError> {
        if nonce.len() != 12 {
            return Err(StorageError::Encryption("Invalid nonce length".to_string()));
        }
        self.cipher
            .decrypt(
                Nonce::from_slice(nonce),
                Payload {
                    msg: ciphertext,
                    aad,
                },
            )
            .map_err(|error| StorageError::Encryption(format!("Decryption failed: {error}")))
    }

    /// Builds the temporary token handed to WASM nodes:
    /// `hex(nonce):hex(encrypt(value|expiry))`.
    pub fn temporary_token(&self, value: &str, ttl_seconds: u64) -> Result<String, StorageError> {
        use std::fmt::Write;
        let expiry = chrono::Utc::now().timestamp() + ttl_seconds as i64;
        let (ciphertext, nonce) = self.encrypt(format!("{}|{}", value, expiry).as_bytes())?;

        let mut token = String::new();
        for b in &nonce {
            write!(token, "{:02x}", b).unwrap();
        }
        token.push(':');
        for b in &ciphertext {
            write!(token, "{:02x}", b).unwrap();
        }
        Ok(token)
    }
}

/// PostgreSQL-backed credential vault using AES-256-GCM.
pub struct PgCredentialVault {
    pool: sqlx::PgPool,
    crypto: VaultCrypto,
}

impl PgCredentialVault {
    pub fn new(pool: sqlx::PgPool, encryption_key: &str) -> Self {
        Self {
            pool,
            crypto: VaultCrypto::from_secret(encryption_key),
        }
    }
}

#[async_trait::async_trait]
impl CredentialVault for PgCredentialVault {
    async fn store_in_workspace(
        &self,
        workspace_id: Uuid,
        key: &str,
        value: &str,
        created_by: Option<Uuid>,
    ) -> Result<(), StorageError> {
        let (ciphertext, nonce) = self.crypto.encrypt(value.as_bytes())?;
        let now = chrono::Utc::now();

        sqlx::query(
            r#"INSERT INTO credentials (workspace_id, user_id, key, encrypted_value, nonce, created_at, updated_at)
               VALUES ($1, $2, $3, $4, $5, $6, $7)
               ON CONFLICT(workspace_id, key) DO UPDATE SET
                   encrypted_value = EXCLUDED.encrypted_value,
                   nonce = EXCLUDED.nonce,
                   updated_at = EXCLUDED.updated_at"#,
        )
        .bind(workspace_id.to_string())
        .bind(created_by.map(|u| u.to_string()))
        .bind(key)
        .bind(&ciphertext)
        .bind(&nonce)
        .bind(now)
        .bind(now)
        .execute(&self.pool)
        .await?;

        Ok(())
    }

    async fn retrieve_in_workspace(
        &self,
        workspace_id: Uuid,
        key: &str,
    ) -> Result<String, StorageError> {
        let row: (Vec<u8>, Vec<u8>) = sqlx::query_as(
            "SELECT encrypted_value, nonce FROM credentials WHERE workspace_id = $1 AND key = $2",
        )
        .bind(workspace_id.to_string())
        .bind(key)
        .fetch_optional(&self.pool)
        .await?
        .ok_or_else(|| StorageError::Encryption(format!("Credential not found: {}", key)))?;

        let plaintext = self.crypto.decrypt(&row.0, &row.1)?;
        String::from_utf8(plaintext)
            .map_err(|e| StorageError::Encryption(format!("Invalid UTF-8: {}", e)))
    }

    async fn delete_in_workspace(&self, workspace_id: Uuid, key: &str) -> Result<(), StorageError> {
        sqlx::query("DELETE FROM credentials WHERE workspace_id = $1 AND key = $2")
            .bind(workspace_id.to_string())
            .bind(key)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    async fn list_keys_in_workspace(
        &self,
        workspace_id: Uuid,
    ) -> Result<Vec<String>, StorageError> {
        let rows: Vec<(String,)> =
            sqlx::query_as("SELECT key FROM credentials WHERE workspace_id = $1 ORDER BY key")
                .bind(workspace_id.to_string())
                .fetch_all(&self.pool)
                .await?;
        Ok(rows.into_iter().map(|(k,)| k).collect())
    }

    async fn issue_temporary_token_in_workspace(
        &self,
        workspace_id: Uuid,
        credential_key: &str,
        ttl_seconds: u64,
    ) -> Result<String, StorageError> {
        let value = self
            .retrieve_in_workspace(workspace_id, credential_key)
            .await?;
        self.crypto.temporary_token(&value, ttl_seconds)
    }
}

/// SQLite-backed credential vault using AES-256-GCM.
pub struct SqliteCredentialVault {
    pool: sqlx::SqlitePool,
    crypto: VaultCrypto,
}

impl SqliteCredentialVault {
    pub fn new(pool: sqlx::SqlitePool, encryption_key: &str) -> Self {
        Self {
            pool,
            crypto: VaultCrypto::from_secret(encryption_key),
        }
    }
}

#[async_trait::async_trait]
impl CredentialVault for SqliteCredentialVault {
    async fn store_in_workspace(
        &self,
        workspace_id: Uuid,
        key: &str,
        value: &str,
        created_by: Option<Uuid>,
    ) -> Result<(), StorageError> {
        let (ciphertext, nonce) = self.crypto.encrypt(value.as_bytes())?;
        let now = chrono::Utc::now().to_rfc3339();

        sqlx::query(
            r#"INSERT INTO credentials (workspace_id, user_id, key, encrypted_value, nonce, created_at, updated_at)
               VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
               ON CONFLICT(workspace_id, key) DO UPDATE SET
                   encrypted_value = excluded.encrypted_value,
                   nonce = excluded.nonce,
                   updated_at = excluded.updated_at"#,
        )
        .bind(workspace_id.to_string())
        .bind(created_by.map(|u| u.to_string()))
        .bind(key)
        .bind(&ciphertext)
        .bind(&nonce)
        .bind(now.clone())
        .bind(now)
        .execute(&self.pool)
        .await?;

        Ok(())
    }

    async fn retrieve_in_workspace(
        &self,
        workspace_id: Uuid,
        key: &str,
    ) -> Result<String, StorageError> {
        let row: (Vec<u8>, Vec<u8>) = sqlx::query_as(
            "SELECT encrypted_value, nonce FROM credentials WHERE workspace_id = ?1 AND key = ?2",
        )
        .bind(workspace_id.to_string())
        .bind(key)
        .fetch_optional(&self.pool)
        .await?
        .ok_or_else(|| StorageError::Encryption(format!("Credential not found: {}", key)))?;

        let plaintext = self.crypto.decrypt(&row.0, &row.1)?;
        String::from_utf8(plaintext)
            .map_err(|e| StorageError::Encryption(format!("Invalid UTF-8: {}", e)))
    }

    async fn delete_in_workspace(&self, workspace_id: Uuid, key: &str) -> Result<(), StorageError> {
        sqlx::query("DELETE FROM credentials WHERE workspace_id = ?1 AND key = ?2")
            .bind(workspace_id.to_string())
            .bind(key)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    async fn list_keys_in_workspace(
        &self,
        workspace_id: Uuid,
    ) -> Result<Vec<String>, StorageError> {
        let rows: Vec<(String,)> =
            sqlx::query_as("SELECT key FROM credentials WHERE workspace_id = ?1 ORDER BY key")
                .bind(workspace_id.to_string())
                .fetch_all(&self.pool)
                .await?;
        Ok(rows.into_iter().map(|(k,)| k).collect())
    }

    async fn issue_temporary_token_in_workspace(
        &self,
        workspace_id: Uuid,
        credential_key: &str,
        ttl_seconds: u64,
    ) -> Result<String, StorageError> {
        let value = self
            .retrieve_in_workspace(workspace_id, credential_key)
            .await?;
        self.crypto.temporary_token(&value, ttl_seconds)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repository::personal_workspace_id;

    #[test]
    fn test_vault_crypto_roundtrip() {
        let crypto = VaultCrypto::from_secret("test-secret-key");
        let plaintext = b"my-api-key-12345";

        let (ciphertext, nonce) = crypto.encrypt(plaintext).unwrap();
        assert_ne!(ciphertext, plaintext);

        let decrypted = crypto.decrypt(&ciphertext, &nonce).unwrap();
        assert_eq!(decrypted, plaintext);
    }

    #[test]
    fn test_vault_crypto_different_nonces() {
        let crypto = VaultCrypto::from_secret("test-secret");
        let plaintext = b"same-plaintext";

        let (ct1, n1) = crypto.encrypt(plaintext).unwrap();
        let (ct2, n2) = crypto.encrypt(plaintext).unwrap();

        // Different nonces → different ciphertexts
        assert_ne!(n1, n2);
        assert_ne!(ct1, ct2);

        // Both decrypt to the same plaintext
        assert_eq!(crypto.decrypt(&ct1, &n1).unwrap(), plaintext);
        assert_eq!(crypto.decrypt(&ct2, &n2).unwrap(), plaintext);
    }

    #[test]
    fn checkpoint_ciphertext_is_bound_to_its_associated_context() {
        let crypto = VaultCrypto::from_secret("test-checkpoint-key");
        let context = b"workspace:job";
        let (ciphertext, nonce) = crypto.encrypt_with_aad(b"checkpoint", context).unwrap();

        assert_eq!(
            crypto
                .decrypt_with_aad(&ciphertext, &nonce, context)
                .unwrap(),
            b"checkpoint"
        );
        assert!(crypto
            .decrypt_with_aad(&ciphertext, &nonce, b"other-workspace:job")
            .is_err());
    }

    #[test]
    fn test_vault_crypto_wrong_key() {
        let crypto1 = VaultCrypto::from_secret("key-one");
        let crypto2 = VaultCrypto::from_secret("key-two");

        let (ciphertext, nonce) = crypto1.encrypt(b"secret").unwrap();
        assert!(crypto2.decrypt(&ciphertext, &nonce).is_err());
    }

    /// An in-memory SQLite vault (single shared connection so the database
    /// survives across queries) plus the storage used to register users.
    async fn memory_vault() -> (SqliteCredentialVault, crate::sqlite::SqliteStorage) {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("connect in-memory sqlite");
        crate::migration::run_sqlite_migrations(&pool)
            .await
            .expect("run migrations");
        (
            SqliteCredentialVault::new(pool.clone(), "test-vault-secret"),
            crate::sqlite::SqliteStorage::from_pool(pool),
        )
    }

    async fn register(storage: &crate::sqlite::SqliteStorage, name: &str) -> Uuid {
        use crate::repository::{UserRecord, UserRepository};
        let id = Uuid::now_v7();
        storage
            .create_user(&UserRecord {
                id,
                email: format!("{name}@example.com"),
                username: name.to_string(),
                password_hash: "x".to_string(),
                roles: vec!["user".to_string()],
                created_at: chrono::Utc::now(),
                updated_at: chrono::Utc::now(),
            })
            .await
            .unwrap();
        id
    }

    #[tokio::test]
    async fn vault_is_isolated_per_workspace() {
        let (vault, storage) = memory_vault().await;
        let alice = register(&storage, "alice").await;
        let bob = register(&storage, "bob").await;
        let alice_workspace = personal_workspace_id(alice);
        let bob_workspace = personal_workspace_id(bob);

        vault
            .store_in_workspace(alice_workspace, "api_key", "alice-secret", Some(alice))
            .await
            .unwrap();
        vault
            .store_in_workspace(bob_workspace, "api_key", "bob-secret", Some(bob))
            .await
            .unwrap();

        assert_eq!(
            vault
                .retrieve_in_workspace(alice_workspace, "api_key")
                .await
                .unwrap(),
            "alice-secret"
        );
        assert_eq!(
            vault
                .retrieve_in_workspace(bob_workspace, "api_key")
                .await
                .unwrap(),
            "bob-secret"
        );
        assert!(vault
            .retrieve_in_workspace(alice_workspace, "bob_only")
            .await
            .is_err());
        assert_eq!(
            vault.list_keys_in_workspace(alice_workspace).await.unwrap(),
            vec!["api_key"]
        );
        assert_eq!(
            vault.list_keys_in_workspace(bob_workspace).await.unwrap(),
            vec!["api_key"]
        );
    }

    #[tokio::test]
    async fn vault_delete_only_affects_its_workspace() {
        let (vault, storage) = memory_vault().await;
        let alice = register(&storage, "alice").await;
        let bob = register(&storage, "bob").await;
        let alice_workspace = personal_workspace_id(alice);
        let bob_workspace = personal_workspace_id(bob);

        vault
            .store_in_workspace(alice_workspace, "shared_name", "alice-secret", Some(alice))
            .await
            .unwrap();
        vault
            .store_in_workspace(bob_workspace, "shared_name", "bob-secret", Some(bob))
            .await
            .unwrap();

        vault
            .delete_in_workspace(alice_workspace, "shared_name")
            .await
            .unwrap();
        assert!(vault
            .retrieve_in_workspace(alice_workspace, "shared_name")
            .await
            .is_err());
        assert_eq!(
            vault
                .retrieve_in_workspace(bob_workspace, "shared_name")
                .await
                .unwrap(),
            "bob-secret"
        );
    }

    #[tokio::test]
    async fn workspace_repository_vault_is_scoped_to_the_workspace() {
        use crate::repository::WorkspaceRepository;
        let (vault, storage) = memory_vault().await;
        let alice = register(&storage, "alice").await;
        let team = storage.create_workspace(alice, "team").await.unwrap().id;
        let personal = personal_workspace_id(alice);

        // Same key name in two workspaces of one user stays independent.
        vault
            .store_in_workspace(team, "k", "team-secret", Some(alice))
            .await
            .unwrap();
        vault
            .store_in_workspace(personal, "k", "personal-secret", Some(alice))
            .await
            .unwrap();
        assert_eq!(
            vault.retrieve_in_workspace(team, "k").await.unwrap(),
            "team-secret"
        );
        assert_eq!(
            vault.retrieve_in_workspace(personal, "k").await.unwrap(),
            "personal-secret"
        );

        // A third workspace sees nothing, cannot delete, and its write does not
        // touch the others.
        let other = Uuid::now_v7();
        assert!(vault.retrieve_in_workspace(other, "k").await.is_err());
        assert!(vault
            .list_keys_in_workspace(other)
            .await
            .unwrap()
            .is_empty());
        assert!(vault
            .issue_temporary_token_in_workspace(other, "k", 60)
            .await
            .is_err());
        vault.delete_in_workspace(other, "k").await.unwrap();
        assert_eq!(
            vault.retrieve_in_workspace(team, "k").await.unwrap(),
            "team-secret"
        );

        // Rewriting inside the workspace replaces the value, and the encrypted
        // bytes are what the vault wrote (no plaintext at rest).
        vault
            .store_in_workspace(team, "k", "rotated", None)
            .await
            .unwrap();
        assert_eq!(
            vault.retrieve_in_workspace(team, "k").await.unwrap(),
            "rotated"
        );
        let raw: (Vec<u8>,) = sqlx::query_as(
            "SELECT encrypted_value FROM credentials WHERE workspace_id = ?1 AND key = 'k'",
        )
        .bind(team.to_string())
        .fetch_one(&vault.pool)
        .await
        .unwrap();
        assert!(!raw.0.windows(7).any(|w| w == b"rotated"));
        assert!(vault
            .issue_temporary_token_in_workspace(team, "k", 60)
            .await
            .unwrap()
            .contains(':'));
    }
}
