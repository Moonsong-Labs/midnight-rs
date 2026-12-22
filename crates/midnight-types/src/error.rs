use std::collections::HashSet;
use std::fmt::Debug;
use std::hash::Hash;

use crate::{Network, ShieldedTokenType, UnshieldedTokenType};

/// Errors that can occur with wallet operations.
#[derive(Debug, thiserror::Error)]
pub enum WalletError {
    /// Sync with node failed.
    #[error("sync failed: {0}")]
    Sync(String),

    /// A streamed sync was cancelled because its progress receiver was
    /// dropped before the sync completed. See
    /// `WalletBuilder::sync_with_progress` in `midnight-wallet` for the
    /// cancellation contract: dropping the receiver (or the `SyncHandle`)
    /// tears the sync down.
    #[error("sync cancelled: progress receiver dropped before sync completed")]
    SyncCancelled,

    /// The background sync task panicked or was cancelled before completing.
    #[error("sync task join: {0}")]
    SyncTaskJoin(String),

    /// The persisted snapshot belongs to a chain the node no longer has. Its
    /// event cursors are counts, so a resume would climb the new chain to the
    /// same counts and report the old chain's balance as current.
    ///
    /// The snapshot is left alone. Remove the directory named here and sync
    /// again, which replays from genesis.
    #[error(
        "wallet snapshot belongs to another chain: it pinned finalized block {pinned_height} \
         as {pinned_hash}, and the node reports {found} at that height. \
         Remove {path} and sync again."
    )]
    ChainMismatch {
        path: String,
        pinned_height: u64,
        pinned_hash: String,
        found: String,
    },

    /// The indexer and the node name different blocks at a height that both
    /// hold as finalized, so the two follow different chains. An example is
    /// an indexer of a devnet that was reset while the node was not.
    ///
    /// A wallet sync compares the two at the lower of the indexer's latest
    /// height and the node's finalized height. See `Wallet::sync` in
    /// `midnight-wallet`. The sync that finds it commits nothing. To recover,
    /// use an indexer and a node of the same chain.
    #[error(
        "the indexer and the node follow different chains: at finalized height {height}, \
         the indexer names {indexer} and the node names {node}. \
         Use an indexer and a node of the same chain."
    )]
    IndexerChainMismatch {
        /// The height of the comparison: the lower of the indexer's latest
        /// height and the node's finalized height.
        height: u64,
        /// The indexer's block hash at `height`, or `no block`.
        indexer: String,
        /// The node's block hash at `height`, or `no block`.
        node: String,
    },

    /// The indexer delivered an event id lower than one already delivered
    /// on the same subscription connection. Re-delivering already-applied
    /// events at the start of a (re)connection is legal (and deduped);
    /// going backwards mid-stream is not, and indicates a corrupt or
    /// hostile indexer.
    #[error("{kind} event stream went backwards: id {id} after {prev} on the same connection")]
    EventOrder {
        /// Which replay stream observed the regression (`zswap`, `dust`,
        /// or `unshielded`).
        kind: &'static str,
        /// The offending event id.
        id: i64,
        /// The highest id the same connection had already delivered.
        prev: i64,
    },

    /// The indexer sent an unshielded UTXO with a field the wallet cannot
    /// parse. The event carrying it was rejected as a whole; no part of it
    /// was applied to the wallet.
    #[error("malformed unshielded UTXO from indexer (tx {tx_id:?}): {field} = {value:?}: {reason}")]
    MalformedUtxo {
        /// The offending UTXO field.
        field: &'static str,
        /// The raw value the indexer sent.
        value: String,
        /// Why it failed to parse.
        reason: String,
        /// The indexer transaction id of the event that carried the UTXO,
        /// when the event had one. Identifies the offending event without
        /// digging through debug logs.
        tx_id: Option<i64>,
    },

    /// Ledger parameters decoded from an indexer block failed sanity
    /// checks; fee and TTL math would compute nonsense from them.
    #[error("corrupt ledger parameters from indexer: {field} = {value}")]
    CorruptParameters {
        /// The offending parameter field.
        field: &'static str,
        /// The decoded value that failed the check.
        value: String,
    },

    /// The sync gave up on the indexer.
    #[error("indexer: {source}")]
    Indexer {
        /// Whether a later sync can succeed: true for a transient failure,
        /// such as a dropped connection, and false for one that repeats, such
        /// as a GraphQL error.
        retryable: bool,
        /// The error that the indexer client returned.
        source: Box<dyn std::error::Error + Send + Sync>,
    },

    /// Transfer transaction failed.
    #[error("transfer failed: {0}")]
    Transfer(String),

    /// The wallets that fund the fee hold too little spendable Dust.
    ///
    /// [`MidnightWallet::fund_transaction`](crate::MidnightWallet::fund_transaction)
    /// resyncs the wallet first, so a later build reads the Dust that the
    /// wallet has gained since. The wallet's
    /// [`DustBalance`](crate::DustBalance) tells which next step applies: see
    /// [Dust shortfalls] in `docs/dust-and-fees.md`.
    ///
    /// [Dust shortfalls]: https://github.com/Moonsong-Labs/midnight-rs/blob/main/docs/dust-and-fees.md#dust-shortfalls
    #[error("insufficient Dust: the build asks for {required} SPECK, {available} SPECK spendable")]
    InsufficientDust {
        /// The Dust the build asks its funding wallets for, in SPECK.
        ///
        /// The build prices the transaction with a margin for price rises, so
        /// this can be more than the fee the chain charges. A Dust registration
        /// asks only for the part of its fee past the generationless Dust of
        /// the tNIGHT it spends.
        ///
        /// It is a lower bound on what the build needs: the Dust spends that
        /// pay the fee make the transaction larger, and a larger transaction
        /// costs more.
        required: u128,
        /// The Dust the funding wallets can give now, in SPECK, less what
        /// pending builds reserve.
        ///
        /// A Dust registration has no funding wallets, so it reads 0.
        available: u128,
    },

    /// The wallet holds too little of a shielded token for the transfer.
    ///
    /// When a pending build spends coins of this token, wait for its
    /// transaction to finalize, then build again. Otherwise the wallet must
    /// receive more of the token.
    ///
    /// A wallet that covers the shortfalls of a proven transaction spends each
    /// coin at one segment, and it gives the coins to the segments in turn.
    /// When a transaction lacks the token at more than one segment, the cover
    /// can fail with `available` at or above `required`.
    #[error("insufficient shielded token {token_type}: need {required}, {available} spendable")]
    InsufficientShielded {
        /// The token the transfer spends.
        token_type: ShieldedTokenType,
        /// The amount the transfer spends.
        required: u128,
        /// The amount the wallet can spend now, less the coins that pending
        /// builds reserve.
        available: u128,
    },

    /// The wallet holds too little of an unshielded token for the transfer,
    /// or for what a contract call takes from it with `receiveUnshielded`.
    ///
    /// When a pending build spends UTXOs of this token, wait for its
    /// transaction to finalize, then build again. Otherwise the wallet must
    /// receive more of the token.
    #[error("insufficient unshielded token {token_type}: need {required}, {available} spendable")]
    InsufficientUnshielded {
        /// The token that the build spends.
        token_type: UnshieldedTokenType,
        /// The amount that the build spends.
        required: u128,
        /// The amount the wallet can spend now, less the UTXOs that pending
        /// builds reserve.
        available: u128,
    },

    /// A build named an input that another build already holds.
    #[error("{held} is reserved by a build that has not confirmed yet")]
    InputsReserved {
        /// The first held input the build named.
        held: String,
    },

    /// A build named the same input more than once.
    ///
    /// The build stops before it spends or proves anything. Name each input
    /// once.
    #[error("{input} is named more than once in one build")]
    DuplicateInput {
        /// The first input the build named again.
        input: String,
    },

    /// A build asked for a transaction TTL that the chain refuses.
    ///
    /// The chain counts a TTL in whole seconds, so a build drops a fraction
    /// of a second. A TTL must be at least one second, and at most the
    /// chain's `global_ttl`. The build stops before it spends or proves
    /// anything.
    #[error("a transaction TTL of {requested:?} is outside 1s..={global_ttl:?}")]
    TtlOutOfRange {
        /// The TTL the build asked for.
        requested: std::time::Duration,
        /// The longest TTL the chain accepts, its `global_ttl`.
        global_ttl: std::time::Duration,
    },

    /// A build asked for a transaction TTL, and its transaction has no intent
    /// to carry one.
    ///
    /// Only an intent holds a TTL. A fee-less transfer with no unshielded
    /// payment is a Zswap offer alone, so the fee intent that its sponsor
    /// adds sets when it expires. Build it with no TTL.
    #[error("the transaction has no intent to carry a TTL")]
    TtlWithoutIntent,

    /// ZK proving failed.
    ///
    /// The ledger's `ProofProvider::prove` returns a bare transaction with no
    /// error channel, so a proof backend signals failure by an unwind. The
    /// proving call site catches that unwind and reports its message here
    /// instead, so a long-running caller sees an error rather than losing its
    /// task.
    ///
    /// The catch converts any unwind of the proving future, whatever its
    /// message. A prover that refuses its configuration before any proof also
    /// reports here.
    #[error("proving failed: {0}")]
    Proving(String),

    /// State persistence failed.
    #[error("storage: {0}")]
    Storage(String),

    /// The chain sent ledger data with a tag that this build does not read,
    /// such as the data of a chain that runs ledger 8.
    #[error("the chain sent `{tag}` data, which this build does not read")]
    UnknownLedger {
        /// The tag of the data, for example `ledger-parameters[v5]`.
        tag: String,
    },

    /// The persisted snapshot holds ledger 8 state, which this build does not
    /// read.
    ///
    /// The snapshot is left alone. Delete the directory named here and sync
    /// again, which replays from genesis.
    #[error(
        "the snapshot in {path} holds ledger 8 state, which this build does not read; \
         delete the directory and sync again"
    )]
    Ledger8Snapshot {
        /// The snapshot directory to delete.
        path: String,
    },

    /// The recipient address could not be parsed.
    #[error("invalid address: {0}")]
    InvalidAddress(String),

    /// The recipient address encodes another network than the one that the
    /// parse expected. The keys or the user address in such an address are
    /// unusable on the expected network, so a transfer to it would send funds
    /// nowhere recoverable.
    #[error("address is for network `{actual}`, but the parse expected `{expected}`")]
    AddressNetworkMismatch {
        /// The network that the parse expected.
        expected: String,
        /// The network named by the address's bech32 HRP.
        actual: String,
    },

    /// The node runs another network than the one the wallet syncs as.
    ///
    /// A sync that names its network with `WalletBuilder::with_network` in
    /// `midnight-wallet` checks it before it reads the indexer. To recover, name the
    /// network that the node runs. Or leave the network out, so that the sync
    /// takes the node's network. Or use a node of the named network.
    #[error("this wallet syncs as network {wallet}, but the node runs {chain}")]
    NetworkMismatch {
        /// The network the sync was asked to use.
        wallet: Network,
        /// The network the node's runtime reports.
        chain: Network,
    },

    /// The sync names no network, and the node reported no valid one.
    ///
    /// The node could not answer, it has no network id set, or its id is not
    /// a valid name for a [`Network`]. A wallet with no network takes the
    /// network that the node runs. To recover, check the node URL and that the
    /// node is up, or name the network with `WalletBuilder::with_network` in
    /// `midnight-wallet`.
    #[error(
        "the node did not report a valid network: check the node URL and that the node is up, \
         or name the network with `with_network`, for example `with_network(Network::Preprod)`"
    )]
    NetworkUnknown,
}

/// Refuse a list of shielded coin nullifiers that names one coin twice.
///
/// A build calls this before it spends anything, so a repeated coin cannot be
/// spent, or its value counted, twice.
///
/// # Errors
///
/// [`WalletError::DuplicateInput`] naming the first nullifier that `nullifiers`
/// repeats.
pub(crate) fn refuse_repeated_nullifiers<N: Eq + Hash + Debug>(
    nullifiers: &[N],
) -> Result<(), WalletError> {
    let mut named = HashSet::with_capacity(nullifiers.len());
    match nullifiers.iter().find(|n| !named.insert(*n)) {
        Some(repeated) => Err(WalletError::DuplicateInput {
            input: format!("shielded coin {repeated:?}"),
        }),
        None => Ok(()),
    }
}
