//! Transaction submission over the node's WebSocket RPC.
//!
//! Lives on the provider because it is pure transport — rides the
//! provider's shared node connection, submits the proven tx bytes as an
//! unsigned `Midnight::send_mn_transaction` extrinsic, and returns a
//! [`PendingTx`] handle that drives the watch stream to finality.

use std::sync::Arc;

use crate::types::TransactionHash;

use midnight_types::build::{KeptReservation, Reservation, SpentInputs, SpentUtxoKey};
use midnight_types::{BlockHash, ExtrinsicHash, HashOutput};
use sha2::{Digest, Sha256};
use subxt::ext::scale_decode::DecodeAsType;
use subxt::tx::{TransactionInBlock, TransactionStatus};
use tracing::warn;

use crate::ProviderError;
use crate::node_error::{code_in, name_of};
use crate::provider::{FollowDriver, QUERY_TIMEOUT, query_within};

type AtBlock = subxt::client::OnlineClientAtBlockImpl<subxt::SubstrateConfig>;
type Status = TransactionStatus<subxt::SubstrateConfig, AtBlock>;
type InBlock = TransactionInBlock<subxt::SubstrateConfig, AtBlock>;

/// Whether a terminal status proves the transaction will never be included, so
/// the inputs it reserved can be handed back.
///
/// Only [`SubmitError::Invalid`] does. Dropped and node-error statuses leave a
/// transaction that may still be gossiped and included, so releasing on those
/// would let a later build spend the same coins, and the loser is rejected on
/// chain. Being wrong the other way costs only the TTL window.
pub(crate) fn rejection_is_definitive(err: &SubmitError) -> bool {
    matches!(err, SubmitError::Invalid { .. })
}

/// Why a transaction submission (or the wait for its inclusion) failed.
///
/// Carried by [`ProviderError::Submission`]. The variants matter because
/// they imply different recovery paths — in particular, [`Invalid`] is the
/// only definitive rejection; everything else leaves the transaction's fate
/// ambiguous and resubmitting the same inputs risks a double spend.
/// The one exception is [`VerdictFetch`]: the transaction is known to be in
/// a block, only its outcome could not be learned.
///
/// [`Invalid`]: SubmitError::Invalid
/// [`VerdictFetch`]: SubmitError::VerdictFetch
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SubmitError {
    /// The `submit_and_watch` call failed, and the node can still hold the
    /// transaction.
    ///
    /// The error does not say whether the node received the transaction.
    /// subxt's `CombinedBackend` sends it through each of its RPC backends,
    /// one after the other, until one call succeeds. This variant
    /// carries the error of the last backend. So an earlier backend can have
    /// delivered the transaction, and a transport failure can lose the node's
    /// answer.
    ///
    /// Treat the fate as unknown. Before you build again from the same inputs,
    /// make sure that the chain does not hold the transaction. You can also
    /// wait until its TTL passes. A request made
    /// [`with_ttl`](midnight_types::TransactionRequest::with_ttl) makes that
    /// wait shorter than `global_ttl`.
    #[error("submit RPC: {message}")]
    SubmitRpc { message: String },

    /// The node reported the transaction as invalid (bad nonce, signature,
    /// failed guaranteed phase, ...). This is a **definitive rejection**:
    /// the transaction will not be included. It is safe to rebuild and
    /// resubmit with fresh inputs.
    ///
    /// When the node's message carries an `InvalidTransaction::Custom` code
    /// that this build knows, the `Display` writes the name of the code before
    /// the message.
    #[error("invalid: {}{message}", match code_in(message).and_then(name_of) {
        Some(name) => format!("{name}: "),
        None => String::new(),
    })]
    Invalid { message: String },

    /// The node dropped the transaction from its pool. **Not** a definitive
    /// rejection: the transaction may already have been gossiped to peers
    /// and can still be included in a later block. Resubmitting a
    /// transaction that spends the same inputs risks a double-spend
    /// conflict — confirm the original is absent from the chain (or let its
    /// TTL expire) before rebuilding. A request made
    /// [`with_ttl`](midnight_types::TransactionRequest::with_ttl) makes that
    /// wait shorter than `global_ttl`.
    #[error("dropped: {message}")]
    Dropped { message: String },

    /// The node hit an internal error while tracking the transaction. Its
    /// fate is unknown — treat like [`Dropped`](SubmitError::Dropped):
    /// the transaction may still be included, so resubmitting the same
    /// inputs risks a double spend.
    #[error("node error: {message}")]
    NodeError { message: String },

    /// The watch subscription failed or ended before the transaction
    /// reached the awaited status (a transport/stream issue). Says nothing
    /// about the transaction itself: it stays in the node's pool and may still
    /// land. Re-query the chain instead of resubmitting.
    #[error("watch stream: {message}")]
    WatchStream { message: String },

    /// The transaction landed in a block, but fetching or decoding the
    /// extrinsic's events failed, so the verdict could not be derived. The
    /// transaction is on chain; do **not** resubmit. Re-query the chain for
    /// the extrinsic's events to learn whether it applied.
    #[error("verdict fetch: {message}")]
    VerdictFetch { message: String },
}

