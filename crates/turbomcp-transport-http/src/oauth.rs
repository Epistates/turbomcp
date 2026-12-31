//! Coordinated OAuth authorization and token refresh for
//! [`HttpClientTransport`](crate::HttpClientTransport), driven by the
//! server's challenges.
//!
//! Share one [`OAuthSession`] as the transport's bearer source. Consent is
//! application-owned; concurrent challenges and refreshes are serialized.
use std::{sync::Arc, time::Duration};
use turbomcp_auth::client::{
    BearerChallenge, CallbackParams, ClientCredentials, Discovered, DpopChallenge, DpopNonceStore,
    DpopSigner, EnterpriseAuthorization, IdentityAssertion, MachineAuthorization, OAuthClient,
    OAuthClientError, TokenSet, WorkloadAssertionSource, WorkloadIdentityAuthorization,
    dpop::sign_dpop_proof, parse_bearer_challenge, parse_dpop_challenge,
};
use zeroize::Zeroizing;

/// Parse both `Bearer` and `DPoP` challenges from a `WWW-Authenticate` header,
/// merging any missing fields from `DPoP` into `Bearer` (or projecting a
/// `DPoP`-only challenge into [`BearerChallenge`]) so discovery and
/// scope-selection logic handle mixed and `DPoP`-only challenges uniformly.
fn parse_effective_challenge(
    header: Option<&str>,
) -> (Option<BearerChallenge>, Option<DpopChallenge>) {
    let bearer = header.and_then(parse_bearer_challenge);
    let dpop = header.and_then(parse_dpop_challenge);
    let effective = match (bearer, dpop.as_ref()) {
        (Some(mut b), Some(d)) => {
            if b.resource_metadata.is_none() {
                b.resource_metadata.clone_from(&d.resource_metadata);
            }
            if b.scope.is_none() {
                b.scope.clone_from(&d.scope);
            }
            if b.error.is_none() {
                b.error.clone_from(&d.error);
            }
            if b.error_description.is_none() {
                b.error_description.clone_from(&d.error_description);
            }
            Some(b)
        }
        (Some(b), None) => Some(b),
        (None, Some(d)) => Some(d.as_bearer_challenge()),
        (None, None) => None,
    };
    (effective, dpop)
}

/// Build an outbound [`RequestAuthorization`](crate::RequestAuthorization) for
/// `token`, signing a fresh RFC 9449 proof when `signer` is present. Never
/// falls back to `Bearer` if DPoP proof signing fails.
async fn build_request_auth(
    token: Zeroizing<String>,
    signer: Option<&dyn DpopSigner>,
    rs_nonces: &DpopNonceStore,
    method: &str,
    url: &str,
) -> Option<crate::RequestAuthorization> {
    let Some(signer) = signer else {
        return Some(crate::RequestAuthorization::bearer(token));
    };
    let nonce = rs_nonces.get(url);
    match sign_dpop_proof(signer, method, url, Some(token.as_str()), nonce.as_deref()).await {
        Ok(proof) => Some(crate::RequestAuthorization::dpop(token, proof)),
        Err(error) => {
            tracing::warn!(%error, "failed to sign DPoP proof; refusing Bearer fallback");
            None
        }
    }
}

/// Opens the authorization URL and returns the validated application's callback.
/// The SDK subsequently checks OAuth state, issuer, and PKCE itself.
#[async_trait::async_trait]
pub trait AuthorizationHandler: Send + Sync + 'static {
    /// Obtain user consent. Never follow an arbitrary callback URL server-side.
    async fn authorize(&self, url: &str) -> Result<CallbackParams, String>;
}

struct Authorized {
    discovered: Discovered,
    credentials: ClientCredentials,
    tokens: TokenSet,
    /// DPoP proof signer bound to `tokens`, when `tokens.is_dpop()`.
    dpop_signer: Option<Arc<dyn DpopSigner>>,
    /// The `resource_metadata` URL from the challenge that established this
    /// grant, if any. When a subsequent `401` names a different URL, we
    /// re-discover before attempting refresh.
    resource_metadata: Option<String>,
    /// The access token obtained from the most recent `401`-driven refresh. If
    /// the resource server immediately rejects that freshly refreshed token
    /// with `401`, re-discover instead of looping refreshes against a retired
    /// authorization server.
    last_refreshed_access_token: Option<Zeroizing<String>>,
    /// The authorization server said the refresh token is dead
    /// (`invalid_grant`): only a new authorization replaces this token set.
    refresh_dead: bool,
    /// The credential store couldn't save the client or this token set: it
    /// is saved again before the token is next presented.
    unsaved: bool,
}

impl Authorized {
    fn new(
        discovered: Discovered,
        credentials: ClientCredentials,
        tokens: TokenSet,
        dpop_signer: Option<Arc<dyn DpopSigner>>,
        resource_metadata: Option<String>,
    ) -> Self {
        Self {
            discovered,
            credentials,
            tokens,
            dpop_signer,
            resource_metadata,
            last_refreshed_access_token: None,
            refresh_dead: false,
            unsaved: false,
        }
    }
}

/// Outcome of an unlocked token-refresh network call.
enum RefreshOutcome {
    Refreshed { tokens: TokenSet, unsaved: bool },
    Dead,
}

/// `result`'s value, or the one the error carries when the authorization
/// server issued it and only saving it failed: it is good to use, and
/// `unsaved` is set so it is saved again later.
fn unless_unsaved<T>(
    result: Result<T, OAuthClientError>,
    carried: impl FnOnce(OAuthClientError) -> Result<T, OAuthClientError>,
    unsaved: &mut bool,
) -> Result<T, String> {
    match result {
        Ok(value) => Ok(value),
        Err(e) => match carried(e) {
            Ok(value) => {
                *unsaved = true;
                Ok(value)
            }
            Err(e) => Err(e.to_string()),
        },
    }
}

fn carried_tokens(e: OAuthClientError) -> Result<TokenSet, OAuthClientError> {
    match e {
        OAuthClientError::TokensNotSaved { tokens, error } => {
            tracing::warn!(%error, "the credential store could not save new tokens; will retry");
            Ok(*tokens)
        }
        e => Err(e),
    }
}

fn carried_client(e: OAuthClientError) -> Result<ClientCredentials, OAuthClientError> {
    match e {
        OAuthClientError::ClientNotSaved { credentials, error } => {
            tracing::warn!(
                %error,
                "the credential store could not save the registered client; will retry"
            );
            Ok(*credentials)
        }
        e => Err(e),
    }
}

/// How many times one scope set may send the user to authorize within
/// [`PROMPT_WINDOW`]: "Clients SHOULD implement retry limits and SHOULD track
/// scope upgrade attempts to avoid repeated failures".
const MAX_PROMPTS: u32 = 3;

/// The window [`MAX_PROMPTS`] counts within.
const PROMPT_WINDOW: Duration = Duration::from_secs(10 * 60);

