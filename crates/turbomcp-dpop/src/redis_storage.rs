//! Redis-based storage for DPoP nonce tracking
//!
//! This module provides Redis-backed storage for DPoP nonce
//! tracking and replay protection when the `redis-storage` feature is enabled.

use super::{DpopError, NonceStorage, Result};
use fred::{prelude::*, types::scan::Scanner};
use futures::{StreamExt, TryStreamExt};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tracing::debug;

#[derive(Debug)]
struct Connection {
    client: Client,
    task: tokio::task::AbortHandle,
    clustered: bool,
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn storage_error(error: fred::error::Error) -> DpopError {
    DpopError::StorageError {
        reason: format!("Redis operation failed ({:?})", error.kind()),
    }
}

/// Redis-based nonce storage for DPoP tracking
#[derive(Debug, Clone)]
pub struct RedisNonceStorage {
    /// Redis client for async operations
    connection: Arc<Connection>,

    /// Key prefix for nonce storage
    nonce_prefix: String,

    /// Key prefix for JTI (JWT ID) tracking
    jti_prefix: String,

    /// Default expiration time for nonces (5 minutes as per RFC 9449)
    default_ttl: Duration,
}

/// Stored nonce information with metadata
#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredNonce {
    /// The nonce value
    nonce: String,

    /// JTI (JWT ID) for additional verification
    jti: String,

    /// HTTP method (GET, POST, etc.)
    http_method: String,

    /// HTTP URI being accessed
    http_uri: String,

    /// Timestamp when nonce was first used
    first_used: u64,

    /// Client identifier (derived from DPoP key thumbprint)
    client_id: String,

    /// Number of times this nonce was seen (for replay detection)
    usage_count: u32,
}

impl RedisNonceStorage {
    fn parse_config(connection_string: &str) -> Result<Config> {
        let invalid = || DpopError::ConfigurationError {
            reason: "Expected a Redis URL with a supported scheme and database".into(),
        };
        let url = url::Url::parse(connection_string).map_err(|_| invalid())?;
        let clustered = match url.scheme() {
            "redis" | "rediss" => false,
            "redis-cluster" | "rediss-cluster" => true,
            _ => return Err(invalid()),
        };
        if url.host().is_none()
            || url.fragment().is_some()
            || (clustered && !matches!(url.path(), "" | "/" | "/0"))
        {
            return Err(invalid());
        }
        let config = if clustered {
            Config::from_url_clustered(connection_string)
        } else {
            Config::from_url_centralized(connection_string)
        }
        .map_err(storage_error)?;
        if config.tls.is_some() != matches!(url.scheme(), "rediss" | "rediss-cluster") {
            return Err(invalid());
        }
        Ok(config)
    }

    /// Connect to standalone Redis or Redis Cluster. Use rediss or rediss-cluster for TLS.
    pub async fn new(connection_string: &str) -> Result<Self> {
        let config = Self::parse_config(connection_string)?;
        let clustered = config.server.is_clustered();
        let client = Builder::from_config(config)
            .with_performance_config(|config| {
                config.default_command_timeout = Duration::from_secs(5)
            })
            .with_connection_config(|config| config.max_command_attempts = 3)
            .build()
            .map_err(storage_error)?;
        let task = client.init().await.map_err(storage_error)?.abort_handle();
        let connection = Arc::new(Connection {
            client,
            task,
            clustered,
        });
        connection
            .client
            .ping::<String>(None)
            .await
            .map_err(storage_error)?;
        Ok(Self {
            connection,
            nonce_prefix: "turbomcp:dpop:nonce:".to_string(),
            jti_prefix: "turbomcp:dpop:jti:".to_string(),
            default_ttl: Duration::from_secs(300), // 5 minutes per RFC 9449
        })
    }

    /// Create Redis storage with custom configuration
    pub async fn with_config(
        connection_string: &str,
        nonce_ttl: Duration,
        key_prefix: String,
    ) -> Result<Self> {
        let mut storage = Self::new(connection_string).await?;
        if storage.connection.clustered && key_prefix.contains(['{', '}']) {
            return Err(DpopError::ConfigurationError {
                reason: "Cluster key prefixes cannot contain Redis hash tags".into(),
            });
        }
        storage.default_ttl = nonce_ttl;
        storage.nonce_prefix = format!("{}:dpop:nonce:", key_prefix);
        storage.jti_prefix = format!("{}:dpop:jti:", key_prefix);
        Ok(storage)
    }

