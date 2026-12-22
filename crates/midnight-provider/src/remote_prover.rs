//! Remote proof-server client.
//!
//! [`RemoteProofServer`] implements the ledger's `ProofProvider` (see
//! [`crate::proving`]) by delegating ZK proving to an HTTP proof
//! server (e.g. midnightntwrk/proof-server) over its `/check`
//! and `/prove` endpoints. Each request has a deadline, and the client retries
//! a transient failure with exponential backoff before that deadline.
//!
//! The ledger's `ProofServerProvider` builds the request bodies: the
//! tagged-serialized preimage, plus the circuit's IR or keys when the server
//! has no built-in key for it. This client does not use the `ProvingProvider`
//! impl of that type. That impl prints with `println!`, opens a new HTTP client
//! for each request, and returns an untyped error for a failed status, which
//! the retry loop cannot classify.

use std::sync::Arc;
use std::time::{Duration, Instant};

use reqwest::header::RETRY_AFTER;
use tokio::sync::Semaphore;
use tracing::warn;

/// Failures this client raises itself, typed so the retry loop can tell a
/// transient outage from a permanent rejection. They travel as `anyhow::Error`
/// because that is what the ledger's `ProvingProvider` trait deals in, and are
/// recovered by downcasting.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ProofServerError {
    /// The proof server rejected the request. `status` decides whether
    /// retrying can help.
    #[error("proof server {endpoint} error ({status}): {body}")]
    Http {
        endpoint: &'static str,
        status: u16,
        /// The wait that the server asks for before a retry, from the
        /// seconds form of `Retry-After`.
        retry_after: Option<Duration>,
        body: String,
    },
    /// The server answered with a proof this SDK cannot represent.
    #[error("proof server returned an unsupported proof version: {0}")]
    UnsupportedProofVersion(String),
    /// The deadline passed while the request waited for a permit.
    #[error(
        "proof server {endpoint} request timed out while {MAX_IN_FLIGHT} other requests were in flight"
    )]
    QueueTimeout { endpoint: &'static str },
}

/// The HTTP client of one proof.
///
/// It follows no redirect, so a 3xx fails the request. The request body holds
/// the witness values, and a client that follows a 307 or 308 sends the body
/// again to the new host.
pub(crate) fn http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("an HTTP client with the default TLS setup")
}

/// POST `body` to the proof server's `endpoint` and return the response body.
///
/// The request URL is `base_url` with `endpoint` added to its path. The path
/// loses a trailing `/` first, and the query of `base_url` stays after the
/// new path.
/// `timeout` bounds the whole request, retries and the waits for a permit
/// included. Each attempt holds one of `permits` until its answer is read.
/// This function retries a transient failure (see [`is_transient`]) only
/// while the wait ends before the deadline. It retries a full queue (429) as
/// often as that allows, and another transient failure at most
/// [`MAX_RETRIES`] times. The wait is the server's `Retry-After` when it gives
/// one, and the backoff when it does not. A non-2xx status becomes
/// [`ProofServerError::Http`]. A transport failure, a timeout included,
/// passes through as a `reqwest::Error` with no URL (see
/// [`RemoteProofServer::url`]). `base_url` is the URL of a
/// [`RemoteProofServer`], which [`RemoteProofServer::new`] checked.
pub(crate) async fn post(
    http: &reqwest::Client,
    permits: &Semaphore,
    base_url: &reqwest::Url,
    endpoint: &'static str,
    body: Vec<u8>,
    timeout: Duration,
) -> Result<Vec<u8>, anyhow::Error> {
    let mut url = base_url.clone();
    let path = base_url.path();
    url.set_path(&format!(
        "{}{endpoint}",
        path.strip_suffix('/').unwrap_or(path)
    ));
    let request = http
        .post(url)
        .body(body)
        .build()
        .map_err(reqwest::Error::without_url)?;
    let deadline = Instant::now() + timeout;
    let mut backoff = INITIAL_BACKOFF;
    let mut retries = 0;
    loop {
        let attempt = request.try_clone().expect("a byte body is reusable");
        let err = match send(http, permits, attempt, endpoint, deadline).await {
            Ok(bytes) => return Ok(bytes),
            Err(err) => err,
        };
        let (wait, full_queue) = match err.downcast_ref::<ProofServerError>() {
            Some(ProofServerError::Http {
                status,
                retry_after,
                ..
            }) => (retry_after.unwrap_or(backoff), *status == 429),
            _ => (backoff, false),
        };
        let remaining = deadline.saturating_duration_since(Instant::now());
        if (retries == MAX_RETRIES && !full_queue) || !is_transient(&err) || wait >= remaining {
            return Err(err);
        }
        warn!(endpoint, ?err, retry_in = ?wait, "proof server request failed, retrying");
        tokio::time::sleep(wait).await;
        backoff = (backoff * 2).min(MAX_BACKOFF);
        if !full_queue {
            retries += 1;
        }
    }
}

