//! What an endpoint with a credential sends, as the server reads it: the path
//! as given, and the credential as a request header, on a query and on the
//! WebSocket upgrade of a subscription. The target of a redirect gets no
//! request.

use std::time::Duration;

use midnight_indexer_client::testutil::{bind, read_http_request, write_json_response};
use midnight_indexer_client::{IndexerClient, IndexerEndpoint, IndexerError, SubscriptionClient};
use tokio::io::AsyncWriteExt;

const SECRET: &str = "preprodSECRET";

/// An endpoint in the Blockfrost layout at the mock server `url`.
fn blockfrost_layout(url: &str) -> IndexerEndpoint {
    IndexerEndpoint::new(format!("{url}/api/v0"))
        .with_credential("project_id", SECRET)
        .unwrap()
}

/// The request line and the value of the header `name` in the request
/// head `head`.
fn request_line_and_header<'a>(head: &'a str, name: &str) -> (&'a str, Option<&'a str>) {
    let mut lines = head.lines();
    let request_line = lines.next().unwrap_or_default();
    let value = lines.find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.trim().eq_ignore_ascii_case(name).then(|| value.trim())
    });
    (request_line, value)
}

/// It catches a client that does not send the credential on a query, which
/// Blockfrost answers with 403, and a client that changes the path.
#[tokio::test]
async fn a_query_sends_the_credential_header() {
    let (listener, url) = bind().await;
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let head = read_http_request(&mut stream).await.expect("a request");
        write_json_response(&mut stream, "200 OK", r#"{"data":{"block":null}}"#).await;
        head
    });

    IndexerClient::new(blockfrost_layout(&url))
        .unwrap()
        .get_block(None)
        .await
        .expect("the query");

    let head = server.await.unwrap();
    assert_eq!(
        request_line_and_header(&head, "project_id"),
        ("POST /api/v0 HTTP/1.1", Some(SECRET)),
        "{head}"
    );
}

/// It catches a client that follows a redirect: the credential header and
/// the query then reach the new host. It also catches a refusal that names
/// neither the status nor the location, such as the error of the empty body.
#[tokio::test]
async fn a_redirect_is_not_followed() {
    let (target, target_url) = bind().await;
    let target = tokio::spawn(async move {
        let (mut stream, _) = target.accept().await.unwrap();
        read_http_request(&mut stream).await;
        write_json_response(&mut stream, "200 OK", r#"{"data":{"block":null}}"#).await;
    });
    let location = format!("{target_url}/api/v0");
    let (listener, url) = bind().await;
    let redirect = format!(
        "HTTP/1.1 307 Temporary Redirect\r\nlocation: {location}\r\n\
         content-length: 0\r\nconnection: close\r\n\r\n"
    );
    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        read_http_request(&mut stream).await.expect("a request");
        stream.write_all(redirect.as_bytes()).await.unwrap();
    });

    let err = IndexerClient::new(blockfrost_layout(&url))
        .unwrap()
        .get_block(None)
        .await
        .expect_err("a refused redirect");

    assert!(
        !err.is_retryable()
            && matches!(&err, IndexerError::Config(message)
                if message.contains("307") && message.contains(&location)),
        "{err:?}"
    );
    assert!(!target.is_finished(), "the redirect target got a request");
}

/// It catches a client that sends the credential on the queries but not on
/// the WebSocket upgrade. The queries of a sync then work, and each
/// subscription fails.
#[tokio::test]
async fn a_subscription_sends_the_credential_on_the_upgrade() {
    let (listener, url) = bind().await;
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        read_http_request(&mut stream).await.expect("an upgrade")
    });

    // The server closes the connection after it reads the upgrade, so the
    // subscription fails.
    let _ = SubscriptionClient::new(blockfrost_layout(&url))
        .with_connect_timeout(Duration::from_secs(5))
        .subscribe::<serde_json::Value>("subscription { events }", serde_json::json!({}))
        .await;

    let head = tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("no WebSocket upgrade arrived")
        .unwrap();
    assert_eq!(
        request_line_and_header(&head, "project_id"),
        ("GET /api/v0/ws HTTP/1.1", Some(SECRET)),
        "{head}"
    );
}

/// It catches an upgrade refused for the credential that a caller retries,
/// so a sync with a wrong token reconnects to its bound. It also catches a
/// rule that makes every refused upgrade final, such as the 503 of a gateway
/// while the indexer restarts.
#[tokio::test]
async fn an_upgrade_refused_for_the_credential_is_final() {
    for (status, refused_for_the_credential) in [
        ("401 Unauthorized", true),
        ("403 Forbidden", true),
        ("503 Service Unavailable", false),
    ] {
        let (listener, url) = bind().await;
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            if read_http_request(&mut stream).await.is_some() {
                write_json_response(&mut stream, status, "").await;
            }
        });

        let err = SubscriptionClient::new(blockfrost_layout(&url))
            .with_connect_timeout(Duration::from_secs(5))
            .subscribe::<serde_json::Value>("subscription { events }", serde_json::json!({}))
            .await
            .expect_err("a refused upgrade");

        assert_eq!(
            (matches!(err, IndexerError::Config(_)), err.is_retryable()),
            (refused_for_the_credential, !refused_for_the_credential),
            "{status}: {err:?}"
        );
    }
}

/// Both clients refuse `url` with an error that a caller cannot retry, that
/// points to `with_credential`, and that does not repeat `SECRET`.
async fn assert_both_clients_refuse(url: &str) {
    let refused = |err: IndexerError| {
        assert!(
            !err.is_retryable()
                && matches!(&err, IndexerError::Config(message)
                    if message.contains("with_credential") && !message.contains(SECRET)),
            "{err:?}"
        );
    };

    refused(IndexerClient::new(url).err().expect("a refusal"));
    refused(
        SubscriptionClient::new(url)
            .subscribe::<serde_json::Value>("subscription { events }", serde_json::json!({}))
            .await
            .expect_err("a refusal"),
    );
}

/// It catches a refusal that is missing from one client, an error that
/// repeats the URL and its token, and a refusal that a caller can retry.
#[tokio::test]
async fn a_url_with_a_query_is_refused() {
    assert_both_clients_refuse(&format!(
        "https://indexer.example/api/v0?project_id={SECRET}"
    ))
    .await;
}

/// It catches a client that accepts user info. The queries then send it as
/// Basic auth, each subscription upgrade goes without it, and the logs and
/// errors repeat the password. The URLs with one or three slashes after the
/// scheme catch a check that looks for the user info only after `://`. The
/// URL with no scheme catches a check that reads the user info from the parse
/// alone.
#[tokio::test]
async fn a_url_with_user_info_is_refused() {
    for slashes in ["//", "/", "///"] {
        assert_both_clients_refuse(&format!(
            "https:{slashes}user:{SECRET}@indexer.example/api/v0"
        ))
        .await;
    }
    assert_both_clients_refuse(&format!("user:{SECRET}@indexer.example")).await;
}

/// It catches a client that accepts a URL that does not parse, such as one
/// with a port out of range. Each query then logs the URL with its user info.
/// It also catches a refusal that repeats the URL.
#[tokio::test]
async fn a_url_that_does_not_parse_is_refused() {
    let url = format!("https:/user:{SECRET}@indexer.example:99999/api/v0");
    let err = IndexerClient::new(url).err().expect("a refusal");
    assert!(
        !err.is_retryable()
            && matches!(&err, IndexerError::Config(message) if !message.contains(SECRET)),
        "{err:?}"
    );
}