    async fn count_keys(&self, prefix: &str) -> Result<u64> {
        let client = &self.connection.client;
        let pattern = format!("{prefix}*");
        let mut pages = if self.connection.clustered {
            client.scan_cluster(pattern, Some(100), None).left_stream()
        } else {
            client.scan(pattern, Some(100), None).right_stream()
        };
        let mut count = 0;
        while let Some(mut page) = pages.try_next().await.map_err(storage_error)? {
            count += page.take_results().unwrap_or_default().len() as u64;
            page.next();
        }
        Ok(count)
    }

    // Cluster EVAL requires both keys in one slot. Digest the client identifier
    // so braces in untrusted input cannot change the slot. Keep standalone keys stable.
    fn key(&self, prefix: &str, value: &str, client_id: &str) -> String {
        if self.connection.clustered {
            let tag = hex::encode(Sha256::digest(client_id.as_bytes()));
            format!("{prefix}{{{tag}}}__{value}")
        } else {
            format!("{prefix}{client_id}__{value}")
        }
    }

    /// Current timestamp as Unix seconds
    fn current_timestamp() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
    }
}

impl NonceStorage for RedisNonceStorage {
    async fn store_nonce(
        &self,
        nonce: &str,
        jti: &str,
        http_method: &str,
        http_uri: &str,
        client_id: &str,
        ttl: Option<Duration>,
    ) -> Result<bool> {
        let ttl = ttl.unwrap_or(self.default_ttl);
        let nonce_key = self.key(&self.nonce_prefix, nonce, client_id);
        let jti_key = self.key(&self.jti_prefix, jti, client_id);

        let stored_nonce = StoredNonce {
            nonce: nonce.to_string(),
            jti: jti.to_string(),
            http_method: http_method.to_string(),
            http_uri: http_uri.to_string(),
            first_used: Self::current_timestamp(),
            client_id: client_id.to_string(),
            usage_count: 1,
        };

        let serialized =
            serde_json::to_string(&stored_nonce).map_err(|e| DpopError::StorageError {
                reason: format!("Failed to serialize nonce data: {}", e),
            })?;

        // Claim both records in one server operation. A duplicate leaves both keys unchanged.
        const CLAIM: &str = r#"
            if redis.call('EXISTS', KEYS[1], KEYS[2]) ~= 0 then return 0 end
            redis.call('PSETEX', KEYS[1], ARGV[1], ARGV[2])
            redis.call('PSETEX', KEYS[2], ARGV[1], ARGV[2])
            return 1
        "#;
        let millis = ttl.as_nanos().div_ceil(1_000_000);
        if millis == 0 || millis > i64::MAX as u128 {
            return Err(DpopError::ConfigurationError {
                reason: "Invalid Redis nonce lifetime".into(),
            });
        }
        let claimed: i64 = self
            .connection
            .client
            .eval(
                CLAIM,
                vec![nonce_key, jti_key],
                vec![millis.to_string(), serialized],
            )
            .await
            .map_err(storage_error)?;
        Ok(claimed == 1)
    }

    async fn is_nonce_used(&self, nonce: &str, client_id: &str) -> Result<bool> {
        self.connection
            .client
            .exists(self.key(&self.nonce_prefix, nonce, client_id))
            .await
            .map_err(storage_error)
    }

    async fn cleanup_expired(&self) -> Result<u64> {
        // Redis automatically handles expiration via TTL
        // This method can be used for additional cleanup logic
        debug!("Redis TTL handles automatic cleanup of expired nonces");
        Ok(0)
    }

    async fn get_usage_stats(&self) -> Result<super::StorageStats> {
        let (nonce_count, jti_count) = tokio::try_join!(
            self.count_keys(&self.nonce_prefix),
            self.count_keys(&self.jti_prefix)
        )?;
        Ok(super::StorageStats {
            total_nonces: nonce_count,
            active_nonces: nonce_count, // In Redis, all stored nonces are active
            expired_nonces: 0,          // Redis handles expiration automatically
            cleanup_runs: 0,
            average_nonce_age: Duration::ZERO, // Would require additional tracking
            storage_size_bytes: nonce_count * 200, // Rough estimate
            additional_metrics: vec![
                ("jti_count".to_string(), jti_count.to_string()),
                ("storage_backend".to_string(), "Redis".to_string()),
            ],
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_selects_topology_and_tls_independently() {
        for (scheme, tls, cluster) in [
            ("redis", false, false),
            ("rediss", true, false),
            ("redis-cluster", false, true),
            ("rediss-cluster", true, true),
        ] {
            let config =
                RedisNonceStorage::parse_config(&format!("{scheme}://localhost:6379")).unwrap();
            assert_eq!(config.tls.is_some(), tls);
            assert_eq!(config.server.is_clustered(), cluster);
        }
    }
}
