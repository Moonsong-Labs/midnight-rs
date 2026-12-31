//! The generation-free half of a replay: the indexer's subscription
//! messages, the reconnect policy that every replay loop and the latest-block
//! query follow, the loop that reads the zswap and Dust streams for a
//! generation to apply, and the unshielded replay, whose events are JSON in
//! every ledger generation.

use hex::FromHex;
use midnight_indexer_client::{BlockOffset, IndexerEndpoint, IndexerError, SubscriptionClient};
use midnight_types::build::{SpentUtxoKey, TrackedUtxo};
use midnight_types::{HashOutput, UnshieldedTokenType};
use serde::Deserialize;
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use crate::generation::{Generation, require_ledger_9_parameters};
use crate::{SyncProgress, WalletError};

// ---------------------------------------------------------------------------
// Subscription event types — internal to the sync loop.
//
// These shapes mirror the indexer's GraphQL subscription responses and exist
// to deserialize them. They are not part of the user-facing wallet API: sync
// is `MidnightProvider`'s job, and consumers see only its `SyncProgress`.
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LedgerEventMessage {
    id: i64,
    raw: String,
    max_id: i64,
}

/// Response envelope for the zswapLedgerEvents and dustLedgerEvents
/// subscriptions.
#[derive(Debug, Clone, Deserialize)]
struct LedgerEventEnvelope {
    // A stream's query asks for its own field only, so taking either name
    // lets no other stream's events in.
    #[serde(rename = "zswapLedgerEvents", alias = "dustLedgerEvents")]
    events: LedgerEventMessage,
}

/// Response type for unshielded transaction subscription events.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct UnshieldedTxEvent {
    pub unshielded_transactions: UnshieldedTxPayload,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "__typename")]