impl SubmitError {
    /// Map a terminal subxt watch status to the structured error it
    /// surfaces. Returns `None` for non-terminal statuses and for the two
    /// success terminals (`InBestBlock` / `InFinalizedBlock`), which the
    /// wait loop handles itself.
    fn from_terminal_status<T: subxt::Config, C>(status: &TransactionStatus<T, C>) -> Option<Self> {
        match status {
            TransactionStatus::Invalid { message } => Some(Self::Invalid {
                message: message.clone(),
            }),
            TransactionStatus::Dropped { message } => Some(Self::Dropped {
                message: message.clone(),
            }),
            TransactionStatus::Error { message } => Some(Self::NodeError {
                message: message.clone(),
            }),
            // Explicit non-terminal arms (no `_`) so a new terminal variant
            // in a future subxt bump fails to compile here instead of
            // degrading into a misleading `WatchStream` error.
            TransactionStatus::Validated
            | TransactionStatus::Broadcasted
            | TransactionStatus::NoLongerInBestBlock
            | TransactionStatus::InBestBlock(_)
            | TransactionStatus::InFinalizedBlock(_) => None,
        }
    }

    /// The watch stream itself yielded an error.
    fn watch(e: impl std::fmt::Display) -> Self {
        Self::WatchStream {
            message: e.to_string(),
        }
    }

    /// The watch stream ended without a terminal status.
    fn stream_ended(awaiting: &str) -> Self {
        Self::WatchStream {
            message: format!("stream ended before {awaiting}"),
        }
    }
}

/// Where the chain included a transaction: its block and its hashes.
///
/// [`PendingTx::get_receipt`] returns it when the chain applied the
/// transaction, and [`NotApplied`] holds it when the chain did not.
/// `block_hash` and `extrinsic_hash` come from subxt's
/// `TransactionStatus::InFinalizedBlock`.
#[derive(Debug, Clone, Copy)]
pub struct TransactionReceipt {
    /// The block that includes the transaction.
    pub block_hash: BlockHash,
    /// The hash of the extrinsic that carries the transaction. See
    /// [`PendingTx::extrinsic_hash`].
    pub extrinsic_hash: ExtrinsicHash,
    /// The Midnight transaction the extrinsic carried, the ledger's own
    /// identity for it. The chain names this hash in its `TxApplied` /
    /// `TxPartialSuccess` events, and the indexer keys transactions by it.
    pub transaction_hash: TransactionHash,
}

enum Outcome {
    Applied,
    /// `spent` lists the unshielded UTXOs that the chain spent, or is `None`
    /// when their event did not decode.
    PartialSuccess {
        spent: Option<Vec<SpentUtxoKey>>,
    },
    /// `rolled_back` is true when `System::ExtrinsicFailed` shows that the
    /// dispatch failed, which rolls back all of its writes.
    Failure {
        rolled_back: bool,
    },
}

/// Return `receipt` when the chain applied the transaction, and
/// [`NotApplied`] when it did not. Only [`Outcome::Applied`] counts as
/// applied: a partial success paid the fee, but a fallible segment did not
/// apply.
fn applied(
    receipt: TransactionReceipt,
    outcome: Outcome,
) -> Result<TransactionReceipt, NotApplied> {
    match outcome {
        Outcome::Applied => Ok(receipt),
        Outcome::PartialSuccess { .. } => Err(NotApplied::PartialSuccess(receipt)),
        Outcome::Failure { .. } => Err(NotApplied::Failure(receipt)),
    }
}