/// One resource's OAuth lifecycle. Attach with `HttpClientTransport::with_bearer_source`.
/// Token values and application callbacks are deliberately absent from Debug.
pub struct OAuthSession {
    engine: OAuthClient,
    handler: Arc<dyn AuthorizationHandler>,
    state: tokio::sync::Mutex<Option<Authorized>>,
    /// Serializes proactive refreshes in [`BearerSource::bearer`] without
    /// holding `state` across the refresh HTTP call, so concurrent callers
    /// can still read a not-yet-expired token while refresh is in flight.
    refreshing: tokio::sync::Mutex<()>,
    /// Held across an interactive authorization, so concurrent challenges
    /// send the user to the browser once; `state` is not, so requests keep
    /// their bearer while the user decides.
    interactive: tokio::sync::Mutex<()>,
    /// The longest an interactive authorization may take.
    authorization_timeout: Duration,
    /// Prompts per scope set: how many, and since when.
    prompts: parking_lot::Mutex<std::collections::HashMap<Vec<String>, (u32, std::time::Instant)>>,
    /// Resource-server `DPoP-Nonce` values cached by origin (RFC 9449 §9).
    rs_nonces: DpopNonceStore,
}

impl OAuthSession {
    /// Build a coordinator using the engine's network policy and credential store.
    #[must_use]
    pub fn new(engine: OAuthClient, handler: Arc<dyn AuthorizationHandler>) -> Self {
        Self {
            engine,
            handler,
            state: tokio::sync::Mutex::new(None),
            refreshing: tokio::sync::Mutex::new(()),
            interactive: tokio::sync::Mutex::new(()),
            authorization_timeout: Duration::from_secs(5 * 60),
            prompts: parking_lot::Mutex::default(),
            rs_nonces: DpopNonceStore::new(),
        }
    }

    /// Resolve and thumbprint-verify the active DPoP signer for `tokens`.
    fn resolve_dpop_signer(
        &self,
        discovered: &Discovered,
        tokens: &TokenSet,
    ) -> Result<Option<Arc<dyn DpopSigner>>, String> {
        if !tokens.is_dpop() {
            return Ok(None);
        }
        let signer = self
            .engine
            .dpop_signer_for(discovered)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "DPoP token has no compatible DPoP signer".to_owned())?;
        if Some(signer.thumbprint().as_str()) != tokens.dpop_jkt.as_deref() {
            return Err(
                "stored DPoP token thumbprint does not match active DPoP signer".to_owned(),
            );
        }
        Ok(Some(signer))
    }

    /// The longest the application's [`AuthorizationHandler`] may take to
    /// return the user's callback (default 5 minutes). Past it the request
    /// that needed authorization fails, rather than waiting on a browser tab
    /// the user closed.
    #[must_use]
    pub fn with_authorization_timeout(mut self, timeout: Duration) -> Self {
        self.authorization_timeout = timeout;
        self
    }

    /// Eagerly hydrate this session from the configured durable
    /// `CredentialStore` using well-known RFC 9728 discovery — without probing
    /// the MCP endpoint itself.
    ///
    /// Returns `Ok(true)` if live (or freshly refreshed) tokens were loaded
    /// into the session, or `Ok(false)` if no usable stored tokens exist yet
    /// (in which case the first `401` challenge will trigger interactive
    /// authorization as usual).
    ///
    /// # Errors
    /// Discovery, credential store, or transient refresh failures.
    pub async fn restore(&self) -> Result<bool, String> {
        let _prompting = self.interactive.lock().await;
        if self.state.lock().await.is_some() {
            return Ok(true);
        }
        let discovered = self
            .engine
            .discover(None)
            .await
            .map_err(|e| e.to_string())?;
        let Some(tokens) = self
            .engine
            .stored_tokens(&discovered)
            .await
            .map_err(|e| e.to_string())?
        else {
            return Ok(false);
        };
        let mut unsaved = false;
        let credentials = unless_unsaved(
            self.engine.credentials(&discovered).await,
            carried_client,
            &mut unsaved,
        )?;
        let mut restored = Authorized::new(discovered, credentials, tokens, None, None);
        restored.unsaved = unsaved;
        let needs_refresh = restored.tokens.expires_within(EXPIRY_SKEW)
            || match self.resolve_dpop_signer(&restored.discovered, &restored.tokens) {
                Ok(signer) => {
                    restored.dpop_signer = signer;
                    false
                }
                Err(_) => true,
            };
        if needs_refresh {
            if restored.tokens.refresh_token.is_none() {
                return Ok(false);
            }
            match self
                .perform_refresh(
                    &restored.discovered,
                    &restored.credentials,
                    &restored.tokens,
                )
                .await?
            {
                RefreshOutcome::Refreshed { tokens, unsaved } => {
                    let Ok(signer) = self.resolve_dpop_signer(&restored.discovered, &tokens) else {
                        return Ok(false);
                    };
                    restored.tokens = tokens;
                    restored.dpop_signer = signer;
                    restored.unsaved |= unsaved;
                }
                RefreshOutcome::Dead => return Ok(false),
            }
        }
        *self.state.lock().await = Some(restored);
        Ok(true)
    }

    /// Execute a refresh network call without holding `self.state`.
    async fn perform_refresh(
        &self,
        discovered: &Discovered,
        credentials: &ClientCredentials,
        tokens: &TokenSet,
    ) -> Result<RefreshOutcome, String> {
        match self.engine.refresh(discovered, credentials, tokens).await {
            Ok(tokens) => Ok(RefreshOutcome::Refreshed {
                tokens,
                unsaved: false,
            }),
            // The old refresh token is retired: these are the live ones.
            Err(OAuthClientError::TokensNotSaved { tokens, error }) => {
                tracing::warn!(%error, "the credential store could not save refreshed tokens; will retry");
                Ok(RefreshOutcome::Refreshed {
                    tokens: *tokens,
                    unsaved: true,
                })
            }
            // A definitive answer: only the user can replace this grant.
            Err(e) if e.is_invalid_grant() || e.is_invalid_client() => Ok(RefreshOutcome::Dead),
            // The network, the server's own error: the refresh token is
            // still good, so it is kept for the next try.
            Err(e) => Err(e.to_string()),
        }
    }

    /// How many distinct scope-set buckets `prompts` tracks within [`PROMPT_WINDOW`].
    const MAX_PROMPT_BUCKETS: usize = 256;

    /// Count a prompt for `scopes`, refusing past [`MAX_PROMPTS`].
    fn count_prompt(&self, scopes: &[String]) -> Result<(), String> {
        let mut key = scopes.to_vec();
        key.sort();
        let mut prompts = self.prompts.lock();
        let now = std::time::Instant::now();
        // A count from before the window has nothing left to limit; dropping
        // it keeps a server naming new scope sets from growing the map.
        prompts.retain(|_, (_, since)| now.duration_since(*since) <= PROMPT_WINDOW);
        if !prompts.contains_key(&key) && prompts.len() >= Self::MAX_PROMPT_BUCKETS {
            return Err(format!(
                "too many distinct authorization prompts within {:?}",
                PROMPT_WINDOW
            ));
        }
        let (count, _) = prompts.entry(key).or_insert((0, now));
        if *count >= MAX_PROMPTS {
            return Err(format!(
                "authorization for [{}] already failed {MAX_PROMPTS} times; not asking again yet",
                scopes.join(" ")
            ));
        }
        *count += 1;
        Ok(())
    }

    /// Save what the credential store couldn't before, without holding
    /// `self.state` across store I/O.
    async fn save_unsaved_snapshot(
        &self,
        discovered: &Discovered,
        credentials: &ClientCredentials,
        tokens: &TokenSet,
    ) {
        let saved = async {
            self.engine.save_client(discovered, credentials).await?;
            self.engine.save_tokens(discovered, tokens).await
        };
        match saved.await {
            Ok(()) => {
                let mut state = self.state.lock().await;
                if let Some(current) = state.as_mut()
                    && current.tokens.access_token.as_str() == tokens.access_token.as_str()
                {
                    current.unsaved = false;
                }
            }
            Err(error) => {
                tracing::warn!(%error, "the credential store still can't save; will retry")
            }
        }
    }
}

