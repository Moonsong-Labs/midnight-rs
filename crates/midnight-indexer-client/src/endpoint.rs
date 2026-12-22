use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use tracing::warn;

use crate::error::IndexerError;

/// The GraphQL path of a self-hosted indexer. The indexer serves `/api/v3`
/// as an alias of its current API version.
const GRAPHQL_PATH: &str = "/api/v3/graphql";

/// The URL of an indexer, and the credential that it requires, if any.
///
/// The URL gives the GraphQL endpoint of the queries:
///
/// - A URL with no path, such as `http://127.0.0.1:8088`, is a self-hosted
///   indexer. The client adds `/api/v3/graphql`.
/// - A URL whose path ends in `/graphql/ws` is the subscription endpoint of
///   a self-hosted indexer. The client removes `/ws`.
/// - The client uses any other URL as given, such as
///   `https://midnight-preprod.blockfrost.io/api/v0`.
///
/// The subscriptions use the GraphQL endpoint followed by `/ws`, with `ws` in
/// place of `http` and `wss` in place of `https`.
///
/// A string converts into an endpoint with no credential, so a signature
/// that takes `impl Into<IndexerEndpoint>` also takes a URL.
///
/// # Example
///
/// Blockfrost hosts the indexer of PreProd and mainnet, and requires a
/// project token on each request:
///
/// ```
/// use midnight_indexer_client::IndexerEndpoint;
///
/// # fn main() -> Result<(), midnight_indexer_client::IndexerError> {
/// # let token = "preprodToken";
/// let indexer = IndexerEndpoint::new("https://midnight-preprod.blockfrost.io/api/v0")
///     .with_credential("project_id", token)?;
/// # Ok(())
/// # }
/// ```
#[derive(Debug, Clone)]
pub struct IndexerEndpoint {
    url: String,
    /// Each value is sensitive, so `Debug` prints `Sensitive` for it.
    headers: HeaderMap,
}

impl IndexerEndpoint {
    /// An endpoint at `url` with no credential.
    ///
    /// A URL that does not parse, or that has a query or user info
    /// (`user:password@`), fails [`IndexerClient::new`](crate::IndexerClient::new)
    /// and each subscription with [`IndexerError::Config`]. Send a token with
    /// [`Self::with_credential`].
    ///
    /// An `http://` or `ws://` URL to a host other than loopback logs a
    /// warning, because the queries, the events and the credential travel in
    /// clear text.
    pub fn new(url: impl Into<String>) -> Self {
        let url = url.into();
        if let Some(host) = clear_text_remote_host(&url) {
            warn!(host, "the connection to a remote indexer is not encrypted");
        }
        Self {
            url,
            headers: HeaderMap::new(),
        }
    }

    /// Send `value` in the request header `header` on each query and on the
    /// WebSocket upgrade of each subscription.
    ///
    /// Blockfrost reads its project token from the header `project_id`. A
    /// second call with the same header replaces the value.
    ///
    /// Put a token here, not in the URL. The clients write the URL into logs
    /// and error messages, so they refuse a URL with a query or with user
    /// info. `Debug` prints `Sensitive` in place of the value.
    ///
    /// `tungstenite` logs each WebSocket handshake, headers included, at the
    /// `trace` level of the `log` crate. Keep that level off for it.
    ///
    /// # Errors
    ///
    /// [`IndexerError::Config`] when `header` is not a valid header name, or
    /// when `value` holds a character other than a tab or printable ASCII,
    /// such as a line break or a non-breaking space. The message never holds
    /// `value`.
    pub fn with_credential(mut self, header: &str, value: &str) -> Result<Self, IndexerError> {
        let name = HeaderName::try_from(header).map_err(|e| {
            IndexerError::Config(format!("the credential header name is not valid: {e}"))
        })?;
        let mut value = HeaderValue::from_str(value)
            .map_err(|e| IndexerError::Config(format!("the credential of {name}: {e}")))?;
        // The WebSocket handshake writes each header with `to_str`, which
        // refuses the bytes above 0x7f that `from_str` accepts.
        value
            .to_str()
            .map_err(|e| IndexerError::Config(format!("the credential of {name}: {e}")))?;
        value.set_sensitive(true);
        self.headers.insert(name, value);
        Ok(self)
    }

    /// The URL of the GraphQL queries.
    pub(crate) fn graphql_url(&self) -> Result<String, IndexerError> {
        // Refuse before the layout: a path added after the query would land
        // inside it.
        if self.url.contains('?') {
            return Err(IndexerError::Config(
                "the indexer URL has a query: send a token with IndexerEndpoint::with_credential"
                    .into(),
            ));
        }
        let parsed = reqwest::Url::parse(&self.url)
            .map_err(|e| IndexerError::Config(format!("the indexer URL does not parse: {e}")))?;
        // reqwest sends user info as Basic auth, and tungstenite drops it from the upgrade.
        // The text check also finds it in a URL with no scheme, such as `user:pw@host`.
        let after_scheme = self
            .url
            .split_once("://")
            .map_or(&*self.url, |(_, rest)| rest);
        let authority = after_scheme
            .split_once('/')
            .map_or(after_scheme, |(authority, _)| authority);
        if !parsed.username().is_empty() || parsed.password().is_some() || authority.contains('@') {
            return Err(IndexerError::Config(
                "the indexer URL has user info: send a credential with \
                 IndexerEndpoint::with_credential"
                    .into(),
            ));
        }
        let url = self.url.trim_end_matches('/');
        let url = url
            .strip_suffix("/ws")
            .filter(|graphql| graphql.ends_with("/graphql"))
            .unwrap_or(url);
        let authority_and_path = url.split_once("://").map_or(url, |(_, rest)| rest);
        if authority_and_path.contains('/') {
            Ok(url.to_owned())
        } else {
            Ok(format!("{url}{GRAPHQL_PATH}"))
        }
    }