/// The inputs of `reserved` that a finalized transaction with `outcome` did
/// not spend, which the wallet can take back.
///
/// A failed dispatch rolls back, so it spent nothing. A partial success spent
/// the unshielded UTXOs of its `spent` list: the node leaves out the inputs of
/// each failed segment. The list names no shielded coin and no Dust, so those
/// stay reserved. With no list, or with no event that shows the rollback, a
/// reserved input can be spent, so all stay.
fn unspent(reserved: &SpentInputs, outcome: &Outcome) -> SpentInputs {
    match outcome {
        Outcome::Applied
        | Outcome::PartialSuccess { spent: None }
        | Outcome::Failure { rolled_back: false } => SpentInputs::default(),
        Outcome::PartialSuccess { spent: Some(spent) } => SpentInputs {
            unshielded: reserved
                .unshielded
                .iter()
                .filter(|utxo| !spent.contains(&utxo.input))
                .cloned()
                .collect(),
            ..SpentInputs::default()
        },
        Outcome::Failure { rolled_back: true } => reserved.clone(),
    }
}

/// A transaction that landed in a block, but that the chain did not apply.
///
/// [`PendingTx::get_receipt`] returns it, inside
/// [`ProviderError::NotApplied`]. The SDK reads the variant from the outcome
/// events of the transaction: for a dispatch that succeeds, the `Midnight`
/// pallet emits `TxApplied` or `TxPartialSuccess`. Each variant holds the
/// [`TransactionReceipt`], which names the transaction and the block.
#[derive(Debug, Clone, Copy, thiserror::Error)]
pub enum NotApplied {
    /// `Midnight::TxPartialSuccess`: the guaranteed phase committed
    /// (Zswap I/O, fees, signatures landed on chain), but at least one
    /// fallible segment failed and was not applied. The guaranteed phase also
    /// applied the guaranteed transcript of each contract call, with its state
    /// writes and its events.
    ///
    /// The on-chain event doesn't carry a per-segment breakdown, but the
    /// SDK's tx shapes hold one fallible segment that can fail each
    /// (a circuit call -> one contract call;
    /// `DeployBuilder` -> one deploy; maintenance -> one update; a transfer
    /// that pays NIGHT -> its unshielded payments), so within
    /// those flows `PartialSuccess` unambiguously means "my segment didn't
    /// apply". A call, or a deploy with a shielded offer, pays its Dust fee
    /// in an intent of its own, at segment `0xFEED` or at the first free
    /// segment above it. A transfer with an unshielded payment, a Dust
    /// registration, a deploy without a shielded offer or a maintenance
    /// update carries its Dust fee in its intent at segment 1. That intent
    /// also holds the unshielded payments, the registration or the contract
    /// action. A transfer with no unshielded payment has no other intent, so
    /// its segment-1 intent holds the Dust actions alone. The ledger applies
    /// all Dust spends and registrations in the guaranteed phase, before any
    /// fallible segment, so they cannot fail with the fallible part. For a
    /// transaction that merges several fallible segments, the event does not
    /// tell which of them failed.
    #[error(
        "transaction {} landed in block {} but the chain did not apply it (partial success)",
        .0.transaction_hash,
        hex::encode(.0.block_hash)
    )]
    PartialSuccess(TransactionReceipt),
    /// The dispatch errored entirely (`System::ExtrinsicFailed`). The
    /// extrinsic is in the block, but the chain applied no part of the
    /// transaction: no Zswap I/O and no fees. This is rare, because the node
    /// normally refuses a guaranteed-phase failure at submission.
    #[error(
        "transaction {} landed in block {} but the chain did not apply it (failure)",
        .0.transaction_hash,
        hex::encode(.0.block_hash)
    )]
    Failure(TransactionReceipt),
}

