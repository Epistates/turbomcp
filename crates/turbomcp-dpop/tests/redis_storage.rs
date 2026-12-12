#![cfg(feature = "redis-storage")]

use std::time::Duration;
use turbomcp_dpop::{NonceStorage, redis_storage::RedisNonceStorage};

#[tokio::test]
#[ignore = "requires a standalone Redis server at TEST_REDIS_URL"]
async fn redis_claims_and_expiration() {
    let url = std::env::var("TEST_REDIS_URL").unwrap();
    let prefix = uuid::Uuid::new_v4().to_string();
    let store = RedisNonceStorage::with_config(&url, Duration::from_secs(60), prefix.clone())
        .await
        .unwrap();
    let peer = RedisNonceStorage::with_config(&url, Duration::from_secs(60), prefix)
        .await
        .unwrap();
    let (left, right) = tokio::join!(
        store.store_nonce("one", "first", "GET", "/", "a", None),
        peer.store_nonce("one", "first", "GET", "/", "a", None),
    );
    assert_ne!(left.unwrap(), right.unwrap());
    assert!(peer.is_nonce_used("one", "a").await.unwrap());
    assert!(
        !peer
            .store_nonce("two", "first", "GET", "/", "a", None)
            .await
            .unwrap()
    );
    assert!(!store.is_nonce_used("two", "a").await.unwrap());
    assert!(
        !store
            .store_nonce("one", "second", "GET", "/", "a", None)
            .await
            .unwrap()
    );
    assert!(
        peer.store_nonce("two", "second", "GET", "/", "a", None)
            .await
            .unwrap()
    );
    assert!(
        peer.store_nonce("one", "first", "GET", "/", "b", None)
            .await
            .unwrap()
    );
    let stats = store.get_usage_stats().await.unwrap();
    assert_eq!(stats.active_nonces, 3);
    assert!(
        stats
            .additional_metrics
            .contains(&("jti_count".into(), "3".into()))
    );
    let ttl = Some(Duration::from_millis(150));
    assert!(
        store
            .store_nonce("tmp", "tmp", "GET", "/", "a", ttl)
            .await
            .unwrap()
    );
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!peer.is_nonce_used("tmp", "a").await.unwrap());
    assert!(
        peer.store_nonce("tmp", "tmp", "GET", "/", "a", ttl)
            .await
            .unwrap()
    );
    assert!(
        peer.store_nonce("zero", "zero", "GET", "/", "a", Some(Duration::ZERO))
            .await
            .is_err()
    );
}

#[tokio::test]
async fn unsupported_urls_are_rejected_before_connecting() {
    for url in ["https://localhost", "redis-cluster://localhost/2"] {
        assert!(matches!(
            RedisNonceStorage::new(url).await,
            Err(turbomcp_dpop::DpopError::ConfigurationError { .. })
        ));
    }
}
