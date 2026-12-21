use crate::types::GraphQLError;

fn format_graphql_errors(errors: &[GraphQLError]) -> String {
    errors
        .iter()
        .map(|e| e.message.as_str())
        .collect::<Vec<_>>()
        .join("; ")
}

#[derive(Debug, thiserror::Error)]
pub enum IndexerError {
    #[error("HTTP client configuration error: {0}")]
    Config(String),

    #[error("HTTP request failed: {0}")]
    Http(#[from] reqwest::Error),

    #[error("GraphQL errors: {}", format_graphql_errors(.0))]
    GraphQL(Vec<GraphQLError>),

    /// A connection-level failure: connect/handshake timeout, read error,
    /// idle timeout, or the server dropping the socket. Retryable — callers
    /// may reconnect and resume from their own cursor.
    #[error("WebSocket transport error: {0}")]
    Transport(String),

    /// The server violated (or terminated) the `graphql-transport-ws`
    /// protocol: an unexpected message instead of `connection_ack`, or an
    /// `error` message for the subscription (bad query/variables). Not
    /// retryable — repeating the same request will fail the same way.
    #[error("WebSocket protocol error: {0}")]
    Protocol(String),

    #[error("deserialization error: {0}")]
    Deserialization(String),

    #[error("missing response data")]
    MissingData,
}

impl IndexerError {
    /// Whether a caller can retry the failed operation.
    ///
    /// The client does not retry by itself. The caller owns the backoff and,
    /// for a subscription, the cursor to resume from.
    ///
    /// A WebSocket transport failure is retryable. That includes the connect,
    /// handshake and idle timeouts, and an upgrade that the server refuses
    /// with a status other than 401 or 403. A refusal with 401 or 403 is an
    /// [`IndexerError::Config`], because the credential is wrong or missing.
    ///
    /// An HTTP query is retryable when it failed before a response arrived.
    /// Examples are a DNS, TCP or TLS connect failure, and a connection that
    /// the peer reset or closed. A query that got an HTTP 429 or 5xx status
    /// is retryable too. A gateway in front of the indexer can answer 429 at
    /// its rate limit, or 502 or 503 while the indexer restarts.
    ///
    /// A GraphQL error is retryable when each of its messages is the
    /// indexer's `Internal Server Error`. The indexer gives this message for
    /// each failure on its side, such as a database that gives no connection
    /// in time.
    ///
    /// A query that timed out is not retryable, because it already used the
    /// whole client timeout. A query that got any other status is not
    /// retryable. Protocol violations, other GraphQL errors and
    /// deserialization failures are not retryable either.
    pub fn is_retryable(&self) -> bool {
        match self {
            IndexerError::Transport(_) => true,
            IndexerError::Http(e) => {
                (e.is_request() && !e.is_timeout())
                    || e.status().is_some_and(|s| {
                        s == reqwest::StatusCode::TOO_MANY_REQUESTS || s.is_server_error()
                    })
            }
            IndexerError::GraphQL(errors) => {
                !errors.is_empty() && errors.iter().all(|e| e.message == "Internal Server Error")
            }
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn graphql(messages: &[&str]) -> IndexerError {
        IndexerError::GraphQL(
            messages
                .iter()
                .map(|message| GraphQLError {
                    message: (*message).into(),
                })
                .collect(),
        )
    }

    /// It catches a rule that retries no GraphQL error, so a sync stops at
    /// the indexer's transient server error. It also catches a rule that
    /// retries a refused query, alone or beside a server error.
    #[test]
    fn only_the_indexer_server_error_is_a_retryable_graphql_error() {
        assert!(graphql(&["Internal Server Error"]).is_retryable());
        assert!(!graphql(&["block with height 9 not found"]).is_retryable());
        assert!(
            !graphql(&["Internal Server Error", "block with height 9 not found"]).is_retryable()
        );
    }
}