/// A sent transaction. [`get_receipt`](Self::get_receipt) waits for its
/// receipt.
///
/// [`MidnightProvider::send_transaction`],
/// [`MidnightProvider::send_tx_envelope`] and [`PreparedTx::send`] return it.
/// Read the hashes before the wait, because the wait consumes the handle. The
/// handle keeps the node connection of its provider open until the handle
/// drops, also after the provider drops.
///
/// [`MidnightProvider::send_transaction`]: crate::MidnightProvider::send_transaction
/// [`MidnightProvider::send_tx_envelope`]: crate::MidnightProvider::send_tx_envelope
///
/// # Errors
///
/// [`get_receipt`](Self::get_receipt) fails with
/// [`ProviderError::NotApplied`] when the transaction landed but the chain did
/// not apply it. The [`NotApplied`] variant tells a partial success from a
/// failure.
///
/// Every other failure is [`ProviderError::Submission`] carrying a
/// [`SubmitError`]; match its variants instead of parsing error text. The
/// distinction matters for recovery:
///
/// - [`SubmitError::Invalid`] — definitively rejected; safe to rebuild and
///   resubmit with fresh inputs.
/// - [`SubmitError::Dropped`] / [`SubmitError::NodeError`] — the tx may
///   still be re-included; resubmitting the same inputs risks a double
///   spend.
/// - [`SubmitError::WatchStream`] — transport/stream trouble only; the tx
///   stays in the pool and may still land.
/// - [`SubmitError::VerdictFetch`] — the tx is in a block, but its outcome
///   events could not be fetched or decoded; re-query the chain for the
///   verdict instead of resubmitting.
///
/// # Timeouts and cancellation
///
/// The SDK sets no deadline on the wait. On a node that offers the
/// `chainHead_v1` RPC methods, as the Midnight node does, the wait reads the
/// chainHead follow of the connection. The wait keeps each new block pinned
/// until the transaction is in a finalized block. When the follow stops, the
/// wait fails with [`SubmitError::WatchStream`], and the transaction can still
/// land. A node reconnect stops the follow, and so does the chainHead pin
/// limit of the node (`MAX_PINNED_BLOCKS` and `MAX_PINNED_DURATION` in
/// `sc-rpc-spec-v2`). The limit counts the blocks that open waits keep pinned.
/// A stop ends every wait of the provider.
///
/// A chain that produces no blocks keeps the wait open. Callers that need a
/// deadline should wrap the wait in [`tokio::time::timeout`]. The timeout
/// works only up to the stop of the follow:
///
/// ```rust,no_run
/// # async fn f(pending: midnight_provider::PendingTx) -> anyhow::Result<()> {
/// use std::time::Duration;
///
/// let receipt = tokio::time::timeout(Duration::from_secs(60), pending.get_receipt()).await??;
/// # Ok(())
/// # }
/// ```
///
/// Cancelling the wait future (drop, `tokio::select!`, timeout) is safe
/// and asynchronously closes the subxt subscription. It does **not**
/// retract the transaction from the mempool; the node keeps it queued
/// until it lands in a block or is dropped by the node itself.
///
/// A wait that reads [`SubmitError::Invalid`] hands the reserved inputs back
/// to the wallet before it returns (see [`PreparedTx`]).
/// [`get_receipt`](Self::get_receipt) also hands back the inputs that a
/// transaction it reads as [`NotApplied`] did not spend. A drop of the handle,
/// or of the wait before it reads a verdict, leaves the inputs reserved until
/// a sync sees the chain spend them, or until their TTL passes.
#[must_use = "a sent transaction can still fail; call `get_receipt` for its verdict"]
pub struct PendingTx {
    progress: subxt::tx::TransactionProgress<subxt::SubstrateConfig, AtBlock>,
    reservation: KeptReservation,
    transaction_hash: TransactionHash,
    _follow: Arc<FollowDriver>,
}

impl std::fmt::Debug for PendingTx {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PendingTx")
            .field("extrinsic_hash", &self.extrinsic_hash())
            .field("transaction_hash", &self.transaction_hash)
            .field("reserved", &!self.reservation.spent().is_empty())
            .finish_non_exhaustive()
    }
}

impl PendingTx {
    /// The hash of the submitted extrinsic. Format it with `{:x}` for its hex
    /// digest.
    pub fn extrinsic_hash(&self) -> ExtrinsicHash {
        self.progress.extrinsic_hash()
    }

    /// The hash of the Midnight transaction the extrinsic carries.
    ///
    /// Substrate identifies the extrinsic; the Midnight ledger identifies the
    /// transaction inside it. The latter is what an explorer shows, what the
    /// chain's own `TxApplied` event names, and what an indexer query keyed by
    /// transaction hash takes. `to_string()` gives the form those expect.
    pub fn transaction_hash(&self) -> TransactionHash {
        self.transaction_hash
    }