impl std::fmt::Debug for OAuthSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OAuthSession")
            .field("resource", &self.engine.resource())
            .finish_non_exhaustive()
    }
}

impl OAuthSession {
    /// Return the current live access token together with its bound DPoP signer
    /// (if sender-constrained), running at most one proactive refresh.
    async fn resolve_live_credential(
        &self,
    ) -> Option<(Zeroizing<String>, Option<Arc<dyn DpopSigner>>)> {
        // Fast snapshot under a short lock — never hold `self.state` across
        // refresh or credential-store network I/O.
        let (access_token, dpop_signer, can_refresh, unsaved, snapshot) = {
            let state = self.state.lock().await;
            let current = state.as_ref()?;
            let expiring = current.tokens.expires_within(EXPIRY_SKEW);
            if !expiring && !current.unsaved {
                return Some((
                    current.tokens.access_token.clone(),
                    current.dpop_signer.clone(),
                ));
            }
            if expiring && current.refresh_dead {
                return None;
            }
            let can_refresh =
                expiring && !current.refresh_dead && current.tokens.refresh_token.is_some();
            (
                current.tokens.access_token.clone(),
                current.dpop_signer.clone(),
                can_refresh,
                current.unsaved,
                (
                    current.discovered.clone(),
                    current.credentials.clone(),
                    current.tokens.clone(),
                ),
            )
        };

        let mut token_to_return = access_token;
        let mut signer_to_return = dpop_signer;
        let mut save_after = unsaved.then_some(snapshot);

        if can_refresh {
            // Coordinate expiring callers through `self.refreshing` so only one
            // refresh runs and every waiter observes its outcome (`self.state`
            // stays unlocked during network I/O).
            let _guard = self.refreshing.lock().await;
            {
                // Re-read state in case another task finished refreshing while
                // we waited for `self.refreshing`.
                let recheck = {
                    let state = self.state.lock().await;
                    let current = state.as_ref()?;
                    if !current.tokens.expires_within(EXPIRY_SKEW) {
                        return Some((
                            current.tokens.access_token.clone(),
                            current.dpop_signer.clone(),
                        ));
                    }
                    if current.refresh_dead {
                        return None;
                    }
                    if current.tokens.refresh_token.is_none() {
                        None
                    } else {
                        Some((
                            current.discovered.clone(),
                            current.credentials.clone(),
                            current.tokens.clone(),
                        ))
                    }
                };
                if let Some((discovered, credentials, tokens)) = recheck {
                    match self
                        .perform_refresh(&discovered, &credentials, &tokens)
                        .await
                    {
                        Ok(RefreshOutcome::Refreshed {
                            tokens: new_tokens,
                            unsaved: new_unsaved,
                        }) => {
                            let new_signer = match self
                                .resolve_dpop_signer(&discovered, &new_tokens)
                            {
                                Ok(s) => s,
                                Err(error) => {
                                    tracing::warn!(%error, "refreshed DPoP token signer mismatch");
                                    return None;
                                }
                            };
                            token_to_return = new_tokens.access_token.clone();
                            signer_to_return = new_signer.clone();
                            let mut state = self.state.lock().await;
                            if let Some(current) = state.as_mut()
                                && current.discovered.server.issuer == discovered.server.issuer
                                && current.tokens.access_token.as_str()
                                    == tokens.access_token.as_str()
                            {
                                current.tokens = new_tokens.clone();
                                current.dpop_signer = new_signer;
                                current.last_refreshed_access_token = None;
                                if new_unsaved {
                                    current.unsaved = true;
                                }
                                save_after = current.unsaved.then(|| {
                                    (
                                        current.discovered.clone(),
                                        current.credentials.clone(),
                                        current.tokens.clone(),
                                    )
                                });
                            }
                        }
                        Ok(RefreshOutcome::Dead) => {
                            let mut state = self.state.lock().await;
                            if let Some(current) = state.as_mut()
                                && current.tokens.access_token.as_str()
                                    == tokens.access_token.as_str()
                            {
                                current.refresh_dead = true;
                            }
                            return None;
                        }
                        Err(error) => {
                            tracing::warn!(%error, "token refresh failed; will retry");
                            // Still return `token_to_return` so a `401` challenge
                            // can re-authorize if the refresh server stays down.
                        }
                    }
                }
            }
        }

        if let Some((discovered, credentials, tokens)) = save_after {
            self.save_unsaved_snapshot(&discovered, &credentials, &tokens)
                .await;
        }
        Some((token_to_return, signer_to_return))
    }
}

#[async_trait::async_trait]
impl crate::BearerSource for OAuthSession {
    async fn bearer(&self) -> Option<zeroize::Zeroizing<String>> {
        self.resolve_live_credential().await.map(|(token, _)| token)
    }

    async fn authorize_request(
        &self,
        method: &str,
        url: &str,
    ) -> Option<crate::RequestAuthorization> {
        let (token, signer) = self.resolve_live_credential().await?;
        build_request_auth(token, signer.as_deref(), &self.rs_nonces, method, url).await
    }

    async fn on_dpop_nonce(&self, url: &str, nonce: &str) {
        let _ = self.rs_nonces.set(url, nonce);
    }

    async fn on_challenge(
        &self,
        status: u16,
        header: Option<&str>,
        rejected: Option<&str>,
    ) -> Result<bool, String> {
        self.on_http_challenge(status, header, None, self.engine.resource(), rejected)
            .await
    }