/// Send `request` once, while it holds one of `permits`.
async fn send(
    http: &reqwest::Client,
    permits: &Semaphore,
    mut request: reqwest::Request,
    endpoint: &'static str,
    deadline: Instant,
) -> Result<Vec<u8>, anyhow::Error> {
    let remaining = || deadline.saturating_duration_since(Instant::now());
    let Ok(permit) = tokio::time::timeout(remaining(), permits.acquire()).await else {
        return Err(ProofServerError::QueueTimeout { endpoint }.into());
    };
    let _permit = permit.expect("the permits are never closed");
    *request.timeout_mut() = Some(remaining());
    let query = request.url().query().map(str::to_owned);
    let resp = http
        .execute(request)
        .await
        .map_err(reqwest::Error::without_url)?;
    let status = resp.status();
    if !status.is_success() {
        let retry_after = resp
            .headers()
            .get(RETRY_AFTER)
            .and_then(|value| value.to_str().ok()?.trim().parse().ok())
            .map(Duration::from_secs);
        let mut body = resp.text().await.unwrap_or_default();
        // An answer can repeat the request target, whose query can hold a credential.
        if let Some(query) = query.as_deref().filter(|query| !query.is_empty()) {
            body = body.replace(query, "<query>");
        }
        return Err(ProofServerError::Http {
            endpoint,
            status: status.as_u16(),
            retry_after,
            body,
        }
        .into());
    }
    let bytes = resp.bytes().await.map_err(reqwest::Error::without_url)?;
    Ok(bytes.to_vec())
}

/// Whether `err` is worth retrying.
///
/// Only a full job queue (429, see [`MAX_IN_FLIGHT`]), a server-side outage
/// or a transport failure is. Everything else is deterministic: a missing key,
/// a malformed request, an unsupported proof version or a decode failure
/// produces the same result on every attempt, so retrying it only delays the
/// report.
///
/// midnight-js retries 429, 500 and 503. This client also retries 502, 504 and
/// every other 5xx. A proof server behind a load balancer can answer 502 or
/// 504 while it restarts, and those are outages like any other. A gateway can
/// also answer 504 while the server still proves, and the retry then proves
/// the same preimage again.
pub(crate) fn is_transient(err: &anyhow::Error) -> bool {
    if let Some(ProofServerError::Http { status, .. }) = err.downcast_ref::<ProofServerError>() {
        return *status == 429 || (500..600).contains(status);
    }
    // Transport-level failures never reached the server, so the request may
    // still succeed once it does. `is_request` is reqwest's `Kind::Request`,
    // raised when the client fails to send (connection refused, reset, timed
    // out); a malformed URL or header is `Kind::Builder`, which none of these
    // predicates match, so a misconfigured client still fails fast.
    if let Some(req) = err.downcast_ref::<reqwest::Error>() {
        return req.is_timeout() || req.is_connect() || req.is_request();
    }
    false
}

// The deadline, the retry count and the backoff are those of midnight-js. The
// retries of a full queue and the cap of the backoff are those of the wallet
// SDK.
/// The deadline of one `/check` or `/prove` request, retries and the waits for
/// a permit included.
pub(crate) const REQUEST_TIMEOUT: Duration = Duration::from_secs(300);
/// The most retries of one request, apart from the retries of a full queue
/// (429), which only the deadline ends.
const MAX_RETRIES: u32 = 3;
/// The delay before the first retry. Each retry doubles it, up to
/// [`MAX_BACKOFF`].
const INITIAL_BACKOFF: Duration = Duration::from_secs(1);
/// The longest backoff.
const MAX_BACKOFF: Duration = Duration::from_secs(10);
/// The most requests in flight through one [`RemoteProofServer`]: the default
/// job queue of a ledger 9 proof server (`--job-capacity`). The server answers
/// 429 to a request that finds its queue full, and the ledger proves every
/// part of a transaction at once.
const MAX_IN_FLIGHT: usize = 10;