    /// Drive the watch stream until the transaction is in a finalized block,
    /// and return its receipt when the chain applied it there.
    ///
    /// Past finality the block can't be reorged out under honest-majority
    /// assumptions, so the verdict of this wait is final.
    ///
    /// Before it returns [`NotApplied`], the wait hands the inputs that the
    /// transaction did not spend back to the wallet:
    ///
    /// - [`NotApplied::Failure`]: all inputs, when the `System::ExtrinsicFailed`
    ///   event shows that the chain applied no part of the transaction.
    /// - [`NotApplied::PartialSuccess`]: each unshielded UTXO that the
    ///   `Midnight::UnshieldedTokens` event of the transaction does not list as
    ///   spent. The event names no shielded coin and no Dust, so those stay
    ///   reserved. The shielded coins of a failed segment stay reserved until
    ///   their TTL passes.
    ///
    /// When the `ExtrinsicFailed` event of a failure is missing, or the
    /// `UnshieldedTokens` event of a partial success does not decode, no input
    /// goes back.
    ///
    /// # Errors
    ///
    /// [`ProviderError::NotApplied`] when the chain did not apply the
    /// transaction. See the [type-level docs](PendingTx#errors) for
    /// the [`SubmitError`] kinds of the other failures and what each implies
    /// about retrying.
    pub async fn get_receipt(mut self) -> Result<TransactionReceipt, ProviderError> {
        let (receipt, outcome) = self
            .wait_for(TransactionStatus::as_finalized, "finalization")
            .await?;
        let unspent = unspent(self.reservation.spent(), &outcome);
        self.reservation.release_part(&unspent);
        Ok(applied(receipt, outcome)?)
    }

    /// Drive the watch stream until the transaction lands in the best block,
    /// and return its receipt when the chain applied it there.
    ///
    /// The verdict is provisional: a reorg can drop the block, and the
    /// transaction can land again with another verdict. So a [`NotApplied`]
    /// hands no input back.
    #[doc(hidden)]
    pub async fn best_block_receipt(mut self) -> Result<TransactionReceipt, ProviderError> {
        let (receipt, outcome) = self
            .wait_for(TransactionStatus::as_in_block, "reaching best block")
            .await?;
        Ok(applied(receipt, outcome)?)
    }

    async fn wait_for(
        &mut self,
        landed: fn(&Status) -> Option<&InBlock>,
        awaiting: &'static str,
    ) -> Result<(TransactionReceipt, Outcome), ProviderError> {
        while let Some(status) = self.progress.next().await {
            let status = status.map_err(SubmitError::watch)?;
            if let Some(err) = SubmitError::from_terminal_status(&status) {
                if rejection_is_definitive(&err) {
                    std::mem::take(&mut self.reservation).release();
                }
                return Err(err.into());
            }
            if let Some(in_block) = landed(&status) {
                return receipt_with_outcome(in_block, self.transaction_hash).await;
            }
        }
        Err(SubmitError::stream_ended(awaiting).into())
    }
}

/// The fields of a `Midnight::UnshieldedTokens` event that a release reads.
#[derive(DecodeAsType)]
#[decode_as_type(crate_path = "subxt::ext::scale_decode")]
struct UnshieldedTokens {
    spent: Vec<UtxoId>,
}

/// The identity of a UTXO in a `Midnight::UnshieldedTokens` event.
#[derive(DecodeAsType)]
#[decode_as_type(crate_path = "subxt::ext::scale_decode")]
struct UtxoId {
    intent_hash: [u8; 32],
    output_no: u32,
}

/// The unshielded UTXOs that the `Midnight::UnshieldedTokens` event `tokens`
/// lists as spent, or `None` when it does not decode.
///
/// The pallet emits no such event for a transaction that spends and creates
/// no unshielded UTXO, so an absent event gives an empty list.
fn spent_utxos(
    tokens: Option<&subxt::events::Event<'_, subxt::SubstrateConfig>>,
    transaction_hash: TransactionHash,
) -> Option<Vec<SpentUtxoKey>> {
    let Some(tokens) = tokens else {
        return Some(Vec::new());
    };
    match tokens.decode_fields_unchecked_as::<(UnshieldedTokens,)>() {
        Ok((tokens,)) => Some(
            tokens
                .spent
                .into_iter()
                .map(|utxo| SpentUtxoKey {
                    intent_hash: HashOutput(utxo.intent_hash),
                    output_index: utxo.output_no,
                })
                .collect(),
        ),
        Err(e) => {
            warn!(
                error = %e,
                %transaction_hash,
                "the UnshieldedTokens event did not decode, so the inputs stay reserved"
            );
            None
        }
    }
}