    async fn on_http_challenge(
        &self,
        status: u16,
        header: Option<&str>,
        dpop_nonce: Option<&str>,
        url: &str,
        rejected: Option<&str>,
    ) -> Result<bool, String> {
        if !matches!(status, 401 | 403) {
            return Ok(false);
        }
        let nonce_valid = dpop_nonce.is_some_and(|nonce| self.rs_nonces.set(url, nonce));
        let (challenge, dpop_challenge) = parse_effective_challenge(header);
        // RFC 9449 §9: retry immediately with the new nonce without acquiring
        // `self.interactive` or running discovery/refresh.
        if status == 401
            && dpop_challenge
                .as_ref()
                .is_some_and(DpopChallenge::is_use_dpop_nonce)
            && self
                .state
                .lock()
                .await
                .as_ref()
                .is_some_and(|a| a.tokens.is_dpop() && a.dpop_signer.is_some())
        {
            if !nonce_valid {
                return Err(
                    "resource server requested use_dpop_nonce without a valid DPoP-Nonce header"
                        .into(),
                );
            }
            return Ok(true);
        }
        let step_up = challenge
            .as_ref()
            .is_some_and(BearerChallenge::is_insufficient_scope);
        if status == 403 && !step_up {
            return Ok(false);
        }
        let covered = |tokens: &TokenSet| {
            challenge
                .as_ref()
                .is_none_or(|c| c.scopes().iter().all(|s| tokens.scopes.contains(s)))
        };
        let challenge_metadata = challenge.as_ref().and_then(|c| c.resource_metadata.clone());

        // Serialize discovery, registration, stored-token refresh, and
        // interactive authorization across concurrent challenges so a 401/403
        // burst does not stampede DCR or redeem a rotating refresh token twice.
        let _prompting = self.interactive.lock().await;

        // Snapshot current state without holding `self.state` across network I/O.
        let snapshot = {
            let state = self.state.lock().await;
            if let Some(current) = state.as_ref() {
                // Another request replaced the token while this one was in
                // flight or waiting on `interactive`.
                if Some(current.tokens.access_token.as_str()) != rejected
                    && !current.tokens.expires_within(EXPIRY_SKEW)
                    && covered(&current.tokens)
                {
                    return Ok(true);
                }
                Some((
                    current.discovered.clone(),
                    current.credentials.clone(),
                    current.tokens.clone(),
                    current.resource_metadata.clone(),
                    current.last_refreshed_access_token.clone(),
                    current.refresh_dead,
                ))
            } else {
                None
            }
        };

        let mut already_discovered: Option<Discovered> = None;
        if !step_up
            && let Some((
                cur_discovered,
                cur_credentials,
                cur_tokens,
                cur_rm,
                last_refreshed,
                refresh_dead,
            )) = snapshot
        {
            let just_refreshed_rejected =
                rejected.is_some() && last_refreshed.as_deref().map(String::as_str) == rejected;
            let metadata_changed = challenge_metadata
                .as_deref()
                .is_some_and(|m| cur_rm.as_deref() != Some(m));

            if !just_refreshed_rejected
                && !metadata_changed
                && !refresh_dead
                && cur_tokens.refresh_token.is_some()
            {
                // First `401` with unchanged metadata: try one refresh against
                // the current AS, remembering the minted access token so a
                // second consecutive `401` triggers re-discovery instead of
                // looping against a retired AS.
                match self
                    .perform_refresh(&cur_discovered, &cur_credentials, &cur_tokens)
                    .await?
                {
                    RefreshOutcome::Refreshed { tokens, unsaved } => {
                        let dpop_signer = self.resolve_dpop_signer(&cur_discovered, &tokens)?;
                        let minted = tokens.access_token.clone();
                        let mut state = self.state.lock().await;
                        if let Some(current) = state.as_mut() {
                            current.tokens = tokens;
                            current.dpop_signer = dpop_signer;
                            current.last_refreshed_access_token = Some(minted);
                            if unsaved {
                                current.unsaved = true;
                            }
                        }
                        return Ok(true);
                    }
                    RefreshOutcome::Dead => {
                        let mut state = self.state.lock().await;
                        if let Some(current) = state.as_mut() {
                            current.refresh_dead = true;
                        }
                    }
                }
            } else {
                // Either our freshly refreshed token was immediately rejected
                // with `401`, or `challenge.resource_metadata` changed, or we
                // have no live refresh token: run discovery FIRST to detect an
                // AS migration before touching any refresh token.
                let discovered = self
                    .engine
                    .discover(challenge.as_ref())
                    .await
                    .map_err(|e| e.to_string())?;
                let same_as = discovered.server.issuer == cur_discovered.server.issuer;
                if same_as
                    && !just_refreshed_rejected
                    && !refresh_dead
                    && cur_tokens.refresh_token.is_some()
                {
                    match self
                        .perform_refresh(&discovered, &cur_credentials, &cur_tokens)
                        .await?
                    {
                        RefreshOutcome::Refreshed { tokens, unsaved } => {
                            let dpop_signer = self.resolve_dpop_signer(&discovered, &tokens)?;
                            let minted = tokens.access_token.clone();
                            let mut state = self.state.lock().await;
                            if let Some(current) = state.as_mut() {
                                current.discovered = discovered;
                                current.resource_metadata = challenge_metadata;
                                current.tokens = tokens;
                                current.dpop_signer = dpop_signer;
                                current.last_refreshed_access_token = Some(minted);
                                if unsaved {
                                    current.unsaved = true;
                                }
                            }
                            return Ok(true);
                        }
                        RefreshOutcome::Dead => {
                            let mut state = self.state.lock().await;
                            if let Some(current) = state.as_mut() {
                                current.refresh_dead = true;
                            }
                        }
                    }
                } else if !same_as {
                    // AS migrated: discard old-AS tokens immediately so we
                    // never present them to the migrated resource server.
                    *self.state.lock().await = None;
                }
                already_discovered = Some(discovered);
            }
        }

        let discovered = match already_discovered {
            Some(d) => d,
            None => self
                .engine
                .discover(challenge.as_ref())
                .await
                .map_err(|e| e.to_string())?,
        };
        let mut unsaved = false;
        let credentials = unless_unsaved(
            self.engine.credentials(&discovered).await,
            carried_client,
            &mut unsaved,
        )?;
        let selected = OAuthClient::with_offline_access(
            OAuthClient::select_scopes(challenge.as_ref(), &discovered),
            &discovered,
        );
        let previous = {
            let state = self.state.lock().await;
            state
                .as_ref()
                .filter(|s| s.discovered.server.issuer == discovered.server.issuer)
                .map(|s| s.tokens.scopes.clone())
        };
        // What this operation asked for, before the union with what was
        // already granted: the unit prompts are counted in.
        let asked = selected.clone();
        let scopes = match &previous {
            Some(previous) => OAuthClient::step_up_scopes(previous, &selected),
            None => selected,
        };

        // A durable store may hold a token set from an earlier run: live, it
        // is used; expired with a refresh token, it is refreshed. Either beats
        // sending the user to the browser.
        if previous.is_none()
            && let Some(tokens) = self
                .engine
                .stored_tokens(&discovered)
                .await
                .map_err(|e| e.to_string())?
            && scopes.iter().all(|scope| tokens.scopes.contains(scope))
            && Some(tokens.access_token.as_str()) != rejected
        {
            let mut restored = Authorized::new(
                discovered.clone(),
                credentials.clone(),
                tokens,
                None,
                challenge_metadata.clone(),
            );
            restored.unsaved = unsaved;
            let signer_match = self.resolve_dpop_signer(&restored.discovered, &restored.tokens);
            let usable = if !restored.tokens.expires_within(EXPIRY_SKEW)
                && let Ok(signer) = signer_match
            {
                restored.dpop_signer = signer;
                true
            } else if restored.tokens.refresh_token.is_some() {
                match self
                    .perform_refresh(
                        &restored.discovered,
                        &restored.credentials,
                        &restored.tokens,
                    )
                    .await
                {
                    Ok(RefreshOutcome::Refreshed { tokens, unsaved }) => {
                        if let Ok(signer) = self.resolve_dpop_signer(&restored.discovered, &tokens)
                        {
                            restored.tokens = tokens;
                            restored.dpop_signer = signer;
                            restored.unsaved |= unsaved;
                            true
                        } else {
                            false
                        }
                    }
                    _ => false,
                }
            } else {
                false
            };
            if usable {
                *self.state.lock().await = Some(restored);
                return Ok(true);
            }
        }

        self.count_prompt(&asked)?;
        let pending = self
            .engine
            .begin(&discovered, &credentials, &scopes)
            .map_err(|e| e.to_string())?;
        let callback = tokio::time::timeout(
            self.authorization_timeout,
            self.handler.authorize(&pending.authorize_url),
        )
        .await
        .map_err(|_| {
            format!(
                "authorization was not completed within {:?}",
                self.authorization_timeout
            )
        })??;
        let tokens = unless_unsaved(
            self.engine
                .complete(&discovered, &credentials, pending, &callback)
                .await,
            carried_tokens,
            &mut unsaved,
        )?;
        let dpop_signer = self.resolve_dpop_signer(&discovered, &tokens)?;
        let mut authorized = Authorized::new(
            discovered,
            credentials,
            tokens,
            dpop_signer,
            challenge_metadata,
        );
        authorized.unsaved = unsaved;
        *self.state.lock().await = Some(authorized);
        Ok(true)
    }
}