    /// The URL of the subscriptions.
    pub(crate) fn ws_url(&self) -> Result<String, IndexerError> {
        let url = format!("{}/ws", self.graphql_url()?);
        Ok(if let Some(rest) = url.strip_prefix("http://") {
            format!("ws://{rest}")
        } else if let Some(rest) = url.strip_prefix("https://") {
            format!("wss://{rest}")
        } else {
            url
        })
    }

    /// The headers of each request.
    pub(crate) fn headers(&self) -> &HeaderMap {
        &self.headers
    }
}

/// The host that `url` reaches in clear text, when that host is not loopback.
fn clear_text_remote_host(url: &str) -> Option<String> {
    let url = reqwest::Url::parse(url).ok()?;
    if matches!(url.scheme(), "https" | "wss") {
        return None;
    }
    let host = url.host()?;
    let loopback = match host {
        url::Host::Domain(domain) => domain == "localhost",
        url::Host::Ipv4(ip) => ip.is_loopback(),
        url::Host::Ipv6(ip) => ip.is_loopback(),
    };
    (!loopback).then(|| host.to_string())
}

impl From<&str> for IndexerEndpoint {
    fn from(url: &str) -> Self {
        Self::new(url)
    }
}

impl From<String> for IndexerEndpoint {
    fn from(url: String) -> Self {
        Self::new(url)
    }
}

impl From<&String> for IndexerEndpoint {
    fn from(url: &String) -> Self {
        Self::new(url.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: &str = "preprodSECRET";

    /// It catches a rule that adds the default path to a URL with a path,
    /// such as the Blockfrost `/api/v0`, a rule that adds nothing to a bare
    /// host, and a subscription URL with a doubled `/ws` or an `http` scheme.
    #[test]
    fn the_url_gives_the_query_and_subscription_urls() {
        for (url, graphql, ws) in [
            (
                "http://127.0.0.1:8088",
                "http://127.0.0.1:8088/api/v3/graphql",
                "ws://127.0.0.1:8088/api/v3/graphql/ws",
            ),
            (
                "https://indexer.example/",
                "https://indexer.example/api/v3/graphql",
                "wss://indexer.example/api/v3/graphql/ws",
            ),
            (
                "http://127.0.0.1:8088/api/v3/graphql",
                "http://127.0.0.1:8088/api/v3/graphql",
                "ws://127.0.0.1:8088/api/v3/graphql/ws",
            ),
            (
                "http://127.0.0.1:8088/api/v3/graphql/ws",
                "http://127.0.0.1:8088/api/v3/graphql",
                "ws://127.0.0.1:8088/api/v3/graphql/ws",
            ),
            (
                "https://midnight-preprod.blockfrost.io/api/v0/",
                "https://midnight-preprod.blockfrost.io/api/v0",
                "wss://midnight-preprod.blockfrost.io/api/v0/ws",
            ),
        ] {
            let endpoint = IndexerEndpoint::new(url);
            assert_eq!(
                (endpoint.graphql_url().unwrap(), endpoint.ws_url().unwrap()),
                (graphql.to_owned(), ws.to_owned()),
                "{url}"
            );
        }
    }

    /// It catches a rule that names a loopback host, so a local devnet warns.
    /// It also catches a rule that names a host behind TLS, or that misses a
    /// `ws` URL. It also catches a rule that names the user info with the host.
    #[test]
    fn only_a_remote_host_without_tls_is_named() {
        for (url, host) in [
            (
                "http://user:secret@indexer.example:8088/api/v3/graphql",
                Some("indexer.example"),
            ),
            (
                "ws://indexer.example/api/v3/graphql/ws",
                Some("indexer.example"),
            ),
            ("https://indexer.example", None),
            ("wss://indexer.example/api/v3/graphql/ws", None),
            ("http://localhost:8088", None),
            ("http://127.0.0.1:8088", None),
            ("http://[::1]:8088", None),
        ] {
            assert_eq!(clear_text_remote_host(url).as_deref(), host, "{url}");
        }
    }

    /// It catches a `Debug` that prints the value, for example from a value
    /// that is not marked sensitive.
    #[test]
    fn debug_hides_the_credential() {
        let endpoint = IndexerEndpoint::new("https://indexer.example")
            .with_credential("project_id", SECRET)
            .unwrap();
        let debug = format!("{endpoint:?}");
        assert!(!debug.contains(SECRET), "{debug}");
    }

    /// It catches a check with `HeaderValue::from_str` alone, which accepts
    /// the bytes of a non-breaking space. The WebSocket handshake then
    /// refuses the value, while the queries send it.
    #[test]
    fn a_credential_that_is_not_printable_ascii_is_refused() {
        let value = format!("{SECRET}\u{a0}");
        let err = IndexerEndpoint::new("https://indexer.example")
            .with_credential("project_id", &value)
            .unwrap_err();
        assert!(
            matches!(&err, IndexerError::Config(message) if !message.contains(SECRET)),
            "{err:?}"
        );
    }
}