/// Fetch the extrinsic's events and derive the [`Outcome`] from the
/// `Midnight` pallet's `TxApplied` / `TxPartialSuccess` events, and from
/// `System::ExtrinsicFailed`, which a dispatch that errors emits instead.
/// Default to `Failure` when none of them is present.
async fn receipt_with_outcome(
    in_block: &InBlock,
    transaction_hash: TransactionHash,
) -> Result<(TransactionReceipt, Outcome), ProviderError> {
    let block_hash = in_block.block_hash();
    let extrinsic_hash = in_block.extrinsic_hash();
    let events = in_block
        .fetch_events()
        .await
        .map_err(|e| SubmitError::VerdictFetch {
            message: format!("fetch events: {e}"),
        })?;
    let mut outcome = Outcome::Failure { rolled_back: false };
    // The pallet emits `UnshieldedTokens` before the event of the verdict.
    let mut tokens = None;
    for ev in events.iter() {
        let ev = ev.map_err(|e| SubmitError::VerdictFetch {
            message: format!("decode event: {e}"),
        })?;
        match (ev.pallet_name(), ev.event_name()) {
            ("Midnight", "UnshieldedTokens") => tokens = Some(ev),
            ("Midnight", "TxApplied") => {
                outcome = Outcome::Applied;
                break;
            }
            ("Midnight", "TxPartialSuccess") => {
                outcome = Outcome::PartialSuccess {
                    spent: spent_utxos(tokens.as_ref(), transaction_hash),
                };
                break;
            }
            ("System", "ExtrinsicFailed") => {
                outcome = Outcome::Failure { rolled_back: true };
                break;
            }
            _ => {}
        }
    }
    let receipt = TransactionReceipt {
        block_hash,
        extrinsic_hash,
        transaction_hash,
    };
    Ok((receipt, outcome))
}

/// A signed transaction in its unsigned extrinsic, not sent.
///
/// [`MidnightProvider::prepare`](crate::MidnightProvider::prepare) makes it.
/// The extrinsic comes from the node's metadata, which checks only the call's
/// shape: the node validates the transaction only at [`send`](Self::send).
/// Its [`extrinsic_hash`](Self::extrinsic_hash) is already known, so a caller
/// can durably record state keyed by that hash (e.g. a private-state journal
/// entry) *before* the transaction hits the mempool, then
/// [`send`](Self::send) it. This closes the window where a crash between the
/// send and the record would leave a transaction on the wire with no local
/// handle to reconcile it.
///
/// It keeps the node connection of its provider open until it drops, also
/// after the provider drops.
///
/// It holds the reservation that its wallet made:
///
/// - A drop before [`send`](Self::send) hands the inputs back to the wallet
///   at once.
/// - A send moves the reservation to the [`PendingTx`] before the call
///   starts. The `PendingTx` hands the inputs back when
///   [`PendingTx::get_receipt`] reads [`SubmitError::Invalid`], and those
///   that the transaction did not spend when it reads [`NotApplied`].
/// - A send that fails, or a drop of the send future, keeps the inputs
///   reserved, because the node can hold the transaction.
#[must_use = "a prepared transaction does nothing until sent; a drop hands its inputs back"]
pub struct PreparedTx {
    tx: subxt::tx::SubmittableTransaction<subxt::SubstrateConfig, AtBlock>,
    transaction_hash: TransactionHash,
    reservation: Reservation,
    follow: Arc<FollowDriver>,
}

impl std::fmt::Debug for PreparedTx {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PreparedTx")
            .field("extrinsic_hash", &self.extrinsic_hash())
            .field("transaction_hash", &self.transaction_hash)
            .field("reservation", &self.reservation)
            .finish_non_exhaustive()
    }
}

impl PreparedTx {
    /// The hash subxt will report for this extrinsic once sent, computed here
    /// from the encoded transaction without contacting the node. Identical to
    /// the eventual [`PendingTx::extrinsic_hash`].
    pub fn extrinsic_hash(&self) -> ExtrinsicHash {
        self.tx.hash()
    }

    /// The hash of the Midnight transaction these bytes carry, known before
    /// the send. See [`PendingTx::transaction_hash`].
    pub fn transaction_hash(&self) -> TransactionHash {
        self.transaction_hash
    }