/// How close to expiry a token is replaced rather than presented.
const EXPIRY_SKEW: Duration = Duration::from_secs(30);

type GrantedToken = (TokenSet, Option<Arc<dyn DpopSigner>>, Option<[u8; 32]>);

/// A grant that can be repeated with no user in the loop.
#[async_trait::async_trait]
trait Grant: Send + Sync + 'static {
    /// The canonical resource URL this grant authorizes for.
    fn resource(&self) -> &str;

    /// A fresh token set (together with its bound DPoP signer when
    /// sender-constrained and the basis fingerprint of the exact credential
    /// that produced it), for `challenge` (and HTTP `status` when driven by a
    /// challenge) given the `previous` set (whose scopes a step-up widens).
    async fn grant(
        &self,
        challenge: Option<&BearerChallenge>,
        status: Option<u16>,
        previous: Option<&TokenSet>,
    ) -> Result<GrantedToken, String>;

    /// A fingerprint of what the grant is made from (the user token it
    /// exchanges, the assertion it presents), when it is made from something
    /// that can change.
    async fn basis(&self) -> Option<[u8; 32]> {
        None
    }
}

/// Cryptographic in-process fingerprint (SHA-256) of a credential, to detect
/// credential changes without collision risk. Never stored or sent anywhere.
fn fingerprint(secret: &str) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    Sha256::digest(secret.as_bytes()).into()
}

/// A bearer source over a repeatable [`Grant`]: an expiring token is
/// replaced outright rather than refreshed, a `401` re-grants, and a
/// `403 insufficient_scope` re-grants with the scopes the server named.
///
/// A grant that fails is not tried again until a backoff has passed (one
/// second, doubling to a minute), unless what it is made from changes:
/// during an authorization server outage, every request otherwise waited,
/// one at a time, for a full failing exchange.
struct Regranting<G> {
    grant: G,
    state: tokio::sync::Mutex<Granted>,
    rs_nonces: DpopNonceStore,
}

/// What [`Regranting`] holds between requests.
#[derive(Default)]
struct Granted {
    /// The token set, its bound DPoP signer (if any), and the
    /// [basis](Grant::basis) it was granted from.
    tokens: Option<GrantedToken>,
    /// The last grant's failure, while it stands.
    failed: Option<Failed>,
}

/// A failed grant: no new one before `until`, unless the basis changes.
struct Failed {
    basis: Option<[u8; 32]>,
    until: tokio::time::Instant,
    backoff: Duration,
    error: String,
}

/// The first wait after a failed grant, and the longest.
const GRANT_BACKOFF: (Duration, Duration) = (Duration::from_secs(1), Duration::from_secs(60));

impl Granted {
    /// The failure a grant from `basis` would repeat now, if one stands.
    fn backing_off(&self, basis: Option<[u8; 32]>) -> Option<&str> {
        self.failed
            .as_ref()
            .filter(|f| f.basis == basis && tokio::time::Instant::now() < f.until)
            .map(|f| f.error.as_str())
    }

    /// Record a grant's outcome.
    fn record(
        &mut self,
        basis: Option<[u8; 32]>,
        outcome: Result<GrantedToken, String>,
    ) -> Result<(), String> {
        match outcome {
            Ok(granted) => {
                self.tokens = Some(granted);
                self.failed = None;
                Ok(())
            }
            Err(error) => {
                let backoff = self
                    .failed
                    .as_ref()
                    .filter(|f| f.basis == basis)
                    .map_or(GRANT_BACKOFF.0, |f| (f.backoff * 2).min(GRANT_BACKOFF.1));
                self.failed = Some(Failed {
                    basis,
                    until: tokio::time::Instant::now() + backoff,
                    backoff,
                    error: error.clone(),
                });
                Err(error)
            }
        }
    }
}

impl<G: Grant> Regranting<G> {
    fn new(grant: G) -> Self {
        Self {
            grant,
            state: tokio::sync::Mutex::new(Granted::default()),
            rs_nonces: DpopNonceStore::new(),
        }
    }

    async fn resolve_live_credential(
        &self,
    ) -> Option<(Zeroizing<String>, Option<Arc<dyn DpopSigner>>)> {
        let mut state = self.state.lock().await;
        let basis = self.grant.basis().await;
        let live = state
            .tokens
            .as_ref()
            .is_some_and(|(t, _, from)| !t.expires_within(EXPIRY_SKEW) && *from == basis);
        if !live {
            if state.backing_off(basis).is_some() {
                state.tokens = None;
                return None;
            }
            let previous = state.tokens.as_ref().map(|(t, _, _)| t);
            let outcome = self.grant.grant(None, None, previous).await;
            if let Err(e) = state.record(basis, outcome) {
                tracing::warn!(error = %e, "could not obtain an access token");
                state.tokens = None;
            }
        }
        state
            .tokens
            .as_ref()
            .map(|(t, signer, _)| (t.access_token.clone(), signer.clone()))
    }

    async fn bearer(&self) -> Option<Zeroizing<String>> {
        self.resolve_live_credential().await.map(|(token, _)| token)
    }

    async fn authorize_request(
        &self,
        method: &str,
        url: &str,
    ) -> Option<crate::RequestAuthorization> {
        let (token, signer) = self.resolve_live_credential().await?;
        build_request_auth(token, signer.as_deref(), &self.rs_nonces, method, url).await
    }

    async fn on_dpop_nonce(&self, url: &str, nonce: &str) {
        let _ = self.rs_nonces.set(url, nonce);
    }

