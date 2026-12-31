//! The issuer-keyed credential store (spec §Authorization Server Binding).
//!
//! Client identifiers are unique to the authorization server that issued
//! them: persisted credentials MUST be keyed by the AS's `issuer` identifier
//! and MUST NOT be reused when the resource's authorization server changes.
//! Tokens are bound the same way. The trait is async and dyn-compatible so
//! implementations can live in OS keychains, files, or databases; the
//! bundled [`MemoryCredentialStore`] holds them for the process lifetime.
//!
//! Every method can fail. A store backed by a file, a keychain or a database
//! reports a read or write it couldn't do as a [`CredentialStoreError`], and
//! the flow acts on it: nothing stored is `Ok(None)`, which registers or
//! authorizes afresh, while a failed read stops the flow rather than
//! registering a second client or redeeming a refresh token another process
//! may already have rotated.

use std::collections::HashMap;
use std::sync::Arc;

use futures::future::BoxFuture;
use parking_lot::Mutex;

use super::TokenSet;
use super::registration::ClientCredentials;

/// A [`CredentialStore`] couldn't read or write: the file, keychain or
/// database behind it failed. "Nothing stored" is not an error; it is
/// `Ok(None)`.
///
/// It shows as, and has the source of, the error it wraps.
pub struct CredentialStoreError(Box<dyn std::error::Error + Send + Sync>);

impl CredentialStoreError {
    /// Wrap the store's own error (an `io::Error`, a keychain or database
    /// error, or a message).
    #[must_use]
    pub fn new(error: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> Self {
        Self(error.into())
    }

    /// The error this wraps, to downcast to the store's own type.
    #[must_use]
    pub fn into_inner(self) -> Box<dyn std::error::Error + Send + Sync> {
        self.0
    }
}

impl core::fmt::Debug for CredentialStoreError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_tuple("CredentialStoreError")
            .field(&self.0)
            .finish()
    }
}

impl core::fmt::Display for CredentialStoreError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        self.0.fmt(f)
    }
}

impl std::error::Error for CredentialStoreError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.0.source()
    }
}

/// What a [`CredentialStore`] method returns.
pub type StoreResult<T> = Result<T, CredentialStoreError>;

/// Per-issuer persistence for client credentials and token sets.
///
/// Report every failure to read or write as an `Err`. Above all, don't
/// answer a failed read with `Ok(None)`: the flow takes that to mean nothing
/// is stored, and registers a new client (orphaning the stored one at the
/// authorization server) or sends the user to sign in again.
pub trait CredentialStore: Send + Sync {
    /// The credentials previously registered at `issuer`, if any.
    fn load_client<'a>(
        &'a self,
        issuer: &'a str,
    ) -> BoxFuture<'a, StoreResult<Option<ClientCredentials>>>;

    /// Persist `credentials` as registered at `issuer`.
    fn store_client<'a>(
        &'a self,
        issuer: &'a str,
        credentials: &'a ClientCredentials,
    ) -> BoxFuture<'a, StoreResult<()>>;

    /// The token set previously issued by `issuer` for `resource`, if any.
    fn load_tokens<'a>(
        &'a self,
        issuer: &'a str,
        resource: &'a str,
    ) -> BoxFuture<'a, StoreResult<Option<TokenSet>>>;

    /// Persist `tokens` as issued by `issuer` for `resource`. After a
    /// refresh the authorization server may already have retired the refresh
    /// token these replace, so a write that fails must say so: the flow then
    /// hands the caller the tokens with
    /// [`OAuthClientError::TokensNotSaved`](super::OAuthClientError::TokensNotSaved),
    /// to use and save again.
    fn store_tokens<'a>(
        &'a self,
        issuer: &'a str,
        resource: &'a str,
        tokens: &'a TokenSet,
    ) -> BoxFuture<'a, StoreResult<()>>;

    /// Drop everything stored for `issuer` (e.g. after the resource's
    /// authorization server changed).
    fn clear<'a>(&'a self, issuer: &'a str) -> BoxFuture<'a, StoreResult<()>>;

    /// The authorization server refused the refresh token issued by `issuer`
    /// for `resource` (`invalid_grant`): it is dead, and should not be
    /// offered again. The default does nothing; a store that keeps tokens
    /// across runs should forget the set.
    fn refresh_rejected<'a>(
        &'a self,
        issuer: &'a str,
        resource: &'a str,
    ) -> BoxFuture<'a, StoreResult<()>> {
        let _ = (issuer, resource);
        Box::pin(async { Ok(()) })
    }

    /// Held across one refresh of `issuer`'s tokens for `resource`: a store
    /// several processes share (an OS keychain, a file, a database) returns
    /// a cross-process lock here (a file lock, a row lock). Refresh tokens
    /// rotate, so two processes redeeming the same one leave one of them, or
    /// with replay detection both, holding a dead grant. The refresh re-reads
    /// the store once it holds the guard and takes a set another process
    /// already rotated to. The default guards nothing, which is right for a
    /// store one process owns. A lock that can't be taken is an `Err`, and
    /// the refresh doesn't go ahead.
    fn refresh_guard<'a>(
        &'a self,
        issuer: &'a str,
        resource: &'a str,
    ) -> BoxFuture<'a, StoreResult<Box<dyn Send + 'a>>> {
        let _ = (issuer, resource);
        Box::pin(async { Ok(Box::new(()) as Box<dyn Send>) })
    }
}