    /// Submit the transaction, and return the [`PendingTx`] that waits for
    /// its receipt.
    ///
    /// The reservation moves to the [`PendingTx`] before the RPC starts. See
    /// the [type-level docs](PreparedTx).
    ///
    /// # Errors
    ///
    /// [`ProviderError::Submission`] with [`SubmitError::SubmitRpc`] when the
    /// submit call fails. The node can still hold the transaction, so the
    /// inputs stay reserved.
    pub async fn send(self) -> Result<PendingTx, ProviderError> {
        let Self {
            tx,
            transaction_hash,
            reservation,
            follow,
        } = self;
        // Before the call: once it starts, the node can hold the transaction,
        // so a drop of this future must keep the inputs.
        let reservation = reservation.keep_on_drop();
        let progress = tx
            .submit_and_watch()
            .await
            .map_err(|e| SubmitError::SubmitRpc {
                message: e.to_string(),
            })?;
        Ok(PendingTx {
            progress,
            reservation,
            transaction_hash,
            _follow: follow,
        })
    }
}

/// Wrap proven transaction bytes in the unsigned `send_mn_transaction`
/// extrinsic, built locally from the node's metadata, and compute its hashes.
/// It does not submit, and the node does not see the transaction. The
/// returned [`PreparedTx`] holds `reservation` until its send.
pub(crate) async fn prepare_bytes(
    client: &subxt::OnlineClient<subxt::SubstrateConfig>,
    follow: Arc<FollowDriver>,
    tx_bytes: Vec<u8>,
    reservation: Reservation,
) -> Result<PreparedTx, ProviderError> {
    let transaction_hash = midnight_transaction_hash(&tx_bytes);
    let call = subxt::dynamic::tx(
        "Midnight",
        "send_mn_transaction",
        vec![subxt::dynamic::Value::from_bytes(tx_bytes)],
    );

    let tx_client = query_within(QUERY_TIMEOUT, async {
        client
            .tx()
            .await
            .map_err(|e| ProviderError::Rpc(format!("tx client: {e}")))
    })
    .await?;
    let tx = tx_client
        .create_unsigned(&call)
        .map_err(|e| ProviderError::Rpc(format!("create unsigned: {e}")))?;
    Ok(PreparedTx {
        tx,
        transaction_hash,
        reservation,
        follow,
    })
}