    async fn on_challenge(
        &self,
        status: u16,
        header: Option<&str>,
        rejected: Option<&str>,
    ) -> Result<bool, String> {
        self.on_http_challenge(status, header, None, self.grant.resource(), rejected)
            .await
    }

    async fn on_http_challenge(
        &self,
        status: u16,
        header: Option<&str>,
        dpop_nonce: Option<&str>,
        url: &str,
        rejected: Option<&str>,
    ) -> Result<bool, String> {
        if !matches!(status, 401 | 403) {
            return Ok(false);
        }
        let nonce_valid = dpop_nonce.is_some_and(|nonce| self.rs_nonces.set(url, nonce));
        let (challenge, dpop_challenge) = parse_effective_challenge(header);
        if status == 401
            && dpop_challenge
                .as_ref()
                .is_some_and(DpopChallenge::is_use_dpop_nonce)
            && self
                .state
                .lock()
                .await
                .tokens
                .as_ref()
                .is_some_and(|(t, s, _)| t.is_dpop() && s.is_some())
        {
            if !nonce_valid {
                return Err(
                    "resource server requested use_dpop_nonce without a valid DPoP-Nonce header"
                        .into(),
                );
            }
            return Ok(true);
        }
        if status == 403
            && !challenge
                .as_ref()
                .is_some_and(BearerChallenge::is_insufficient_scope)
        {
            return Ok(false);
        }
        let mut state = self.state.lock().await;
        // Another request already replaced the rejected token, with every
        // scope this challenge names.
        if let Some((current, _, _)) = state.tokens.as_ref()
            && Some(current.access_token.as_str()) != rejected
            && !current.expires_within(EXPIRY_SKEW)
            && challenge
                .as_ref()
                .is_none_or(|c| c.scopes().iter().all(|s| current.scopes.contains(s)))
        {
            return Ok(true);
        }
        let basis = self.grant.basis().await;
        if let Some(error) = state.backing_off(basis) {
            return Err(error.to_owned());
        }
        let previous = state.tokens.as_ref().map(|(t, _, _)| t);
        let outcome = self
            .grant
            .grant(challenge.as_ref(), Some(status), previous)
            .await;
        state.record(basis, outcome)?;
        Ok(true)
    }
}

/// Supplies the user's identity assertion from SSO (an OpenID ID Token, or a
/// SAML assertion) for [`EnterpriseSession`]. Consulted whenever a new
/// access token is needed, so a re-login takes effect without rebuilding
/// the transport.
#[async_trait::async_trait]
pub trait AssertionSource: Send + Sync + 'static {
    /// The current assertion, or `None` when the user is not signed in.
    async fn identity_assertion(&self) -> Option<IdentityAssertion>;
}

/// Enterprise-Managed Authorization as the transport's bearer source: the
/// organization's IdP issues an ID-JAG for the MCP server, which the server's
/// authorization server exchanges for the access token presented here. No
/// browser, no consent screen: the IdP's policy decides. Attach with
/// `HttpClientTransport::with_bearer_source`, and declare the extension
/// ([`turbomcp_auth::client::enterprise::EXTENSION_ID`]) on the client.
pub struct EnterpriseSession {
    inner: Regranting<EnterpriseGrant>,
}

struct EnterpriseGrant {
    engine: EnterpriseAuthorization,
    assertions: Arc<dyn AssertionSource>,
}

impl std::fmt::Debug for EnterpriseSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EnterpriseSession")
            .field("resource", &self.inner.grant.engine.resource())
            .finish_non_exhaustive()
    }
}

impl EnterpriseSession {
    /// Authorize through `engine`, with assertions from `assertions`.
    #[must_use]
    pub fn new(engine: EnterpriseAuthorization, assertions: Arc<dyn AssertionSource>) -> Self {
        Self {
            inner: Regranting::new(EnterpriseGrant { engine, assertions }),
        }
    }
}

#[async_trait::async_trait]
impl Grant for EnterpriseGrant {
    fn resource(&self) -> &str {
        self.engine.resource()
    }

    async fn grant(
        &self,
        challenge: Option<&BearerChallenge>,
        _status: Option<u16>,
        previous: Option<&TokenSet>,
    ) -> Result<(TokenSet, Option<Arc<dyn DpopSigner>>, Option<[u8; 32]>), String> {
        let assertion = self
            .assertions
            .identity_assertion()
            .await
            .ok_or("no identity assertion: the user is not signed in")?;
        let basis = Some(fingerprint(assertion.secret()));
        let discovered = self
            .engine
            .discover(challenge)
            .await
            .map_err(|e| e.to_string())?;
        let dpop_signer = self
            .engine
            .dpop_signer_for(&discovered)
            .map_err(|e| e.to_string())?;
        let challenged = challenge.map(BearerChallenge::scopes).unwrap_or_default();
        let scopes = match previous {
            Some(prev) if !prev.scopes.is_empty() => {
                OAuthClient::step_up_scopes(&prev.scopes, &challenged)
            }
            _ => OAuthClient::select_scopes(challenge, &discovered),
        };
        let id_jag = self
            .engine
            .request_id_jag(&discovered, &assertion, &scopes)
            .await
            .map_err(|e| e.to_string())?;
        let tokens = self
            .engine
            .redeem_id_jag(&discovered, id_jag)
            .await
            .map_err(|e| e.to_string())?;
        let signer = tokens.is_dpop().then_some(dpop_signer).flatten();
        Ok((tokens, signer, basis))
    }

    async fn basis(&self) -> Option<[u8; 32]> {
        let assertion = self.assertions.identity_assertion().await?;
        Some(fingerprint(assertion.secret()))
    }
}

#[async_trait::async_trait]
impl crate::BearerSource for EnterpriseSession {
    async fn bearer(&self) -> Option<Zeroizing<String>> {
        self.inner.bearer().await
    }

    async fn authorize_request(
        &self,
        method: &str,
        url: &str,
    ) -> Option<crate::RequestAuthorization> {
        self.inner.authorize_request(method, url).await
    }

    async fn on_dpop_nonce(&self, url: &str, nonce: &str) {
        self.inner.on_dpop_nonce(url, nonce).await;
    }

    async fn on_challenge(
        &self,
        status: u16,
        header: Option<&str>,
        rejected: Option<&str>,
    ) -> Result<bool, String> {
        self.inner.on_challenge(status, header, rejected).await
    }

    async fn on_http_challenge(
        &self,
        status: u16,
        www_authenticate: Option<&str>,
        dpop_nonce: Option<&str>,
        url: &str,
        rejected: Option<&str>,
    ) -> Result<bool, String> {
        self.inner
            .on_http_challenge(status, www_authenticate, dpop_nonce, url, rejected)
            .await
    }
}

/// Supplies the access token of the user a [`MachineSession`] acts for, to
/// exchange (RFC 8693). Consulted whenever a new upstream token is needed,
/// so the latest one the user presented is the one exchanged.
#[async_trait::async_trait]
pub trait SubjectSource: Send + Sync + 'static {
    /// The user's current access token, or `None` when there isn't one.
    async fn subject_token(&self) -> Option<Zeroizing<String>>;
}

