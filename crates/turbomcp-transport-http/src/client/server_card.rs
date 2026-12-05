//! Fetching a Server Card (SEP-2127) before connecting.

use reqwest::header::{ACCEPT, ETAG, IF_NONE_MATCH};
use turbomcp_protocol::server_card::{MEDIA_TYPE, ServerCard};

use super::{HttpClientError, HttpClientLimits, bounded_body, default_http_client};

/// What [`fetch_server_card`] found.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum FetchedCard {
    /// The card, and the `ETag` to revalidate it with next time.
    Card {
        /// The card, checked against its constraints.
        card: Box<ServerCard>,
        /// The validator the host sent, if any.
        etag: Option<String>,
    },
    /// The card is unchanged since the `ETag` sent as `if_none_match`.
    NotModified,
}

/// Fetch the Server Card at `url` (from an AI Catalog entry, or a server's
/// [`default_url`](turbomcp_protocol::server_card::default_url)), asking for
/// the card media type. Pass the `ETag` a previous fetch returned as
/// `if_none_match`, and an unchanged card comes back as
/// [`FetchedCard::NotModified`] without its body.
///
/// A card is advisory: it says where and how to connect, and once connected
/// the server's `server/discover` answer is what to trust where they differ.
/// Never base a security decision on one.
///
/// # Errors
/// [`HttpClientError::ServerCard`] for a failed request, a status other than
/// `200`/`304`, a body over the client's response limit, or a document that
/// isn't a valid card.
pub async fn fetch_server_card(
    url: &str,
    if_none_match: Option<&str>,
) -> Result<FetchedCard, HttpClientError> {
    let http = default_http_client(reqwest::header::HeaderMap::new())?;
    fetch_server_card_with(&http, &HttpClientLimits::default(), url, if_none_match).await
}

/// [`fetch_server_card`], using a caller-supplied [`reqwest::Client`] (for
/// SSRF/network policies, custom TLS roots, or timeouts) and
/// [`HttpClientLimits`].
///
/// # Errors
/// As [`fetch_server_card`].
pub async fn fetch_server_card_with(
    http: &reqwest::Client,
    limits: &HttpClientLimits,
    url: &str,
    if_none_match: Option<&str>,
) -> Result<FetchedCard, HttpClientError> {
    let mut request = http.get(url).header(ACCEPT, MEDIA_TYPE);
    if let Some(etag) = if_none_match {
        request = request.header(IF_NONE_MATCH, etag);
    }
    let at = where_it_looked(url);
    let fail = |why: String| HttpClientError::ServerCard(format!("{at}: {why}"));
    let parsed = reqwest::Url::parse(url).map_err(|e| fail(format!("invalid URL: {e}")))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(fail("URL must use http or https".to_owned()));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(fail("URL must not contain userinfo credentials".to_owned()));
    }
    let response = tokio::time::timeout(limits.header_timeout, request.send())
        .await
        .map_err(|_| fail(format!("timed out after {:?}", limits.header_timeout)))?
        .map_err(|e| fail(e.without_url().to_string()))?;
    match response.status() {
        reqwest::StatusCode::NOT_MODIFIED => return Ok(FetchedCard::NotModified),
        reqwest::StatusCode::OK => {}
        status => return Err(fail(format!("answered {status}"))),
    }
    let etag = response
        .headers()
        .get(ETAG)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let body = bounded_body(response, limits).await.map_err(fail)?;
    let card: ServerCard =
        serde_json::from_slice(&body).map_err(|e| fail(format!("not a Server Card: {e}")))?;
    card.validate().map_err(|e| fail(e.to_string()))?;
    Ok(FetchedCard::Card {
        card: Box::new(card),
        etag,
    })
}

/// `scheme://host[:port]` of `url`, for an error: a credential can ride in a
/// URL's user info, path or query, and errors get logged.
fn where_it_looked(url: &str) -> String {
    match reqwest::Url::parse(url) {
        Ok(parsed) => {
            let port = parsed.port().map(|p| format!(":{p}")).unwrap_or_default();
            format!(
                "{}://{}{port}",
                parsed.scheme(),
                parsed.host_str().unwrap_or("?")
            )
        }
        Err(_) => "a URL that doesn't parse".to_owned(),
    }
}