/// Proof backend that delegates proving to a remote HTTP proof server.
///
/// A failed proof unwinds `prove` with a `String` message, which a fill
/// returns as [`WalletError::Proving`](midnight_types::WalletError::Proving).
pub(crate) struct RemoteProofServer {
    /// The base URL of the server, with no fragment. Its user info and its
    /// query can hold a credential, so no log line, error or `Debug` shows
    /// them.
    pub(crate) url: reqwest::Url,
    /// One permit per request in flight. Every proof through this server
    /// shares them.
    pub(crate) permits: Arc<Semaphore>,
}

impl RemoteProofServer {
    /// A client of the proof server at `url`.
    ///
    /// # Errors
    ///
    /// A message when `url` does not parse, or when its scheme is not `http`
    /// or `https`. The message holds no part of `url`, which can hold a
    /// credential.
    pub(crate) fn new(url: &str) -> Result<Self, String> {
        let mut parsed = reqwest::Url::parse(url)
            .map_err(|e| format!("the proof server URL does not parse: {e}"))?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err("the proof server URL is not an http or https URL".into());
        }
        parsed.set_fragment(None);
        Ok(Self {
            url: parsed,
            permits: Arc::new(Semaphore::new(MAX_IN_FLIGHT)),
        })
    }
}

impl std::fmt::Debug for RemoteProofServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteProofServer")
            .field("url", &crate::provider::redact_url(self.url.as_str()))
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    use super::*;

    /// A proof server that records the target and the body of each request.
    /// It sends the answers in turn and repeats the last one, or holds each
    /// connection with no answer when `answers` is empty. It returns its URL
    /// and the recorded requests.
    async fn proof_server(answers: Vec<String>) -> (String, Arc<Mutex<Vec<(String, Vec<u8>)>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&requests);
        let answers = Arc::new(answers);
        tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                let recorded = Arc::clone(&recorded);
                let answers = Arc::clone(&answers);
                tokio::spawn(async move {
                    let request = read_request(&mut stream).await;
                    let index = {
                        let mut recorded = recorded.lock().unwrap();
                        recorded.push(request);
                        recorded.len() - 1
                    };
                    match answers.get(index).or(answers.last()) {
                        Some(answer) => stream.write_all(answer.as_bytes()).await.unwrap(),
                        None => std::future::pending().await,
                    }
                });
            }
        });
        (url, requests)
    }

    /// An HTTP/1.1 answer that closes the connection. Each of `headers` ends
    /// with `\r\n`.
    fn answer(status: &str, headers: &str, body: &str) -> String {
        format!(
            "HTTP/1.1 {status}\r\n{headers}content-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    /// POST a preimage to `/prove` of the proof server at `url`.
    async fn post_preimage(url: &str, timeout: Duration) -> Result<Vec<u8>, anyhow::Error> {
        let server = RemoteProofServer::new(url).unwrap();
        post(
            &http_client(),
            &server.permits,
            &server.url,
            "/prove",
            b"preimage".to_vec(),
            timeout,
        )
        .await
    }

    /// Read one HTTP request to its end, so that the close after the answer
    /// does not reset the connection, and return its target and its body.
    async fn read_request(stream: &mut TcpStream) -> (String, Vec<u8>) {
        let mut request = Vec::new();
        let mut chunk = [0; 4096];
        loop {
            let read = stream.read(&mut chunk).await.unwrap();
            assert_ne!(read, 0, "the client closed before the end of the request");
            request.extend_from_slice(&chunk[..read]);
            let Some(head_end) = request.windows(4).position(|w| w == b"\r\n\r\n") else {
                continue;
            };
            let head = String::from_utf8_lossy(&request[..head_end]);
            let target = head.split(' ').nth(1).unwrap().to_owned();
            let body_len: usize = head
                .to_ascii_lowercase()
                .lines()
                .find_map(|line| line.strip_prefix("content-length:"))
                .map_or(0, |len| len.trim().parse().unwrap());
            let body = head_end + 4..head_end + 4 + body_len;
            if request.len() >= body.end {
                return (target, request[body].to_vec());
            }
        }
    }

    /// A timed-out attempt leaves no time for a retry.
    #[tokio::test]
    async fn a_server_that_does_not_answer_fails_the_request_at_its_deadline() {
        let (url, requests) = proof_server(vec![]).await;

        let request = post_preimage(&url, Duration::from_millis(200));
        let err = tokio::time::timeout(Duration::from_secs(10), request)
            .await
            .expect("the deadline must end the request")
            .unwrap_err();

        assert!(
            err.downcast_ref::<reqwest::Error>()
                .is_some_and(reqwest::Error::is_timeout),
            "{err:#}"
        );
        assert_eq!(requests.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_5xx_is_retried_with_the_same_body_until_the_retries_run_out() {
        let (url, requests) = proof_server(vec![answer("503 Service Unavailable", "", "")]).await;

        let err = post_preimage(&url, Duration::from_secs(60))
            .await
            .unwrap_err();

        assert!(
            matches!(
                err.downcast_ref::<ProofServerError>(),
                Some(ProofServerError::Http { status: 503, .. })
            ),
            "{err:#}"
        );
        let attempts = MAX_RETRIES as usize + 1;
        assert_eq!(
            *requests.lock().unwrap(),
            vec![("/prove".to_owned(), b"preimage".to_vec()); attempts]
        );
    }

    /// The body is the proof preimage, which holds the witness values.
    #[tokio::test]
    async fn a_redirect_fails_the_request_and_its_target_gets_no_preimage() {
        let (target, target_requests) = proof_server(vec![answer("200 OK", "", "proof")]).await;
        let location = format!("location: {target}/prove\r\n");
        let (url, requests) =
            proof_server(vec![answer("307 Temporary Redirect", &location, "")]).await;

        let result = post_preimage(&url, Duration::from_secs(60)).await;

        assert!(target_requests.lock().unwrap().is_empty());
        let err = result.unwrap_err();
        assert!(
            matches!(
                err.downcast_ref::<ProofServerError>(),
                Some(ProofServerError::Http { status: 307, .. })
            ),
            "{err:#}"
        );
        assert_eq!(requests.lock().unwrap().len(), 1);
    }

    /// A full job queue answers 429. The deadline ends before the first
    /// backoff, so only the wait that the server asks for leaves time for the
    /// retry.
    #[tokio::test]
    async fn a_full_queue_is_retried_after_the_wait_that_the_server_asks_for() {
        let (url, requests) = proof_server(vec![
            answer("429 Too Many Requests", "retry-after: 0\r\n", ""),
            answer("200 OK", "", "proof"),
        ])
        .await;

        let proof = post_preimage(&url, INITIAL_BACKOFF / 2).await.unwrap();

        assert_eq!(proof, b"proof");
        assert_eq!(requests.lock().unwrap().len(), 2);
    }

    /// The full answers outnumber the 64 doublings of a backoff of 1 s that
    /// a `Duration` holds, so a backoff with no cap overflows.
    #[tokio::test]
    async fn a_full_queue_is_retried_past_the_retry_count_until_it_has_room() {
        let full_queue = answer("429 Too Many Requests", "retry-after: 0\r\n", "");
        let mut answers = vec![full_queue; 100];
        answers.push(answer("200 OK", "", "proof"));
        let (url, _) = proof_server(answers).await;

        let proof = post_preimage(&url, Duration::from_secs(60)).await.unwrap();

        assert_eq!(proof, b"proof");
    }

    #[tokio::test]
    async fn a_retry_after_past_the_deadline_fails_the_request_at_once() {
        let (url, requests) = proof_server(vec![answer(
            "429 Too Many Requests",
            "retry-after: 3600\r\n",
            "",
        )])
        .await;

        let request = post_preimage(&url, Duration::from_secs(60));
        let err = tokio::time::timeout(Duration::from_secs(10), request)
            .await
            .expect("the request must not wait past its deadline")
            .unwrap_err();

        assert!(
            matches!(
                err.downcast_ref::<ProofServerError>(),
                Some(ProofServerError::Http { status: 429, .. })
            ),
            "{err:#}"
        );
        assert_eq!(requests.lock().unwrap().len(), 1);
    }

    /// The first requests hold every permit, so the next one waits for a
    /// permit until its deadline and never reaches the server.
    #[tokio::test]
    async fn no_more_than_the_job_queue_of_requests_reach_the_server_at_once() {
        let (url, requests) = proof_server(vec![]).await;
        let server = RemoteProofServer::new(&url).unwrap();
        for _ in 0..MAX_IN_FLIGHT {
            let permits = Arc::clone(&server.permits);
            let url = server.url.clone();
            tokio::spawn(async move {
                let body = b"preimage".to_vec();
                let timeout = Duration::from_secs(60);
                post(&http_client(), &permits, &url, "/prove", body, timeout).await
            });
        }
        let first_requests_arrive = async {
            while requests.lock().unwrap().len() < MAX_IN_FLIGHT {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(10), first_requests_arrive)
            .await
            .expect("the first requests must reach the server");

        let http = http_client();
        let next = post(
            &http,
            &server.permits,
            &server.url,
            "/prove",
            b"preimage".to_vec(),
            Duration::from_millis(200),
        );
        let err = tokio::time::timeout(Duration::from_secs(10), next)
            .await
            .expect("the deadline must end the wait for a permit")
            .unwrap_err();

        assert!(
            matches!(
                err.downcast_ref::<ProofServerError>(),
                Some(ProofServerError::QueueTimeout { .. })
            ),
            "{err:#}"
        );
        assert_eq!(requests.lock().unwrap().len(), MAX_IN_FLIGHT);
    }

    /// A hosted proof server can take a token in the query. Without the trim,
    /// a trailing `/` of the base path gives `//prove`, which the proof server
    /// does not serve.
    #[tokio::test]
    async fn a_request_goes_to_its_endpoint_under_the_base_path_with_the_query_after_it() {
        let (url, requests) = proof_server(vec![answer("200 OK", "", "proof")]).await;
        let cases = [
            ("/proof/?token=T", "/proof/prove?token=T"),
            ("/", "/prove"),
            ("/proof", "/proof/prove"),
        ];
        for (suffix, _) in cases {
            post_preimage(&format!("{url}{suffix}"), Duration::from_secs(60))
                .await
                .unwrap();
        }

        let targets: Vec<_> = requests
            .lock()
            .unwrap()
            .iter()
            .map(|r| r.0.clone())
            .collect();
        assert_eq!(targets, cases.map(|(_, target)| target));
    }

    #[tokio::test]
    async fn a_transport_failure_shows_no_query_token() {
        let closed = TcpListener::bind("127.0.0.1:0")
            .await
            .unwrap()
            .local_addr()
            .unwrap();
        let url = format!("http://{closed}/proof?token=SECRET");

        let err = post_preimage(&url, INITIAL_BACKOFF / 2).await.unwrap_err();

        assert!(
            err.downcast_ref::<reqwest::Error>()
                .is_some_and(reqwest::Error::is_connect),
            "{err:#}"
        );
        for text in [format!("{err:#}"), format!("{err:?}")] {
            assert!(!text.contains("SECRET"), "{text}");
        }
    }

    /// A server or a gateway can copy the request target into its answer.
    #[tokio::test]
    async fn an_error_answer_that_repeats_the_request_shows_no_query_token() {
        let (url, _) = proof_server(vec![answer(
            "400 Bad Request",
            "",
            "no route for /proof/prove?token=SECRET",
        )])
        .await;

        let err = post_preimage(
            &format!("{url}/proof?token=SECRET"),
            Duration::from_secs(60),
        )
        .await
        .unwrap_err();

        let text = format!("{err:#}");
        assert!(text.contains("no route for /proof/prove"), "{text}");
        assert!(!text.contains("SECRET"), "{text}");
    }

    #[test]
    fn debug_of_a_remote_prover_shows_no_credential() {
        for url in [
            "http://alice:hunter2@localhost:6300/?token=hunter2",
            "http://alice:hunter2@localhost:99999",
            "alice:hunter2@localhost:6300",
        ] {
            let debug = format!("{:?}", crate::Prover::remote(url));

            assert!(!debug.contains("alice"), "{debug}");
            assert!(!debug.contains("hunter2"), "{debug}");
        }
    }

    #[test]
    fn a_5xx_or_429_is_transient_and_another_4xx_or_decode_failure_is_not() {
        let http = |status| {
            anyhow::Error::new(ProofServerError::Http {
                endpoint: "/prove",
                status,
                retry_after: None,
                body: String::new(),
            })
        };
        let cases = [
            (http(400), false),
            (http(404), false),
            (http(422), false),
            (http(429), true),
            (http(500), true),
            (http(502), true),
            (http(503), true),
            (anyhow::anyhow!("tagged_deserialize: unexpected tag"), false),
        ];
        for (err, transient) in cases {
            assert_eq!(is_transient(&err), transient, "{err}");
        }
    }
}