/// Authorization with no user in the loop as the transport's bearer source:
/// a service calling the MCP server as itself (client credentials), or for
/// a user it serves (token exchange). Tokens are re-granted when they
/// expire, on a `401`, and with wider scopes on a `403 insufficient_scope`
/// (keeping the ones already granted). Attach with
/// `HttpClientTransport::with_bearer_source`.
pub struct MachineSession {
    inner: Regranting<MachineGrant>,
}

struct MachineGrant {
    engine: MachineAuthorization,
    subject: Option<Arc<dyn SubjectSource>>,
    scopes: Option<Vec<String>>,
    discovered: tokio::sync::Mutex<Option<Discovered>>,
}

impl std::fmt::Debug for MachineSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MachineSession")
            .field("resource", &self.inner.grant.engine.resource())
            .field("exchange", &self.inner.grant.subject.is_some())
            .finish_non_exhaustive()
    }
}

impl MachineSession {
    fn with(engine: MachineAuthorization, subject: Option<Arc<dyn SubjectSource>>) -> Self {
        Self {
            inner: Regranting::new(MachineGrant {
                engine,
                subject,
                scopes: None,
                discovered: tokio::sync::Mutex::new(None),
            }),
        }
    }

    /// Call as the client itself (RFC 6749 §4.4).
    #[must_use]
    pub fn client_credentials(engine: MachineAuthorization) -> Self {
        Self::with(engine, None)
    }

    /// Call for the user whose tokens `subject` supplies, by exchanging them
    /// (RFC 8693).
    #[must_use]
    pub fn token_exchange(engine: MachineAuthorization, subject: Arc<dyn SubjectSource>) -> Self {
        Self::with(engine, Some(subject))
    }

    /// Ask for `scopes` (default: what the server's challenge names, else
    /// the scopes its metadata advertises).
    #[must_use]
    pub fn with_scopes(mut self, scopes: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.inner.grant.scopes = Some(scopes.into_iter().map(Into::into).collect());
        self
    }
}

#[async_trait::async_trait]
impl Grant for MachineGrant {
    fn resource(&self) -> &str {
        self.engine.resource()
    }

    async fn grant(
        &self,
        challenge: Option<&BearerChallenge>,
        status: Option<u16>,
        previous: Option<&TokenSet>,
    ) -> Result<(TokenSet, Option<Arc<dyn DpopSigner>>, Option<[u8; 32]>), String> {
        let discovered = {
            let mut cached = self.discovered.lock().await;
            // Re-discover on any `401` (even when the challenge omits
            // `resource_metadata`, as well-known-only servers do) or whenever
            // a challenge names explicit metadata.
            let rediscover = cached.is_none()
                || status == Some(401)
                || challenge.is_some_and(|c| c.resource_metadata.is_some());
            if rediscover {
                *cached = Some(
                    self.engine
                        .discover(challenge)
                        .await
                        .map_err(|e| e.to_string())?,
                );
            }
            cached.clone().ok_or("no authorization server discovered")?
        };
        let dpop_signer = self
            .engine
            .dpop_signer_for(&discovered)
            .map_err(|e| e.to_string())?;
        let challenged = challenge.map(BearerChallenge::scopes).unwrap_or_default();
        let selected = match (&self.scopes, challenged.is_empty()) {
            (Some(configured), true) => configured.clone(),
            (Some(configured), false) => {
                // Never allow an upstream's `insufficient_scope` challenge to
                // widen scopes beyond the operator-configured allowlist.
                if let Some(unallowed) = challenged.iter().find(|s| !configured.contains(s)) {
                    return Err(format!(
                        "upstream requested scope `{unallowed}` outside configured scopes"
                    ));
                }
                challenged
            }
            (None, _) => OAuthClient::select_scopes(challenge, &discovered),
        };
        let scopes = match previous {
            Some(previous) => OAuthClient::step_up_scopes(&previous.scopes, &selected),
            None => selected,
        };
        let (granted, basis) = match &self.subject {
            None => (
                self.engine.client_credentials(&discovered, &scopes).await,
                None,
            ),
            Some(subject) => {
                let token = subject
                    .subject_token()
                    .await
                    .ok_or("no user token to exchange")?;
                let basis = Some(fingerprint(token.as_str()));
                (
                    self.engine.exchange(&discovered, &token, &scopes).await,
                    basis,
                )
            }
        };
        granted
            .map(|tokens| {
                let signer = tokens.is_dpop().then_some(dpop_signer).flatten();
                (tokens, signer, basis)
            })
            .map_err(|e| e.to_string())
    }

    /// The user's token, when this exchanges one: a token the user replaced
    /// (a narrower one, a re-login) is exchanged anew.
    async fn basis(&self) -> Option<[u8; 32]> {
        let token = self.subject.as_ref()?.subject_token().await?;
        Some(fingerprint(token.as_str()))
    }
}

#[async_trait::async_trait]
impl crate::BearerSource for MachineSession {
    async fn bearer(&self) -> Option<Zeroizing<String>> {
        self.inner.bearer().await
    }

    async fn authorize_request(
        &self,
        method: &str,
        url: &str,
    ) -> Option<crate::RequestAuthorization> {
        self.inner.authorize_request(method, url).await
    }

    async fn on_dpop_nonce(&self, url: &str, nonce: &str) {
        self.inner.on_dpop_nonce(url, nonce).await;
    }

    async fn on_challenge(
        &self,
        status: u16,
        header: Option<&str>,
        rejected: Option<&str>,
    ) -> Result<bool, String> {
        self.inner.on_challenge(status, header, rejected).await
    }

    async fn on_http_challenge(
        &self,
        status: u16,
        www_authenticate: Option<&str>,
        dpop_nonce: Option<&str>,
        url: &str,
        rejected: Option<&str>,
    ) -> Result<bool, String> {
        self.inner
            .on_http_challenge(status, www_authenticate, dpop_nonce, url, rejected)
            .await
    }
}

/// Workload Identity Federation (`jwt-bearer`, SEP-1933 / RFC 7523 §2.1) as
/// the transport's bearer source: presents an externally minted workload
/// identity JWT (Kubernetes projected ServiceAccount token, SPIFFE JWT-SVID,
/// GitHub Actions OIDC JWT, cloud workload identity token) directly to the
/// MCP server's authorization server in exchange for a resource-bound access
/// token. Attach with `HttpClientTransport::with_bearer_source`.
pub struct WorkloadSession {
    inner: Regranting<WorkloadGrant>,
}

struct WorkloadGrant {
    engine: WorkloadIdentityAuthorization,
    assertions: Arc<dyn WorkloadAssertionSource>,
    scopes: Option<Vec<String>>,
    discovered: tokio::sync::Mutex<Option<Discovered>>,
}

impl std::fmt::Debug for WorkloadSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorkloadSession")
            .field("resource", &self.inner.grant.engine.resource())
            .finish_non_exhaustive()
    }
}