pub(crate) enum UnshieldedTxPayload {
    UnshieldedTransaction(UnshieldedTxData),
    UnshieldedTransactionsProgress(UnshieldedTxProgress),
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct UnshieldedTxData {
    pub transaction: Option<UnshieldedTxRef>,
    #[serde(default)]
    pub created_utxos: Vec<SubscriptionUtxo>,
    #[serde(default)]
    pub spent_utxos: Vec<SubscriptionUtxo>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct UnshieldedTxRef {
    #[serde(default)]
    pub id: Option<i64>,
    #[serde(default)]
    pub block: Option<SubscriptionBlock>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct SubscriptionBlock {
    pub height: i64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SubscriptionUtxo {
    pub owner: String,
    pub token_type: String,
    pub value: String,
    pub intent_hash: String,
    pub output_index: i64,
    #[serde(default)]
    pub ctime: Option<i64>,
    #[serde(default)]
    pub registered_for_dust_generation: Option<bool>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct UnshieldedTxProgress {
    pub highest_transaction_id: i64,
}

/// Where a ledger-event replay asks its subscription to start.
///
/// The first attempt asks for the last event already applied, not the next
/// one. The indexer answers at once with that event and its `max_id`, which
/// says whether anything newer exists, and [`already_read`] drops the event
/// itself. Asking for the next one leaves the stream silent at the tip, which
/// the replay reads as a stall. A reconnect mid-replay has events waiting, so
/// it resumes from the next one.
fn resume_id(read_this_replay: u64, last_id: i64) -> i64 {
    if read_this_replay > 0 {
        last_id + 1
    } else {
        last_id
    }
}

fn last_applied_before(start_id: i64) -> i64 {
    start_id.saturating_sub(1).max(0)
}

// ---------------------------------------------------------------------------
// Reconnect policy for the replay loops.
//
// The indexer client bounds transport liveness (connect/handshake timeout,
// keepalive ping, idle timeout — see `midnight_indexer_client::subscription`)
// and surfaces connection failures and the indexer's own server errors as
// retryable errors. The replay loops own the recovery: on a retryable failure
// they re-subscribe from the event after the last one they read, with bounded
// exponential backoff. Only a new event resets the retry counter. So the bound
// applies to *consecutive failures without a new event*, not the whole
// (potentially hours-long) initial sync. A deduped re-delivery does not reset
// it, and neither does a progress update: the indexer sends one at the start
// of each connection, also when each of its transaction queries fails.
// ---------------------------------------------------------------------------

/// Maximum consecutive retryable failures before a replay loop gives up.
/// With the initial attempt this allows up to 5 connection attempts.
const RECONNECT_MAX_RETRIES: u32 = 4;

/// Base delay of the reconnect backoff; doubles per consecutive retry:
/// 250ms, 500ms, 1s, 2s.
const RECONNECT_BASE_DELAY: std::time::Duration = std::time::Duration::from_millis(250);

/// Backoff delay before retry number `retry` (1-based).
fn reconnect_delay(retry: u32) -> std::time::Duration {
    RECONNECT_BASE_DELAY * 2u32.saturating_pow(retry.saturating_sub(1))
}

/// How long a replay loop waits for its next message before it gives up.
///
/// An indexer answers each subscribe at once: a ledger-event stream with the
/// event that [`resume_id`] names, and the unshielded stream with a progress
/// update. So silence is a stall and never the tip. The bound sits above the
/// client's transport keepalive, which errors out a dead socket on its own
/// (see `midnight_indexer_client::subscription`). A loop that reaches it has a
/// live socket and a server that sends nothing.
const EVENT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Whether an incoming event id was already read and must be skipped.
///
/// Guards resumption: after a mid-replay reconnect (or when resuming from a
/// persisted cursor) the server may re-deliver events at or below our
/// cursor; applying them again would corrupt state (double-counted UTXOs,
/// re-applied ledger events). `last_id` is only meaningful as a cursor once
/// we read something this session (`read_any`) or the caller asked to start
/// past the beginning (`start_id > 0`, where `last_id` was initialized to
/// `start_id - 1`). The remaining case, a fresh sync from id 0, must not skip
/// a genuine first event with id 0.
fn already_read(msg_id: i64, last_id: i64, start_id: i64, read_any: bool) -> bool {
    (read_any || start_id > 0) && msg_id <= last_id
}

/// Per-connection event order check for the replay loops.
///
/// `conn_high` is the highest event id the *current* subscription
/// connection has delivered so far (`None` until its first event); the
/// loops reset it on every (re)connect. The indexer delivers events in
/// ascending id order within one subscription, so a fresh connection may
/// legally start at the cursor + 1 or re-deliver ids at or below the
/// cross-connection read cursor (which [`already_read`] then skips),
/// but once a connection has delivered an id, anything lower from the same
/// connection means the stream is corrupt or hostile, including an id at
/// or below the cursor arriving after the connection already advanced past
/// it. Forward gaps are not flagged: filtered streams (unshielded) have
/// inherent gaps, and a withholding indexer is undetectable here anyway
/// (see the crate-level trust model docs).
///
/// Returns the high-water id the message regressed below, for error
/// reporting.
fn order_regression(msg_id: i64, conn_high: Option<i64>) -> Option<i64> {
    conn_high.filter(|&high| msg_id < high)
}

/// The indexer's latest block.
///
/// The query retries as [`block_at`] does.
pub(crate) async fn latest_block(
    indexer: &IndexerEndpoint,
) -> Result<midnight_indexer_client::Block, WalletError> {
    info!("fetching latest block from indexer");
    block_at(indexer, None)
        .await?
        .ok_or_else(|| WalletError::Sync("no blocks available from indexer".into()))
}

/// The indexer's block at `offset`, or its latest block when `offset` is
/// `None`. `None` when the indexer has no such block.
///
/// The query retries on the replay loops' reconnect bound and backoff, so a
/// sync or a resync survives the same brief indexer outage as its event
/// streams.
pub(crate) async fn block_at(
    indexer: &IndexerEndpoint,
    offset: Option<BlockOffset>,
) -> Result<Option<midnight_indexer_client::Block>, WalletError> {
    let request = if offset.is_some() {
        "block"
    } else {
        "latest block"
    };
    let indexer_client = midnight_indexer_client::IndexerClient::new(indexer.clone())
        .map_err(|e| gave_up(request, e))?;
    let mut retries = 0;
    loop {
        match indexer_client.get_block(offset.clone()).await {
            Ok(block) => return Ok(block),
            Err(e) if e.is_retryable() && retries < RECONNECT_MAX_RETRIES => {
                retries += 1;
                warn!(request, retries, error = %with_causes(&e), "indexer query failed, retrying");
                tokio::time::sleep(reconnect_delay(retries)).await;
            }
            Err(e) => return Err(gave_up(request, e)),
        }
    }
}

/// Refuse `block` unless it runs ledger 9, from the tag of the ledger
/// parameters that the indexer serves on it.
///
/// # Errors
///
/// [`WalletError::UnknownLedger`] that names the tag, for example on a chain
/// that runs ledger 8.
pub(crate) fn require_ledger_9(block: &midnight_indexer_client::Block) -> Result<(), WalletError> {
    require_ledger_9_parameters(&encoded_ledger_parameters(block)?)
}

/// The encoded ledger parameters that the indexer serves on `block`.
pub(crate) fn encoded_ledger_parameters(
    block: &midnight_indexer_client::Block,
) -> Result<Vec<u8>, WalletError> {
    let params_hex = block
        .ledger_parameters
        .as_deref()
        .ok_or_else(|| WalletError::Sync("latest block has no ledger_parameters".into()))?;
    hex::decode(params_hex).map_err(|e| WalletError::Sync(format!("decode ledger params hex: {e}")))
}

fn gave_up(request: &'static str, error: IndexerError) -> WalletError {
    warn!(request, error = %with_causes(&error), "giving up on the indexer");
    WalletError::Indexer {
        retryable: error.is_retryable(),
        source: Box::new(error),
    }
}

/// `error` with the causes its own message leaves out, such as the
/// "Connection refused" under a failed HTTP request.
fn with_causes(error: &dyn std::error::Error) -> String {
    let mut message = error.to_string();
    let mut cause = error.source();
    while let Some(c) = cause {
        let text = c.to_string();
        if !message.ends_with(&text) {
            message.push_str(": ");
            message.push_str(&text);
        }
        cause = c.source();
    }
    message
}

/// One of the two ledger-event streams that [`replay_ledger_events`] reads.
#[derive(Debug, Clone, Copy)]
pub(crate) enum LedgerStream {
    Zswap,
    Dust,
}

impl LedgerStream {
    /// The name that logs and errors give the stream.
    fn kind(self) -> &'static str {
        match self {
            Self::Zswap => "zswap",
            Self::Dust => "dust",
        }
    }

    fn query(self) -> &'static str {
        use midnight_indexer_client::subscription::queries::{
            DUST_LEDGER_EVENTS_SUBSCRIPTION, ZSWAP_LEDGER_EVENTS_SUBSCRIPTION,
        };
        match self {
            Self::Zswap => ZSWAP_LEDGER_EVENTS_SUBSCRIPTION,
            Self::Dust => DUST_LEDGER_EVENTS_SUBSCRIPTION,
        }
    }

    fn events(self, current: i64, max: i64) -> SyncProgress {
        match self {
            Self::Zswap => SyncProgress::ZswapEvents { current, max },
            Self::Dust => SyncProgress::DustEvents { current, max },
        }
    }

    fn complete(self, events: u64) -> SyncProgress {
        match self {
            Self::Zswap => SyncProgress::ZswapComplete { events },
            Self::Dust => SyncProgress::DustComplete { events },
        }
    }
}

/// Events between two progress reports of a ledger-event replay.
const PROGRESS_INTERVAL: u64 = 10_000;

/// The most events that a ledger-event replay hands to one `apply` call.
///
/// The ledger rehashes its Merkle trees once per `replay_events` call, so the
/// events of one call share the upper levels of their paths. A call cannot
/// yield, so this size also bounds how long a replay holds its thread.
const REPLAY_BATCH: usize = 256;

/// An event that a ledger-event replay read, in its encoding.
pub(crate) struct EncodedEvent {
    /// The indexer's id of the event.
    pub id: i64,
    /// The tagged encoding of the event.
    pub bytes: Vec<u8>,
    /// The generation that the tag of the event names.
    pub ledger: Generation,
}

/// The ids of the first and the last event of a batch.
///
/// # Panics
///
/// If `events` is empty. A replay never hands `apply` an empty batch.
pub(crate) fn id_range(events: &[EncodedEvent]) -> std::ops::RangeInclusive<i64> {
    let (Some(first), Some(last)) = (events.first(), events.last()) else {
        panic!("a ledger-event replay hands `apply` at least one event");
    };
    first.id..=last.id
}

/// Where a ledger-event replay stopped.
pub(crate) struct LedgerReplay {
    /// The id of the last event consumed.
    pub last_id: i64,
    /// Where the stream moved to a later ledger generation: the id of that
    /// generation's first event, which the replay did not consume.
    pub later_ledger: Option<i64>,
}

/// Why a ledger-event replay stopped reading its stream.
enum Stop {
    /// The replay read up to the highest event id that the indexer reports.
    Tip,
    /// The indexer reports no events on the stream.
    NoEvents,
    /// The stream moves to a later generation at this event, which the
    /// replay did not consume.
    LaterLedger(i64),
}

/// Hex-decode the event a `LedgerEventMessage` carries.
fn event_bytes(msg: &LedgerEventMessage, kind: &str) -> Result<Vec<u8>, WalletError> {
    hex::decode(&msg.raw).map_err(|e| WalletError::Sync(format!("decode {kind} event hex: {e}")))
}

/// Replay `stream` from `start_id` for a wallet in the generation `ledger`.
///
/// The replay reads the new events in id order and hands them to `apply` in
/// batches of 1 to [`REPLAY_BATCH`] events. All the events of a batch are of
/// one generation, which is `ledger` or an earlier one. The replay hands an
/// event to `apply` before it reports progress on that event, before it
/// reports completion, and before it returns `Ok`. An error from `apply` ends
/// the replay with that error. The replay stops before the first event of a
/// later generation and reports it in [`LedgerReplay::later_ledger`].
pub(crate) async fn replay_ledger_events(
    sub_client: &SubscriptionClient,
    stream: LedgerStream,
    ledger: Generation,
    start_id: i64,
    progress: Option<mpsc::Sender<SyncProgress>>,
    mut apply: impl FnMut(&[EncodedEvent]) -> Result<(), WalletError>,
) -> Result<LedgerReplay, WalletError> {
    let kind = stream.kind();
    let mut last_id: i64 = last_applied_before(start_id);
    let mut count: u64 = 0;
    let mut retries: u32 = 0;
    // Outside the reconnect loop: a reconnect resumes after `last_id`, which
    // can name an event that waits here.
    let mut batch: Vec<EncodedEvent> = Vec::with_capacity(REPLAY_BATCH);

    let stop = 'reconnect: loop {
        let resume_id = resume_id(count, last_id);
        let variables = serde_json::json!({ "id": resume_id });
        let mut subscription = match sub_client
            .subscribe::<LedgerEventEnvelope>(stream.query(), variables)
            .await
        {
            Ok(s) => s,
            Err(e) if e.is_retryable() && retries < RECONNECT_MAX_RETRIES => {
                retries += 1;
                warn!(retries, error = %e, "{kind} subscribe failed, retrying");
                tokio::time::sleep(reconnect_delay(retries)).await;
                continue 'reconnect;
            }
            Err(e) => return Err(gave_up(kind, e)),
        };
        // Highest id delivered on *this* connection; see `order_regression`.
        let mut conn_high: Option<i64> = None;

        loop {
            let event = tokio::time::timeout(EVENT_TIMEOUT, subscription.next()).await;

            match event {
                Ok(Some(Ok(envelope))) => {
                    let msg = &envelope.events;

                    if let Some(prev) = order_regression(msg.id, conn_high) {
                        return Err(WalletError::EventOrder {
                            kind,
                            id: msg.id,
                            prev,
                        });
                    }
                    conn_high = Some(msg.id);

                    if msg.max_id == 0 {
                        debug!("no {kind} events on this chain");
                        break 'reconnect Stop::NoEvents;
                    }

                    if already_read(msg.id, last_id, start_id, count > 0) {
                        debug!(id = msg.id, last_id, "skipping re-delivered {kind} event");
                        if msg.id >= msg.max_id {
                            break 'reconnect Stop::Tip;
                        }
                        continue;
                    }

                    let bytes = event_bytes(msg, kind)?;
                    let event_ledger = Generation::of_event(&bytes)?;
                    if event_ledger > ledger {
                        info!(id = msg.id, ledger = ?event_ledger, "{kind} events move to a later ledger");
                        break 'reconnect Stop::LaterLedger(msg.id);
                    }
                    if batch.last().is_some_and(|last| last.ledger != event_ledger) {
                        apply(&batch)?;
                        batch.clear();
                    }
                    batch.push(EncodedEvent {
                        id: msg.id,
                        bytes,
                        ledger: event_ledger,
                    });

                    // Only a new event counts as progress for the reconnect
                    // bound; deduped re-deliveries must not reset it.
                    retries = 0;
                    last_id = msg.id;
                    count += 1;

                    let report = count.is_multiple_of(PROGRESS_INTERVAL);
                    if report || batch.len() == REPLAY_BATCH {
                        apply(&batch)?;
                        batch.clear();
                        if report {
                            info!(
                                count,
                                id = msg.id,
                                max_id = msg.max_id,
                                "{kind} replay progress"
                            );
                            let alive = send_progress(&progress, stream.events(msg.id, msg.max_id));
                            if !alive {
                                return Err(progress_cancelled(kind));
                            }
                        }
                    }

                    if msg.id >= msg.max_id {
                        break 'reconnect Stop::Tip;
                    }
                }
                Ok(Some(Err(e))) if e.is_retryable() && retries < RECONNECT_MAX_RETRIES => {
                    retries += 1;
                    warn!(retries, error = %e, "{kind} subscription dropped, reconnecting");
                    tokio::time::sleep(reconnect_delay(retries)).await;
                    continue 'reconnect;
                }
                Ok(Some(Err(e))) => return Err(gave_up(kind, e)),
                Ok(None) => {
                    // A server `complete` mid-replay: treat as a dropped
                    // connection and resume from the cursor.
                    if retries < RECONNECT_MAX_RETRIES {
                        retries += 1;
                        warn!(retries, "{kind} subscription ended early, reconnecting");
                        tokio::time::sleep(reconnect_delay(retries)).await;
                        continue 'reconnect;
                    }
                    return Err(gave_up(
                        kind,
                        IndexerError::Transport(format!(
                            "{kind} subscription ended before replay completed \
                             (after {RECONNECT_MAX_RETRIES} reconnect attempts)"
                        )),
                    ));
                }
                Err(_) => {
                    return Err(gave_up(
                        kind,
                        IndexerError::Transport(format!("timeout waiting for {kind} events")),
                    ));
                }
            }
        }
    };

    if !batch.is_empty() {
        apply(&batch)?;
    }
    let later_ledger = match stop {
        Stop::Tip => {
            info!(count, last_id, "{kind} replay complete");
            send_progress(&progress, stream.complete(count));
            None
        }
        Stop::NoEvents => None,
        Stop::LaterLedger(id) => Some(id),
    };
    Ok(LedgerReplay {
        last_id,
        later_ledger,
    })
}

/// Where an unshielded replay stopped.
#[derive(Debug)]
pub(crate) struct UnshieldedReplay {
    /// The address's unspent UTXOs after the replay.
    pub utxos: Vec<TrackedUtxo>,
    /// The transaction id that the next replay resumes after.
    pub last_tx_id: i64,
    /// The larger of the start height and the height of the newest block
    /// among the applied transactions.
    pub last_block_height: i64,
    /// The key of each UTXO that an applied transaction spent.
    pub spent: Vec<SpentUtxoKey>,
}

/// Replay the unshielded transactions of `address` from `start_tx_id`. The
/// replay starts from `initial_utxos` and `start_block_height`, which the
/// transactions before `start_tx_id` left.
pub(crate) async fn replay_unshielded_events(
    sub_client: &SubscriptionClient,
    address: &str,
    initial_utxos: Vec<TrackedUtxo>,
    start_tx_id: i64,
    start_block_height: i64,
    progress: Option<mpsc::Sender<SyncProgress>>,
) -> Result<UnshieldedReplay, WalletError> {
    use midnight_indexer_client::subscription::queries::UNSHIELDED_TRANSACTIONS_SUBSCRIPTION;

    let mut utxos: Vec<TrackedUtxo> = initial_utxos;
    let mut last_height = start_block_height;
    let mut last_seen_tx_id: i64 = last_applied_before(start_tx_id);
    // Keys of every spent UTXO observed during this replay, surfaced to the
    // caller so it can clear confirmed pending reservations.
    let mut spent_keys: Vec<SpentUtxoKey> = Vec::new();
    // The server merges two streams: transaction events and periodic progress
    // updates. The progress stream fires immediately (tokio interval), so the
    // first event is almost always a Progress before any transactions arrive.
    // We must wait until we've received all transactions up to the target
    // before returning. The target survives reconnects: it is a chain-side
    // high-water mark, not connection state.
    let mut target_tx_id: Option<i64> = None;
    let mut applied_txs: u64 = 0;
    let mut retries: u32 = 0;

    'reconnect: loop {
        // First attempt starts from the caller's cursor; reconnects resume
        // from the transaction after the last applied one.
        let resume_tx_id = if applied_txs > 0 {
            last_seen_tx_id + 1
        } else {
            start_tx_id
        };
        let variables = serde_json::json!({
            "address": address,
            "transactionId": resume_tx_id,
        });
        let mut subscription = match sub_client
            .subscribe::<UnshieldedTxEvent>(UNSHIELDED_TRANSACTIONS_SUBSCRIPTION, variables)
            .await
        {
            Ok(s) => s,
            Err(e) if e.is_retryable() && retries < RECONNECT_MAX_RETRIES => {
                retries += 1;
                warn!(retries, error = %e, "unshielded subscribe failed, retrying");
                tokio::time::sleep(reconnect_delay(retries)).await;
                continue 'reconnect;
            }
            Err(e) => return Err(gave_up("unshielded", e)),
        };
        // Highest tx id delivered on *this* connection; see
        // `order_regression`. Events without a transaction id cannot be
        // ordered and are exempt, like they are from dedupe.
        let mut conn_high: Option<i64> = None;

        loop {
            let event = tokio::time::timeout(EVENT_TIMEOUT, subscription.next()).await;

            match event {
                Ok(Some(Ok(ev))) => {
                    match ev.unshielded_transactions {
                        UnshieldedTxPayload::UnshieldedTransaction(tx_data) => {
                            let created = tx_data.created_utxos.len();
                            let spent = tx_data.spent_utxos.len();
                            let tx_id = tx_data.transaction.as_ref().and_then(|t| t.id);
                            debug!(tx_id, created, spent, "unshielded tx event");
                            // Dedupe re-deliveries across resumption. Events
                            // without a transaction id cannot be deduped and
                            // are applied as-is.
                            if let Some(id) = tx_id {
                                if let Some(prev) = order_regression(id, conn_high) {
                                    return Err(WalletError::EventOrder {
                                        kind: "unshielded",
                                        id,
                                        prev,
                                    });
                                }
                                conn_high = Some(id);
                                if already_read(id, last_seen_tx_id, start_tx_id, applied_txs > 0) {
                                    debug!(
                                        tx_id = id,
                                        last_seen_tx_id, "skipping re-delivered unshielded tx"
                                    );
                                    continue;
                                }
                            }
                            // Attach the event's tx id so a malformed UTXO
                            // is identifiable from the error alone.
                            let confirmed =
                                apply_unshielded_tx(&mut utxos, &tx_data).map_err(|e| match e {
                                    WalletError::MalformedUtxo {
                                        field,
                                        value,
                                        reason,
                                        tx_id: None,
                                    } => WalletError::MalformedUtxo {
                                        field,
                                        value,
                                        reason,
                                        tx_id,
                                    },
                                    other => other,
                                })?;
                            // Only an applied transaction counts as progress
                            // for the reconnect bound; deduped re-deliveries
                            // must not reset it.
                            retries = 0;
                            applied_txs += 1;
                            spent_keys.extend(confirmed);
                            if let Some(id) = tx_id {
                                last_seen_tx_id = last_seen_tx_id.max(id);
                            }
                            if let Some(ref tx_ref) = tx_data.transaction
                                && let Some(ref block) = tx_ref.block
                            {
                                last_height = last_height.max(block.height);
                            }
                            if let Some(target) = target_tx_id
                                && last_seen_tx_id >= target
                            {
                                info!(
                                    last_seen_tx_id,
                                    utxos = utxos.len(),
                                    "unshielded sync caught up"
                                );
                                send_progress(
                                    &progress,
                                    SyncProgress::UnshieldedCaughtUp { utxos: utxos.len() },
                                );
                                return Ok(UnshieldedReplay {
                                    utxos,
                                    last_tx_id: last_seen_tx_id,
                                    last_block_height: last_height,
                                    spent: spent_keys,
                                });
                            }
                        }
                        UnshieldedTxPayload::UnshieldedTransactionsProgress(prog) => {
                            let target = prog.highest_transaction_id;
                            debug!(target, last_seen_tx_id, "unshielded progress update");
                            if target == 0 || last_seen_tx_id >= target {
                                info!(
                                    target,
                                    last_seen_tx_id,
                                    utxos = utxos.len(),
                                    "unshielded sync caught up"
                                );
                                send_progress(
                                    &progress,
                                    SyncProgress::UnshieldedCaughtUp { utxos: utxos.len() },
                                );
                                return Ok(UnshieldedReplay {
                                    utxos,
                                    last_tx_id: last_seen_tx_id.max(target),
                                    last_block_height: last_height,
                                    spent: spent_keys,
                                });
                            }
                            target_tx_id = Some(target);
                        }
                    }
                }
                Ok(Some(Err(e))) if e.is_retryable() && retries < RECONNECT_MAX_RETRIES => {
                    retries += 1;
                    warn!(retries, error = %e, "unshielded subscription dropped, reconnecting");
                    tokio::time::sleep(reconnect_delay(retries)).await;
                    continue 'reconnect;
                }
                Ok(Some(Err(e))) => return Err(gave_up("unshielded", e)),
                Ok(None) => {
                    // Mid-sync stream end: treat as a dropped connection and
                    // resume from the cursor.
                    if retries < RECONNECT_MAX_RETRIES {
                        retries += 1;
                        warn!(retries, "unshielded subscription ended early, reconnecting");
                        tokio::time::sleep(reconnect_delay(retries)).await;
                        continue 'reconnect;
                    }
                    return Err(gave_up(
                        "unshielded",
                        IndexerError::Transport(format!(
                            "unshielded subscription ended before sync completed \
                             (after {RECONNECT_MAX_RETRIES} reconnect attempts)"
                        )),
                    ));
                }
                Err(_) => {
                    return Err(gave_up(
                        "unshielded",
                        IndexerError::Transport("timeout waiting for unshielded sync".into()),
                    ));
                }
            }
        }
    }
}

fn parse_utxo(u: &SubscriptionUtxo) -> Result<TrackedUtxo, WalletError> {
    let malformed = |field, value, reason: &dyn std::fmt::Display| WalletError::MalformedUtxo {
        field,
        value,
        reason: reason.to_string(),
        tx_id: None,
    };
    let token_type = <[u8; 32]>::from_hex(&u.token_type)
        .map_err(|e| malformed("token_type", u.token_type.clone(), &e))?;
    let value = u
        .value
        .parse::<u128>()
        .map_err(|e| malformed("value", u.value.clone(), &e))?;
    let intent_hash = <[u8; 32]>::from_hex(&u.intent_hash)
        .map_err(|e| malformed("intent_hash", u.intent_hash.clone(), &e))?;
    let output_index = u32::try_from(u.output_index)
        .map_err(|e| malformed("output_index", u.output_index.to_string(), &e))?;
    Ok(TrackedUtxo {
        owner: u.owner.clone(),
        token_type: UnshieldedTokenType(HashOutput(token_type)),
        value,
        intent_hash: HashOutput(intent_hash),
        output_index,
        ctime: u.ctime,
        registered_for_dust_generation: u.registered_for_dust_generation,
    })
}

/// Apply one unshielded transaction event to the tracked UTXO set,
/// all-or-nothing: every spent and created UTXO is parsed upfront, and the
/// first malformed field rejects the whole event with a typed error before
/// any mutation. An event therefore either fully applies or leaves `utxos`
/// untouched, and since the replay loops propagate the error and the sync
/// paths only commit a fully successful replay (`sync_inner` builds the
/// wallet at the end; `ResyncPlan::run` only then yields a `ResyncCommit`),
/// a malformed event never leaves partial state behind.
///
/// Returns the [`TrackedUtxo::spent_key`] of each spent UTXO, so the caller
/// can clear the reservations the event confirms.
fn apply_unshielded_tx(
    utxos: &mut Vec<TrackedUtxo>,
    tx_data: &UnshieldedTxData,
) -> Result<Vec<SpentUtxoKey>, WalletError> {
    // Parse everything upfront. If any field fails to parse the UTXO vec is
    // left untouched so retries cannot produce duplicates.
    let spent: Vec<TrackedUtxo> = tx_data
        .spent_utxos
        .iter()
        .map(parse_utxo)
        .collect::<Result<_, _>>()?;
    let created: Vec<TrackedUtxo> = tx_data
        .created_utxos
        .iter()
        .map(parse_utxo)
        .collect::<Result<_, _>>()?;

    let spent_keys: Vec<SpentUtxoKey> = spent.iter().map(TrackedUtxo::spent_key).collect();
    utxos.retain(|u| !spent_keys.contains(&u.spent_key()));
    utxos.extend(created);

    Ok(spent_keys)
}

/// Forward a progress event to the optional progress channel.
///
/// Progress is lossy by design: on a **full** channel the message is dropped
/// (a slow consumer only needs a recent sample, not every tick) and the
/// return value is `true`. A **closed** channel — the receiver was dropped —
/// is different: nobody will ever consume progress again, which on the
/// streaming sync path means the consumer abandoned the sync. Returns
/// `false` so replay loops can stop early instead of feeding a dead channel;
/// the two `try_send` failure modes must never be conflated.
pub(crate) fn send_progress(tx: &Option<mpsc::Sender<SyncProgress>>, msg: SyncProgress) -> bool {
    let Some(tx) = tx else { return true };
    match tx.try_send(msg) {
        Ok(()) | Err(mpsc::error::TrySendError::Full(_)) => true,
        Err(mpsc::error::TrySendError::Closed(_)) => false,
    }
}

/// The error a replay loop returns when [`send_progress`] reports a dropped
/// receiver mid-replay.
pub(crate) fn progress_cancelled(kind: &str) -> WalletError {
    WalletError::Sync(format!(
        "{kind} replay cancelled: progress receiver dropped"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use midnight_indexer_client::testutil::{bind, read_http_request, write_json_response};

    #[tokio::test]
    async fn the_latest_block_stops_at_an_answer_or_at_the_bound() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        // `None` drops every connection unanswered.
        let cases = [
            (
                Some(r#"{"errors":[{"message":"no such field"}]}"#),
                1,
                false,
            ),
            (None, 1 + RECONNECT_MAX_RETRIES as usize, true),
        ];
        for (answer, expected, retryable) in cases {
            let (listener, url) = bind().await;
            let connections = Arc::new(AtomicUsize::new(0));
            let server_connections = Arc::clone(&connections);
            let server = tokio::spawn(async move {
                loop {
                    let (mut stream, _) = listener.accept().await.unwrap();
                    server_connections.fetch_add(1, Ordering::SeqCst);
                    if let Some(body) = answer
                        && read_http_request(&mut stream).await.is_some()
                    {
                        write_json_response(&mut stream, "200 OK", body).await;
                    }
                }
            });
            let indexer = IndexerEndpoint::new(url);
            let fetch =
                tokio::time::timeout(std::time::Duration::from_secs(30), latest_block(&indexer));
            let err = fetch
                .await
                .expect("the fetch gives up")
                .expect_err("no connection serves a block");
            server.abort();
            assert!(
                matches!(&err, WalletError::Indexer { retryable: r, .. } if *r == retryable),
                "answer: {answer:?}, got: {err:?}"
            );
            assert_eq!(
                connections.load(Ordering::SeqCst),
                expected,
                "answer: {answer:?}"
            );
        }
    }

    /// A NIGHT UTXO of value 1 from a transaction whose intent hash repeats
    /// the byte `intent_hash`.
    fn sub_utxo(intent_hash: u8, output_index: i64) -> SubscriptionUtxo {
        SubscriptionUtxo {
            owner: "owner".into(),
            token_type: "00".repeat(32),
            value: "1".into(),
            intent_hash: hex::encode([intent_hash; 32]),
            output_index,
            ctime: None,
            registered_for_dust_generation: None,
        }
    }

    /// A reservation names an input, so only the spent side of an event can
    /// confirm one.
    #[test]
    fn apply_unshielded_tx_reports_the_spent_keys_only() {
        let tx_data = UnshieldedTxData {
            transaction: None,
            created_utxos: vec![sub_utxo(0xcc, 0)],
            spent_utxos: vec![sub_utxo(0xab, 2)],
        };

        assert_eq!(
            apply_unshielded_tx(&mut Vec::new(), &tx_data).unwrap(),
            vec![SpentUtxoKey {
                intent_hash: HashOutput([0xab; 32]),
                output_index: 2,
            }]
        );
    }

    #[test]
    fn send_progress_is_lossy_on_full_but_reports_closed() {
        let (tx, mut rx) = mpsc::channel(1);
        let tx = Some(tx);

        // Fills the buffer.
        assert!(send_progress(
            &tx,
            SyncProgress::ZswapComplete { events: 1 }
        ));
        // Full channel: message dropped, but the receiver is alive.
        assert!(send_progress(
            &tx,
            SyncProgress::ZswapComplete { events: 2 }
        ));
        assert!(rx.try_recv().is_ok());
        assert!(
            rx.try_recv().is_err(),
            "second message must have been dropped"
        );

        // Closed channel: must be reported so replay loops can stop.
        drop(rx);
        assert!(!send_progress(
            &tx,
            SyncProgress::ZswapComplete { events: 3 }
        ));

        // No channel at all: nothing to report.
        assert!(send_progress(
            &None,
            SyncProgress::ZswapComplete { events: 4 }
        ));
    }

    #[test]
    fn reconnect_delay_doubles_from_base() {
        assert_eq!(reconnect_delay(1).as_millis(), 250);
        assert_eq!(reconnect_delay(2).as_millis(), 500);
        assert_eq!(reconnect_delay(3).as_millis(), 1000);
        assert_eq!(reconnect_delay(4).as_millis(), 2000);
    }

    /// Every UTXO field is parsed before the event touches the tracked set.
    /// A field that falls back to a default, or an index cast with `as`,
    /// applies a UTXO that the balance and the builds then read wrong.
    #[test]
    fn apply_unshielded_tx_is_all_or_nothing_on_malformed_field() {
        type Corrupt = fn(&mut SubscriptionUtxo);
        let rows: [(&str, &str, Corrupt); 4] = [
            ("value", "not-a-number", |u| u.value = "not-a-number".into()),
            ("token_type", "zz", |u| u.token_type = "zz".into()),
            ("intent_hash", "abcd", |u| u.intent_hash = "abcd".into()),
            ("output_index", "-1", |u| u.output_index = -1),
        ];
        for (field, raw, corrupt) in rows {
            let mut utxos = vec![TrackedUtxo {
                owner: "owner".into(),
                token_type: midnight_types::NIGHT,
                value: 1,
                intent_hash: HashOutput([0xaa; 32]),
                output_index: 0,
                ctime: None,
                registered_for_dust_generation: None,
            }];

            // One parseable created UTXO, then a malformed one, and a spent
            // entry matching the tracked UTXO. The malformed field must
            // reject the whole event: no removal, no insertion.
            let mut malformed = sub_utxo(0xcc, 0);
            corrupt(&mut malformed);
            let tx_data = UnshieldedTxData {
                transaction: None,
                created_utxos: vec![sub_utxo(0xbb, 0), malformed],
                spent_utxos: vec![sub_utxo(0xaa, 0)],
            };

            let Err(err) = apply_unshielded_tx(&mut utxos, &tx_data) else {
                panic!("{field}: a malformed field must reject the event");
            };
            assert!(
                matches!(
                    &err,
                    WalletError::MalformedUtxo { field: f, value, .. }
                        if *f == field && value == raw
                ),
                "{field}: got {err:?}"
            );
            assert_eq!(
                utxos.len(),
                1,
                "{field}: event must not be partially applied"
            );
            assert_eq!(utxos[0].intent_hash, HashOutput([0xaa; 32]), "{field}");
        }
    }

    /// Mock-WebSocket-server tests for the replay loops' reconnect, resume,
    /// and dedupe behavior. Most drive `replay_unshielded_events`, whose
    /// events are plain JSON. `replay_ledger_events` shares the same
    /// retry and dedupe helpers. The mock server
    /// itself lives in `midnight_indexer_client::testutil` (behind the
    /// `test-util` feature) and is shared with the indexer-client and
    /// provider test suites.
    mod reconnect_ws {
        use midnight_helpers::{DefaultDB, Tagged, ledger_8};
        use midnight_indexer_client::testutil::{
            accept_subscriber, bind, ledger_event, next_json, send_json, send_next,
            subscription_variable, unshielded_progress,
        };
        use serde_json::json;

        use super::*;

        fn tx_event(id: i64, value: u64) -> serde_json::Value {
            json!({
                "unshieldedTransactions": {
                    "__typename": "UnshieldedTransaction",
                    "transaction": {"id": id, "block": {"height": id * 10}},
                    "createdUtxos": [{
                        "owner": "addr",
                        "tokenType": "00".repeat(32),
                        "value": value.to_string(),
                        "intentHash": format!("{id:064x}"),
                        "outputIndex": 0,
                    }],
                    "spentUtxos": [],
                }
            })
        }

        #[tokio::test]
        async fn unshielded_replay_resumes_after_drop_and_dedupes() {
            let (listener, url) = bind().await;
            let server = tokio::spawn(async move {
                // Connection 1: announce target 3, deliver txs 1 and 2, then
                // drop the socket without a close handshake.
                let (mut ws, sub) = accept_subscriber(&listener).await;
                assert_eq!(subscription_variable(&sub, "transactionId"), 0);
                assert_eq!(sub["payload"]["variables"]["address"], "addr");
                send_next(&mut ws, &sub, unshielded_progress(3)).await;
                send_next(&mut ws, &sub, tx_event(1, 100)).await;
                send_next(&mut ws, &sub, tx_event(2, 200)).await;
                drop(ws);

                // Connection 2: the client must resume from the cursor.
                // Re-deliver tx 1 and tx 2, below and at the cursor, which
                // the client must skip, then deliver tx 3 to complete the
                // sync.
                let (mut ws, sub) = accept_subscriber(&listener).await;
                assert_eq!(
                    subscription_variable(&sub, "transactionId"),
                    3,
                    "resume from last_id + 1"
                );
                send_next(&mut ws, &sub, tx_event(1, 100)).await;
                send_next(&mut ws, &sub, tx_event(2, 200)).await;
                send_next(&mut ws, &sub, tx_event(3, 300)).await;
                while next_json(&mut ws).await.is_some() {}
            });

            let sub_client = SubscriptionClient::new(&url);
            let replay = replay_unshielded_events(&sub_client, "addr", Vec::new(), 0, 0, None)
                .await
                .expect("sync must succeed across the reconnect");

            let values: Vec<u128> = replay.utxos.iter().map(|u| u.value).collect();
            assert_eq!(values, vec![100, 200, 300], "a re-delivered tx re-applied?");
            assert_eq!(replay.last_tx_id, 3);
            assert_eq!(replay.last_block_height, 30);

            server.await.unwrap();
        }

        /// A stream that ends before the replay reaches the highest event id
        /// is a dropped connection, with or without a `complete`. A resume
        /// that reads the end as the tip misses the events that the indexer
        /// holds.
        #[tokio::test]
        async fn a_resume_whose_stream_ends_with_no_event_reconnects() {
            let (listener, url) = bind().await;
            let raw = hex::encode(b"midnight:event[v14]:");
            let server = tokio::spawn(async move {
                let (mut ws, _sub) = accept_subscriber(&listener).await;
                ws.close(None).await.unwrap();
                while next_json(&mut ws).await.is_some() {}

                let (mut ws, sub) = accept_subscriber(&listener).await;
                let complete = json!({ "id": sub["id"], "type": "complete" });
                send_json(&mut ws, &complete).await;
                while next_json(&mut ws).await.is_some() {}

                let (mut ws, sub) = accept_subscriber(&listener).await;
                assert_eq!(subscription_variable(&sub, "id"), 4);
                send_next(&mut ws, &sub, ledger_event("zswapLedgerEvents", 5, &raw, 5)).await;
                while next_json(&mut ws).await.is_some() {}
            });

            let mut applied = Vec::new();
            replay_ledger_events(
                &SubscriptionClient::new(&url),
                LedgerStream::Zswap,
                Generation::V9,
                5,
                None,
                |events| {
                    applied.extend(events.iter().map(|e| e.id));
                    Ok(())
                },
            )
            .await
            .expect("the resume must reconnect and finish");
            assert_eq!(
                applied,
                [5],
                "the resume must apply the event of the last connection"
            );

            server.await.unwrap();
        }

        /// An indexer that accepts a subscribe and sends nothing has stalled.
        /// A resume that reads the silence as the tip ends with success and
        /// old coins.
        #[tokio::test]
        async fn a_resume_fails_when_the_indexer_sends_nothing() {
            let (listener, url) = bind().await;
            let server = tokio::spawn(async move {
                let (mut first, _) = accept_subscriber(&listener).await;
                let (mut second, _) = accept_subscriber(&listener).await;
                // Both replays now wait for a message, so the paused clock
                // jumps to the next timer.
                tokio::time::pause();
                tokio::join!(
                    async { while next_json(&mut first).await.is_some() {} },
                    async { while next_json(&mut second).await.is_some() {} },
                );
            });

            // The keepalive of the client ends a dead socket before the replay
            // gives up. This socket is live, and only the events are missing.
            let hour = std::time::Duration::from_secs(60 * 60);
            let sub_client = SubscriptionClient::new(&url).with_keepalive(hour, hour);
            let (ledger, unshielded) = tokio::join!(
                replay_ledger_events(
                    &sub_client,
                    LedgerStream::Dust,
                    Generation::V9,
                    5,
                    None,
                    |_| Ok(()),
                ),
                replay_unshielded_events(&sub_client, "addr", Vec::new(), 5, 50, None),
            );
            server.abort();
            for err in [ledger.err(), unshielded.err()] {
                assert!(
                    matches!(
                        &err,
                        Some(WalletError::Indexer {
                            retryable: true,
                            ..
                        })
                    ),
                    "got: {err:?}"
                );
            }
        }

        /// A reconnect resumes after the last event read, which can still
        /// wait in the batch. A batch per connection loses the events of a
        /// dropped one while the cursor moves past them. The stream also
        /// crosses from ledger 8 to ledger 9, and each call must hold the
        /// events of one generation. The stream is longer than one batch.
        #[tokio::test]
        async fn a_replay_applies_each_event_once_in_batches_of_one_generation() {
            let last = REPLAY_BATCH as i64 + 2;
            let tagged = |tag: &str| hex::encode(format!("midnight:{tag}:"));
            let ledger_8 = tagged(&ledger_8::Event::<DefaultDB>::tag());
            let ledger_9 = tagged(&midnight_helpers::Event::<DefaultDB>::tag());
            let (listener, url) = bind().await;
            let server = tokio::spawn(async move {
                let raw = |id: i64| if id == 1 { &ledger_8 } else { &ledger_9 };
                let (mut ws, sub) = accept_subscriber(&listener).await;
                for id in 1..=3 {
                    let message = ledger_event("dustLedgerEvents", id, raw(id), last);
                    send_next(&mut ws, &sub, message).await;
                }
                drop(ws);

                let (mut ws, sub) = accept_subscriber(&listener).await;
                assert_eq!(subscription_variable(&sub, "id"), 4);
                for id in 3..=last {
                    let message = ledger_event("dustLedgerEvents", id, raw(id), last);
                    send_next(&mut ws, &sub, message).await;
                }
                while next_json(&mut ws).await.is_some() {}
            });

            let mut calls: Vec<Vec<(i64, Generation)>> = Vec::new();
            replay_ledger_events(
                &SubscriptionClient::new(&url),
                LedgerStream::Dust,
                Generation::V9,
                0,
                None,
                |events| {
                    calls.push(events.iter().map(|e| (e.id, e.ledger)).collect());
                    Ok(())
                },
            )
            .await
            .expect("the replay survives the drop");
            server.await.unwrap();

            let applied: Vec<i64> = calls.iter().flatten().map(|(id, _)| *id).collect();
            assert_eq!(applied, (1..=last).collect::<Vec<_>>(), "calls {calls:?}");
            assert!(
                calls
                    .iter()
                    .all(|call| call.iter().all(|(_, ledger)| *ledger == call[0].1)),
                "a call holds events of two generations: {calls:?}"
            );
            assert!(
                calls
                    .iter()
                    .all(|call| (1..=REPLAY_BATCH).contains(&call.len())),
                "a call holds no event or more than one batch: {calls:?}"
            );
            assert!(
                calls.len() < applied.len(),
                "the ledger must get the events in batches: {calls:?}"
            );
        }

        /// A resume with no new transaction for the address must keep the
        /// wallet's height, or the commit writes 0 into the snapshot.
        #[tokio::test]
        async fn unshielded_replay_keeps_the_start_height_when_nothing_is_new() {
            let (listener, url) = bind().await;
            let server = tokio::spawn(async move {
                let (mut ws, sub) = accept_subscriber(&listener).await;
                assert_eq!(subscription_variable(&sub, "transactionId"), 5);
                send_next(&mut ws, &sub, unshielded_progress(4)).await;
                while next_json(&mut ws).await.is_some() {}
            });

            let sub_client = SubscriptionClient::new(&url);
            let replay = replay_unshielded_events(&sub_client, "addr", Vec::new(), 5, 50, None)
                .await
                .expect("a resume at the tip must succeed");
            assert_eq!(replay.last_tx_id, 4);
            assert_eq!(replay.last_block_height, 50);

            server.await.unwrap();
        }

        #[tokio::test]
        async fn unshielded_replay_fails_after_max_consecutive_failures() {
            use std::sync::Arc;
            use std::sync::atomic::{AtomicUsize, Ordering};

            let (listener, url) = bind().await;
            let connections = Arc::new(AtomicUsize::new(0));
            let server_connections = Arc::clone(&connections);
            let server = tokio::spawn(async move {
                loop {
                    let (mut ws, sub) = accept_subscriber(&listener).await;
                    server_connections.fetch_add(1, Ordering::SeqCst);
                    send_json(&mut ws, &json!({"type": "complete", "id": sub["id"]})).await;
                    while next_json(&mut ws).await.is_some() {}
                }
            });

            let sub_client = SubscriptionClient::new(&url);
            let err = tokio::time::timeout(
                std::time::Duration::from_secs(30),
                replay_unshielded_events(&sub_client, "addr", Vec::new(), 0, 0, None),
            )
            .await
            .expect("the replay gives up")
            .expect_err("a completed subscription mid-replay is not a finished sync");
            server.abort();
            assert!(
                matches!(&err, WalletError::Indexer { retryable, .. } if *retryable),
                "got: {err:?}"
            );
            assert_eq!(
                connections.load(Ordering::SeqCst),
                1 + RECONNECT_MAX_RETRIES as usize
            );
        }

        #[tokio::test]
        async fn unshielded_replay_duplicate_only_redeliveries_exhaust_the_bound() {
            use std::sync::Arc;
            use std::sync::atomic::{AtomicUsize, Ordering};

            let (listener, url) = bind().await;
            let connections = Arc::new(AtomicUsize::new(0));
            let server_connections = Arc::clone(&connections);
            let server = tokio::spawn(async move {
                // Connection 1: announce target 3, deliver txs 1 and 2 (real
                // progress), then drop.
                let (mut ws, sub) = accept_subscriber(&listener).await;
                server_connections.fetch_add(1, Ordering::SeqCst);
                assert_eq!(subscription_variable(&sub, "transactionId"), 0);
                send_next(&mut ws, &sub, unshielded_progress(3)).await;
                send_next(&mut ws, &sub, tx_event(1, 100)).await;
                send_next(&mut ws, &sub, tx_event(2, 200)).await;
                drop(ws);

                // Every reconnect: re-deliver only the already-applied tx 2,
                // then drop. A deduped re-delivery is not progress, so the
                // client must exhaust the reconnect bound instead of looping
                // forever. Keep accepting so a regression (resetting the
                // counter on deduped events) shows up as extra connections.
                loop {
                    let (mut ws, sub) = accept_subscriber(&listener).await;
                    server_connections.fetch_add(1, Ordering::SeqCst);
                    assert_eq!(
                        subscription_variable(&sub, "transactionId"),
                        3,
                        "resume from last applied + 1"
                    );
                    send_next(&mut ws, &sub, tx_event(2, 200)).await;
                    drop(ws);
                }
            });

            let sub_client = SubscriptionClient::new(&url);
            let err = replay_unshielded_events(&sub_client, "addr", Vec::new(), 0, 0, None)
                .await
                .expect_err("duplicate-only re-deliveries must not reset the bound");
            assert!(
                matches!(&err, WalletError::Indexer { retryable, .. } if *retryable),
                "got: {err:?}"
            );

            server.abort();
            assert_eq!(
                connections.load(Ordering::SeqCst),
                1 + RECONNECT_MAX_RETRIES as usize,
                "client must give up after the bounded number of connections"
            );
        }

        /// The indexer sends its progress first on each connection, so a
        /// progress update that resets the bound makes this replay reconnect
        /// without end.
        #[tokio::test]
        async fn an_indexer_that_fails_after_each_progress_update_exhausts_the_bound() {
            use std::sync::Arc;
            use std::sync::atomic::{AtomicUsize, Ordering};

            let (listener, url) = bind().await;
            let connections = Arc::new(AtomicUsize::new(0));
            let server_connections = Arc::clone(&connections);
            let server = tokio::spawn(async move {
                loop {
                    let (mut ws, sub) = accept_subscriber(&listener).await;
                    server_connections.fetch_add(1, Ordering::SeqCst);
                    send_next(&mut ws, &sub, unshielded_progress(3)).await;
                    let error = json!({"errors": [{"message": "Internal Server Error"}]});
                    let message = json!({"type": "next", "id": sub["id"], "payload": error});
                    send_json(&mut ws, &message).await;
                    while next_json(&mut ws).await.is_some() {}
                }
            });

            let sub_client = SubscriptionClient::new(&url);
            let err = tokio::time::timeout(
                std::time::Duration::from_secs(15),
                replay_unshielded_events(&sub_client, "addr", Vec::new(), 0, 0, None),
            )
            .await
            .expect("the replay gives up")
            .expect_err("no connection delivers a transaction");
            server.abort();

            assert!(
                matches!(&err, WalletError::Indexer { retryable, .. } if *retryable),
                "got: {err:?}"
            );
            assert_eq!(
                connections.load(Ordering::SeqCst),
                1 + RECONNECT_MAX_RETRIES as usize
            );
        }

        #[tokio::test]
        async fn unshielded_replay_rejects_intra_connection_id_regression() {
            let (listener, url) = bind().await;
            let server = tokio::spawn(async move {
                let (mut ws, sub) = accept_subscriber(&listener).await;
                assert_eq!(subscription_variable(&sub, "transactionId"), 0);
                send_next(&mut ws, &sub, unshielded_progress(5)).await;
                send_next(&mut ws, &sub, tx_event(2, 200)).await;
                // A forward gap and a repeated id are in order on one connection.
                send_next(&mut ws, &sub, tx_event(4, 300)).await;
                send_next(&mut ws, &sub, tx_event(4, 300)).await;
                // Hostile / corrupt stream: id 1 after id 4 on the same
                // connection. Without the order check this would be
                // silently deduped; it must error instead.
                send_next(&mut ws, &sub, tx_event(1, 100)).await;
                while next_json(&mut ws).await.is_some() {}
            });

            let sub_client = SubscriptionClient::new(&url);
            let err = replay_unshielded_events(&sub_client, "addr", Vec::new(), 0, 0, None)
                .await
                .expect_err("an id regression within one connection must error");
            assert!(
                matches!(
                    err,
                    WalletError::EventOrder {
                        kind: "unshielded",
                        id: 1,
                        prev: 4,
                    }
                ),
                "got: {err:?}"
            );

            server.await.unwrap();
        }
    }
}