/// The Midnight transaction hash of already-serialized transaction bytes.
///
/// The ledger defines it as SHA-256 over the transaction's tagged
/// serialization, and `tx_bytes` is exactly that serialization, so hashing the
/// bytes reproduces the value the chain and the indexer report.
fn midnight_transaction_hash(tx_bytes: &[u8]) -> TransactionHash {
    <[u8; 32]>::from(Sha256::digest(tx_bytes)).into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use midnight_helpers::{DustNullifier, Fr, Timestamp};
    use midnight_types::Nullifier;
    use midnight_types::build::ReservedInput;
    use midnight_types::convert::IntoSdk;
    use subxt::SubstrateConfig;

    /// The client type parameter is irrelevant for the terminal-status
    /// variants, which only carry a message.
    type Status = TransactionStatus<SubstrateConfig, ()>;

    /// The wait site is where a node's rejection arrives, and it is the only
    /// place a reservation can be freed on one. Freeing on a status that still
    /// permits inclusion would let a later build spend the same coins.
    #[test]
    fn only_a_definitive_rejection_frees_inputs_at_the_wait_site() {
        let m = |s: &str| s.to_string();
        let rows = [
            (
                Status::Invalid {
                    message: m("bad nonce"),
                },
                Some(SubmitError::Invalid {
                    message: m("bad nonce"),
                }),
                Some(true),
            ),
            (
                Status::Dropped {
                    message: m("pool full"),
                },
                Some(SubmitError::Dropped {
                    message: m("pool full"),
                }),
                Some(false),
            ),
            (
                Status::Error {
                    message: m("node exploded"),
                },
                Some(SubmitError::NodeError {
                    message: m("node exploded"),
                }),
                Some(false),
            ),
            (Status::Validated, None, None),
            (Status::Broadcasted, None, None),
            (Status::NoLongerInBestBlock, None, None),
        ];
        for (status, expected, frees) in rows {
            let got = SubmitError::from_terminal_status(&status);
            assert_eq!(got, expected, "{status:?}");
            assert_eq!(
                got.as_ref().map(rejection_is_definitive),
                frees,
                "{status:?}"
            );
        }
    }

    #[test]
    fn a_rejection_names_the_code_it_carries() {
        let named = SubmitError::Invalid {
            message: "Invalid transaction with custom error: 231".into(),
        };
        assert_eq!(
            named.to_string(),
            "invalid: MalformedError::FeeCalculation(OutsideTimeToDismiss): Invalid transaction \
             with custom error: 231"
        );

        // A refusal that never reached the ledger's mapping reads as before.
        let bare = SubmitError::Invalid {
            message: "bad signature".into(),
        };
        assert_eq!(bare.to_string(), "invalid: bad signature");
    }

    /// A partial success paid its fee and committed its guaranteed phase, so it
    /// is easy to count as applied. The error names the transaction hash, the
    /// key an indexer query takes, not the extrinsic hash, which no indexer
    /// stores.
    #[test]
    fn only_tx_applied_counts_as_applied() {
        let tx = TransactionReceipt {
            block_hash: BlockHash::repeat_byte(1),
            extrinsic_hash: ExtrinsicHash::repeat_byte(2),
            transaction_hash: [3; 32].into(),
        };
        assert!(applied(tx, Outcome::Applied).is_ok());

        for outcome in [
            Outcome::PartialSuccess {
                spent: Some(Vec::new()),
            },
            Outcome::Failure { rolled_back: true },
        ] {
            let err = applied(tx, outcome).expect_err("only TxApplied counts as applied");
            let message = err.to_string();
            assert!(
                message.contains(&tx.transaction_hash.to_string()),
                "the error should name the transaction hash, got: {message}"
            );
        }
    }

    fn utxo(byte: u8) -> SpentUtxoKey {
        SpentUtxoKey {
            intent_hash: HashOutput([byte; 32]),
            output_index: u32::from(byte),
        }
    }

    fn reserved<T>(input: T, at: u64) -> ReservedInput<T> {
        ReservedInput {
            input,
            reserved_at: Timestamp::from_secs(at),
        }
    }

    /// Three unshielded UTXOs, each with its own stamp, a shielded coin and
    /// a Dust spend.
    fn reservation() -> SpentInputs {
        SpentInputs {
            dust: vec![reserved(DustNullifier(Fr::from(9)).into_sdk(), 1)],
            unshielded: vec![
                reserved(utxo(1), 1),
                reserved(utxo(2), 2),
                reserved(utxo(3), 3),
            ],
            shielded: vec![reserved(Nullifier(HashOutput([4; 32])), 1)],
        }
    }

    /// The event leaves out the inputs of a failed segment, so each
    /// reserved UTXO it does not name is unspent. A UTXO that it names is
    /// spent, and a release of it would let a later build select it.
    /// The event names no shielded coin and no Dust, so those stay.
    #[test]
    fn a_partial_success_hands_back_the_utxos_its_event_leaves_out() {
        let outcome = Outcome::PartialSuccess {
            spent: Some(vec![utxo(2), utxo(7)]),
        };
        let back = unspent(&reservation(), &outcome);
        assert_eq!(
            back.unshielded,
            [reserved(utxo(1), 1), reserved(utxo(3), 3)]
        );
        assert!(back.shielded.is_empty() && back.dust.is_empty());
    }

    /// A NIGHT transfer spends only fallible UTXOs, so the node emits no
    /// `UnshieldedTokens` event when its segment fails. The absent event
    /// shows that the chain spent no UTXO, not that the spent list is unknown.
    #[test]
    fn a_partial_success_with_no_unshielded_tokens_event_hands_back_every_utxo() {
        let outcome = Outcome::PartialSuccess {
            spent: spent_utxos(None, [0; 32].into()),
        };
        let back = unspent(&reservation(), &outcome);
        assert_eq!(back.unshielded, reservation().unshielded);
    }

    /// A failed dispatch rolls back, so every input is unspent. An applied
    /// transaction spent them all. When no event shows what the chain spent,
    /// an input can be spent, so nothing goes back.
    #[test]
    fn a_failure_hands_back_all_and_an_applied_or_unknown_none() {
        let all = unspent(&reservation(), &Outcome::Failure { rolled_back: true });
        let expected = reservation();
        assert_eq!(all.dust, expected.dust);
        assert_eq!(all.unshielded, expected.unshielded);
        assert_eq!(all.shielded, expected.shielded);

        for outcome in [
            Outcome::Applied,
            Outcome::PartialSuccess { spent: None },
            Outcome::Failure { rolled_back: false },
        ] {
            assert!(unspent(&reservation(), &outcome).is_empty());
        }
    }
}