impl WorkloadSession {
    /// Authorize through `engine`, obtaining fresh workload identity JWT
    /// assertions from `assertions`.
    #[must_use]
    pub fn new(
        engine: WorkloadIdentityAuthorization,
        assertions: Arc<dyn WorkloadAssertionSource>,
    ) -> Self {
        Self {
            inner: Regranting::new(WorkloadGrant {
                engine,
                assertions,
                scopes: None,
                discovered: tokio::sync::Mutex::new(None),
            }),
        }
    }

    /// Ask for `scopes` (default: what the server's challenge names, else
    /// the scopes its metadata advertises). When configured, acts as an
    /// allowlist on `403 insufficient_scope` step-up challenges.
    #[must_use]
    pub fn with_scopes(mut self, scopes: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.inner.grant.scopes = Some(scopes.into_iter().map(Into::into).collect());
        self
    }
}

#[async_trait::async_trait]
impl Grant for WorkloadGrant {
    fn resource(&self) -> &str {
        self.engine.resource()
    }

    async fn grant(
        &self,
        challenge: Option<&BearerChallenge>,
        status: Option<u16>,
        previous: Option<&TokenSet>,
    ) -> Result<(TokenSet, Option<Arc<dyn DpopSigner>>, Option<[u8; 32]>), String> {
        let discovered = {
            let mut cached = self.discovered.lock().await;
            let rediscover = cached.is_none()
                || status == Some(401)
                || challenge.is_some_and(|c| c.resource_metadata.is_some());
            if rediscover {
                *cached = Some(
                    self.engine
                        .discover(challenge)
                        .await
                        .map_err(|e| e.to_string())?,
                );
            }
            cached.clone().ok_or("no authorization server discovered")?
        };
        let dpop_signer = self
            .engine
            .dpop_signer_for(&discovered)
            .map_err(|e| e.to_string())?;
        let challenged = challenge.map(BearerChallenge::scopes).unwrap_or_default();
        let selected = match (&self.scopes, challenged.is_empty()) {
            (Some(configured), true) => configured.clone(),
            (Some(configured), false) => {
                if let Some(unallowed) = challenged.iter().find(|s| !configured.contains(s)) {
                    return Err(format!(
                        "upstream requested scope `{unallowed}` outside configured scopes"
                    ));
                }
                challenged
            }
            (None, _) => OAuthClient::select_scopes(challenge, &discovered),
        };
        let scopes = match previous {
            Some(previous) => OAuthClient::step_up_scopes(&previous.scopes, &selected),
            None => selected,
        };
        let assertion = self
            .assertions
            .workload_assertion(&discovered.server.issuer, &discovered.resource.resource)
            .await
            .map_err(|e| e.to_string())?;
        let tokens = self
            .engine
            .exchange_assertion(&discovered, &assertion, &scopes)
            .await
            .map_err(|e| e.to_string())?;
        let signer = tokens.is_dpop().then_some(dpop_signer).flatten();
        Ok((tokens, signer, None))
    }
}

#[async_trait::async_trait]
impl crate::BearerSource for WorkloadSession {
    async fn bearer(&self) -> Option<Zeroizing<String>> {
        self.inner.bearer().await
    }

    async fn authorize_request(
        &self,
        method: &str,
        url: &str,
    ) -> Option<crate::RequestAuthorization> {
        self.inner.authorize_request(method, url).await
    }

    async fn on_dpop_nonce(&self, url: &str, nonce: &str) {
        self.inner.on_dpop_nonce(url, nonce).await;
    }

    async fn on_challenge(
        &self,
        status: u16,
        header: Option<&str>,
        rejected: Option<&str>,
    ) -> Result<bool, String> {
        self.inner.on_challenge(status, header, rejected).await
    }

    async fn on_http_challenge(
        &self,
        status: u16,
        www_authenticate: Option<&str>,
        dpop_nonce: Option<&str>,
        url: &str,
        rejected: Option<&str>,
    ) -> Result<bool, String> {
        self.inner
            .on_http_challenge(status, www_authenticate, dpop_nonce, url, rejected)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A grant whose authorization server is down: every attempt fails.
    #[derive(Default)]
    struct Down {
        attempts: AtomicUsize,
        basis: Mutex<Option<[u8; 32]>>,
    }

    #[async_trait::async_trait]
    impl Grant for Arc<Down> {
        fn resource(&self) -> &str {
            "https://mcp.example/mcp"
        }

        async fn grant(
            &self,
            _: Option<&BearerChallenge>,
            _: Option<u16>,
            _: Option<&TokenSet>,
        ) -> Result<(TokenSet, Option<Arc<dyn DpopSigner>>, Option<[u8; 32]>), String> {
            self.attempts.fetch_add(1, Ordering::SeqCst);
            Err("authorization server unavailable".into())
        }

        async fn basis(&self) -> Option<[u8; 32]> {
            *self.basis.lock().unwrap()
        }
    }

    /// A failing grant is not repeated by every request: it backs off,
    /// doubling, and a changed basis (the user signed in again) retries at
    /// once.
    #[tokio::test(start_paused = true)]
    async fn a_failing_grant_backs_off() {
        let down = Arc::new(Down::default());
        let source = Regranting::new(Arc::clone(&down));
        let attempts = || down.attempts.load(Ordering::SeqCst);

        for _ in 0..10 {
            assert!(source.bearer().await.is_none());
        }
        assert_eq!(attempts(), 1, "requests during the backoff re-granted");
        assert!(
            source.on_challenge(401, None, None).await.is_err(),
            "a challenge during the backoff succeeded"
        );
        assert_eq!(attempts(), 1, "a challenge during the backoff re-granted");

        tokio::time::advance(GRANT_BACKOFF.0).await;
        assert!(source.bearer().await.is_none());
        assert_eq!(attempts(), 2, "the backoff never ended");

        // The second failure waits twice as long.
        tokio::time::advance(GRANT_BACKOFF.0).await;
        assert!(source.bearer().await.is_none());
        assert_eq!(attempts(), 2, "the backoff did not grow");
        tokio::time::advance(GRANT_BACKOFF.0).await;
        assert!(source.bearer().await.is_none());
        assert_eq!(attempts(), 3);

        *down.basis.lock().unwrap() = Some([7; 32]);
        assert!(source.bearer().await.is_none());
        assert_eq!(attempts(), 4, "a new basis waited out the old backoff");
    }

    #[test]
    fn mixed_bearer_and_dpop_challenges_merge_missing_fields() {
        let (effective, dpop) = parse_effective_challenge(Some(
            r#"Bearer realm="mcp", DPoP resource_metadata="https://m.example/prm", scope="files:write", error="insufficient_scope", error_description="need write""#,
        ));
        let eff = effective.expect("effective challenge");
        assert_eq!(
            eff.resource_metadata.as_deref(),
            Some("https://m.example/prm")
        );
        assert_eq!(eff.scope.as_deref(), Some("files:write"));
        assert_eq!(eff.error.as_deref(), Some("insufficient_scope"));
        assert_eq!(eff.error_description.as_deref(), Some("need write"));
        assert!(dpop.expect("dpop challenge").is_insufficient_scope());
    }
}
