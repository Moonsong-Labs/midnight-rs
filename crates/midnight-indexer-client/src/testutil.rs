//! Mock indexer server helpers for tests: `graphql-transport-ws` for the
//! subscriptions, and plain HTTP for the one-shot queries.
//!
//! Compiled only with the `test-util` feature, for tests in this and
//! downstream crates that run the indexer clients against a local mock
//! server. Not a public API: on unexpected input a helper panics or stops,
//! which is correct in a test server and wrong anywhere else.

use futures_util::{SinkExt, StreamExt};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};

/// Server side of one accepted mock WebSocket connection.
pub type ServerWs = WebSocketStream<TcpStream>;

/// Bind a listener on an ephemeral local port and return it with the
/// matching `http://` base URL (the clients normalize it to `ws://` and the
/// GraphQL paths themselves).
pub async fn bind() -> (TcpListener, String) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    (listener, url)
}

/// Upgrade an accepted TCP stream to a WebSocket, echoing the requested
/// subprotocol (the `graphql-transport-ws` clients require the server to
/// confirm it).
pub async fn accept_ws(stream: TcpStream) -> ServerWs {
    // The Err size is fixed by tungstenite's `Callback` trait.
    #[allow(clippy::result_large_err)]
    fn echo_subprotocol(req: &Request, mut resp: Response) -> Result<Response, ErrorResponse> {
        if let Some(proto) = req.headers().get("Sec-WebSocket-Protocol") {
            resp.headers_mut()
                .insert("Sec-WebSocket-Protocol", proto.clone());
        }
        Ok(resp)
    }
    tokio_tungstenite::accept_hdr_async(stream, echo_subprotocol)
        .await
        .unwrap()
}

/// Accept one WS connection, run the `graphql-transport-ws` init/ack
/// handshake, and return the socket plus the parsed `subscribe` message.
pub async fn accept_subscriber(listener: &TcpListener) -> (ServerWs, serde_json::Value) {
    let (stream, _) = listener.accept().await.unwrap();
    subscriber_handshake(stream).await
}

/// Run the `graphql-transport-ws` init/ack handshake on an already-accepted
/// TCP stream (for servers that multiplex WS with other protocols on one
/// port) and return the socket plus the parsed `subscribe` message.
pub async fn subscriber_handshake(stream: TcpStream) -> (ServerWs, serde_json::Value) {
    let mut ws = accept_ws(stream).await;
    let init = next_json(&mut ws).await.expect("connection_init");
    assert_eq!(init["type"], "connection_init");
    send_json(&mut ws, &json!({"type": "connection_ack"})).await;
    let sub = next_json(&mut ws).await.expect("subscribe");
    assert_eq!(sub["type"], "subscribe");
    (ws, sub)
}

/// Read frames until a Text frame parses as JSON; answers WS Ping frames.
/// Returns `None` once the connection closes or errors.
pub async fn next_json(ws: &mut ServerWs) -> Option<serde_json::Value> {
    while let Some(msg) = ws.next().await {
        match msg.ok()? {
            Message::Text(t) => return serde_json::from_str(&t).ok(),
            Message::Ping(p) => {
                let _ = ws.send(Message::Pong(p)).await;
            }
            Message::Close(_) => return None,
            _ => {}
        }
    }
    None
}

/// Send a JSON value as a Text frame.
pub async fn send_json(ws: &mut ServerWs, v: &serde_json::Value) {
    ws.send(Message::Text(v.to_string().into())).await.unwrap();
}

/// Wrap subscription `data` in a `next` message addressed to the subscription
/// id carried by `sub` (the parsed `subscribe` message) and send it.
pub async fn send_next(ws: &mut ServerWs, sub: &serde_json::Value, data: serde_json::Value) {
    let sub_id = sub["id"].as_str().unwrap();
    send_json(
        ws,
        &json!({"type": "next", "id": sub_id, "payload": {"data": data}}),
    )
    .await;
}

/// The subscription `data` of one ledger event, for the subscription field
/// `field`: `zswapLedgerEvents` of [`ZSWAP_LEDGER_EVENTS_SUBSCRIPTION`] or
/// `dustLedgerEvents` of [`DUST_LEDGER_EVENTS_SUBSCRIPTION`].
///
/// [`ZSWAP_LEDGER_EVENTS_SUBSCRIPTION`]: crate::subscription::queries::ZSWAP_LEDGER_EVENTS_SUBSCRIPTION
/// [`DUST_LEDGER_EVENTS_SUBSCRIPTION`]: crate::subscription::queries::DUST_LEDGER_EVENTS_SUBSCRIPTION
pub fn ledger_event(field: &str, id: i64, raw: &str, max_id: i64) -> serde_json::Value {
    json!({ field: {"id": id, "raw": raw, "maxId": max_id} })
}

/// The subscription `data` of the progress result of
/// [`UNSHIELDED_TRANSACTIONS_SUBSCRIPTION`], with `highest_id` as the highest
/// transaction id.
///
/// [`UNSHIELDED_TRANSACTIONS_SUBSCRIPTION`]: crate::subscription::queries::UNSHIELDED_TRANSACTIONS_SUBSCRIPTION
pub fn unshielded_progress(highest_id: i64) -> serde_json::Value {
    json!({"unshieldedTransactions": {
        "__typename": "UnshieldedTransactionsProgress",
        "highestTransactionId": highest_id,
    }})
}

/// The integer variable `name` of the parsed `subscribe` message `sub`.
///
/// # Panics
///
/// When `sub` has no integer variable `name`.
pub fn subscription_variable(sub: &serde_json::Value, name: &str) -> i64 {
    sub["payload"]["variables"][name]
        .as_i64()
        .unwrap_or_else(|| panic!("{name} variable"))
}

/// Read one HTTP request (head plus its content-length body) off the
/// stream, and return its head: the request line and the headers. Returns
/// `None` if the peer disconnects before the head completes, errors
/// mid-body, or the head exceeds 64 KiB. The caller then stops without a
/// response.
pub async fn read_http_request(stream: &mut TcpStream) -> Option<String> {
    read_request(stream).await.map(|(head, _)| head)
}

/// Read one HTTP request off the stream, as [`read_http_request`] does, and
/// return its body as JSON, such as the query and the variables of a GraphQL
/// query. Returns `None` where [`read_http_request`] does, and when the body
/// is not JSON.
pub async fn read_json_body(stream: &mut TcpStream) -> Option<serde_json::Value> {
    let (_, body) = read_request(stream).await?;
    serde_json::from_slice(&body).ok()
}

/// The head and the body of one HTTP request; see [`read_http_request`].
async fn read_request(stream: &mut TcpStream) -> Option<(String, Vec<u8>)> {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 1024];
    let header_end = loop {
        let Ok(n) = stream.read(&mut tmp).await else {
            return None;
        };
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
        if buf.len() > 64 * 1024 {
            return None;
        }
    };
    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let content_length = head
        .lines()
        .find_map(|l| {
            let (name, value) = l.split_once(':')?;
            name.trim()
                .eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().ok())?
        })
        .unwrap_or(0);
    while buf.len() < header_end + content_length {
        let Ok(n) = stream.read(&mut tmp).await else {
            return None;
        };
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
    }
    let mut body = buf.split_off(header_end);
    body.truncate(content_length);
    Some((head, body))
}

/// Write one JSON response with `status`, such as `"200 OK"`, and close the
/// connection.
pub async fn write_json_response(stream: &mut TcpStream, status: &str, body: &str) {
    let resp = format!(
        "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len(),
    );
    let _ = stream.write_all(resp.as_bytes()).await;
    let _ = stream.shutdown().await;
}