type RefreshLocks = HashMap<(String, String), Arc<tokio::sync::Mutex<()>>>;

/// In-memory, process-lifetime credential store — the default.
#[derive(Default)]
pub struct MemoryCredentialStore {
    clients: Mutex<HashMap<String, ClientCredentials>>,
    tokens: Mutex<HashMap<(String, String), TokenSet>>,
    refresh_locks: Mutex<RefreshLocks>,
}

impl core::fmt::Debug for MemoryCredentialStore {
    /// Counts only. Every value in here is a credential — client secrets and
    /// access/refresh tokens — and the issuer keys say who the user talks to,
    /// so none of it belongs in a log line.
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("MemoryCredentialStore")
            .field("clients", &self.clients.lock().len())
            .field("tokens", &self.tokens.lock().len())
            .finish()
    }
}

impl CredentialStore for MemoryCredentialStore {
    fn load_client<'a>(
        &'a self,
        issuer: &'a str,
    ) -> BoxFuture<'a, StoreResult<Option<ClientCredentials>>> {
        Box::pin(async move { Ok(self.clients.lock().get(issuer).cloned()) })
    }

    fn store_client<'a>(
        &'a self,
        issuer: &'a str,
        credentials: &'a ClientCredentials,
    ) -> BoxFuture<'a, StoreResult<()>> {
        Box::pin(async move {
            self.clients
                .lock()
                .insert(issuer.to_owned(), credentials.clone());
            Ok(())
        })
    }

    fn load_tokens<'a>(
        &'a self,
        issuer: &'a str,
        resource: &'a str,
    ) -> BoxFuture<'a, StoreResult<Option<TokenSet>>> {
        Box::pin(async move {
            Ok(self
                .tokens
                .lock()
                .get(&(issuer.to_owned(), resource.to_owned()))
                .cloned())
        })
    }

    fn store_tokens<'a>(
        &'a self,
        issuer: &'a str,
        resource: &'a str,
        tokens: &'a TokenSet,
    ) -> BoxFuture<'a, StoreResult<()>> {
        Box::pin(async move {
            self.tokens
                .lock()
                .insert((issuer.to_owned(), resource.to_owned()), tokens.clone());
            Ok(())
        })
    }

    fn clear<'a>(&'a self, issuer: &'a str) -> BoxFuture<'a, StoreResult<()>> {
        Box::pin(async move {
            self.clients.lock().remove(issuer);
            self.tokens.lock().retain(|(iss, _), _| iss != issuer);
            self.refresh_locks
                .lock()
                .retain(|(iss, _), lock| iss != issuer || Arc::strong_count(lock) > 1);
            Ok(())
        })
    }

    fn refresh_rejected<'a>(
        &'a self,
        issuer: &'a str,
        resource: &'a str,
    ) -> BoxFuture<'a, StoreResult<()>> {
        Box::pin(async move {
            self.tokens
                .lock()
                .remove(&(issuer.to_owned(), resource.to_owned()));
            Ok(())
        })
    }

    fn refresh_guard<'a>(
        &'a self,
        issuer: &'a str,
        resource: &'a str,
    ) -> BoxFuture<'a, StoreResult<Box<dyn Send + 'a>>> {
        let lock = {
            let mut locks = self.refresh_locks.lock();
            if locks.len() >= 256 {
                locks.retain(|_, lock| Arc::strong_count(lock) > 1);
            }
            Arc::clone(
                locks
                    .entry((issuer.to_owned(), resource.to_owned()))
                    .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
            )
        };
        Box::pin(async move {
            let guard = lock.lock_owned().await;
            Ok(Box::new(guard) as Box<dyn Send + 'a>)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Everything in this store is a credential. `Debug` reports counts, and a
    /// `#[derive(Debug)]` added here later would print access and refresh
    /// tokens into whatever log touched it.
    #[tokio::test]
    async fn debug_reports_counts_and_never_credentials() {
        let store = MemoryCredentialStore::default();
        store
            .store_tokens(
                "https://issuer.example",
                "https://mcp.example",
                &TokenSet {
                    access_token: "at-super-secret".to_owned().into(),
                    refresh_token: Some("rt-super-secret".to_owned().into()),
                    expires_at_epoch_secs: None,
                    scopes: vec!["mcp:read".into()],
                    dpop_jkt: None,
                },
            )
            .await
            .unwrap();

        let shown = format!("{store:?}");
        assert!(!shown.contains("at-super-secret"), "leaked access: {shown}");
        assert!(
            !shown.contains("rt-super-secret"),
            "leaked refresh: {shown}"
        );
        assert!(shown.contains("tokens: 1"), "reports the count: {shown}");
    }

    #[tokio::test]
    async fn clear_prunes_unused_refresh_locks() {
        let store = MemoryCredentialStore::default();
        let guard = store
            .refresh_guard("https://issuer.example", "https://mcp.example")
            .await
            .unwrap();
        assert_eq!(store.refresh_locks.lock().len(), 1);
        store.clear("https://issuer.example").await.unwrap();
        assert_eq!(
            store.refresh_locks.lock().len(),
            1,
            "active guard retains its lock entry"
        );
        drop(guard);
        store.clear("https://issuer.example").await.unwrap();
        assert_eq!(store.refresh_locks.lock().len(), 0);
    }
}
