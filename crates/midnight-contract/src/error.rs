use std::time::Duration;

use midnight_provider::{
    NotApplied, ProviderError, SubmitError, TransactionHash, TransactionReceipt,
};
use midnight_types::ExtrinsicHash;

/// Reconciliation guidance appended to the Display of
/// [`ContractError::SubmissionWait`] when a pending private-state snapshot was
/// recorded for the in-flight transaction (`snapshot_written == true`).
const PENDING_SNAPSHOT_HINT: &str = " The pending snapshot was left on disk; reconcile by calling \
     `PrivateStateProvider::confirm` (if the chain applied it, or applied part of it and you keep \
     the state) or `mark_failed` (if not).";

/// Unified error type for all contract operations: query, call, deploy, submit.
#[derive(Debug, thiserror::Error)]
pub enum ContractError {
    /// A failure below the contract layer.
    ///
    /// It comes from the node RPC, the wallet sync, coin selection, fee
    /// balancing, or proving. It never holds
    /// [`ProviderError::NotApplied`]: the conversion from [`ProviderError`]
    /// turns that into [`TransactionFailed`](ContractError::TransactionFailed).
    ///
    /// Match the inner [`ProviderError`] to find the cause. When the proof of a
    /// deploy, a call or a maintenance update fails, the error is
    /// `ProviderError::Wallet(WalletError::Proving(_))`. When the ledger
    /// refuses the transaction of a call, the error comes before the proof.
    /// It is `ProviderError::Wallet(WalletError::Transfer(_))`, and its
    /// message names the ledger's reason. When a call names a shielded coin
    /// that another build holds, the error is
    /// `ProviderError::Wallet(WalletError::InputsReserved { .. })`. When it
    /// names a shielded coin twice, the error is
    /// `ProviderError::Wallet(WalletError::DuplicateInput { .. })`. When the
    /// wallet holds too little of a shielded token that a call receives, the
    /// error is
    /// `ProviderError::Wallet(WalletError::InsufficientShielded { .. })`. See
    /// [`WalletError`](midnight_types::WalletError) for the other wallet
    /// failures.
    #[error(transparent)]
    Provider(ProviderError),

    #[error("contract not found at address {0}")]
    NotFound(String),

    #[error("state deserialization error: {0}")]
    State(#[from] midnight_typed_state::StateError),

    #[error("interpreter error: {0}")]
    Interpreter(#[from] crate::runtime::InterpreterError),

    #[error("private state error: {0}")]
    PrivateState(#[from] midnight_provider::PrivateStateError),

    #[error("transaction construction failed: {0}")]
    Construction(String),

    #[error("serialization failed: {0}")]
    Serialization(String),

    #[error("state fetch failed: {0}")]
    StateFetch(String),

    #[error("invalid contract address: {0}")]
    InvalidContractAddress(String),

    /// The SDK submitted a circuit call or a deploy, or tried to, and got no
    /// verdict.
    ///
    /// A failed submit or wait does **not** retract the transaction, so it can
    /// still land. A deploy that lands puts its contract at `address`. A wait
    /// that reads that the chain did not apply the transaction gives
    /// [`TransactionFailed`](ContractError::TransactionFailed) instead. Match
    /// the [`SubmitError`] kind in `source` to choose the recovery:
    ///
    /// - `Invalid`: the node rejected the transaction, and the rejection is
    ///   final. Mark any pending private-state snapshot failed, then build
    ///   again. The wallet has the inputs that the call reserved back before
    ///   the error returns.
    /// - `SubmitRpc`, `Dropped`, `NodeError` or `WatchStream`: the fate of the
    ///   transaction is unknown, and it can still land until its TTL passes. A
    ///   `SubmitRpc` comes from the submit call, before any wait. It does not
    ///   say whether the node holds the transaction (see
    ///   [`SubmitRpc`](SubmitError::SubmitRpc)). The inputs that the call or
    ///   the deploy reserved stay reserved.
    /// - [`VerdictFetch`]: the transaction is in a block, and only its verdict
    ///   is unknown. Do not resubmit. Find the verdict with the check below.
    ///
    /// The SDK has no lookup of a transaction by its hash, so find the fate on
    /// the chain. Read the events of the finalized blocks from the submission
    /// on. A block whose `Midnight::TxApplied` event names `transaction_hash`
    /// applied the transaction. When a finalized block is later than the TTL,
    /// and no finalized block names the transaction in a `TxApplied` or a
    /// `Midnight::TxPartialSuccess` event, the transaction did not apply. If
    /// `snapshot_written` is true, call `confirm` when it applied, or
    /// `mark_failed` when it did not, with `extrinsic_hash`. A
    /// `TxPartialSuccess` event can mean that the chain applied the part of a
    /// call before a `kernel.checkpoint()`, as for
    /// [`TransactionFailed`](ContractError::TransactionFailed). Then `confirm`
    /// with the block of that event keeps the state of the call, as
    /// [`NextPrivateState::record`](crate::NextPrivateState::record) does, and
    /// `mark_failed` drops it. Until you reconcile the snapshot, the next
    /// call on this contract builds on it. A `mark_failed` of it then also
    /// drops the snapshots of the later calls. A deploy's snapshot needs no
    /// reconcile, because no contract exists at its address unless the deploy
    /// lands.
    ///
    /// ```rust
    /// # use midnight_contract::{ContractError, SubmitError};
    /// # fn handle(err: ContractError) {
    /// match err {
    ///     ContractError::SubmissionWait {
    ///         source: SubmitError::Invalid { .. },
    ///         snapshot_written,
    ///         ..
    ///     } => { /* definitive rejection: if snapshot_written, mark_failed;
    ///               then build again */ }
    ///     ContractError::SubmissionWait {
    ///         transaction_hash,
    ///         extrinsic_hash,
    ///         snapshot_written,
    ///         ..
    ///     } => {
    ///         /* fate or verdict unknown: look for a finalized block whose
    ///            TxApplied or TxPartialSuccess event names transaction_hash;
    ///            then, if snapshot_written, confirm (it applied, or applied a
    ///            part and you keep the state) or mark_failed (it did not) the
    ///            snapshot keyed by extrinsic_hash */
    ///     }
    ///     _ => { /* ... */ }
    /// }
    /// # }
    /// ```
    ///
    /// [`VerdictFetch`]: midnight_provider::SubmitError::VerdictFetch
    #[error(
        "transaction {transaction_hash} (extrinsic {extrinsic_hash:x}) on contract {address} has \
         no verdict.{}",
        if *snapshot_written { PENDING_SNAPSHOT_HINT } else { "" }
    )]
    SubmissionWait {
        /// The address of the contract that the transaction calls or deploys.
        address: String,
        /// The Midnight transaction hash. See
        /// [`PendingTx::transaction_hash`](midnight_provider::PendingTx::transaction_hash).
        // Boxed for the size limit below the enum.
        transaction_hash: Box<TransactionHash>,
        /// The extrinsic hash of the in-flight transaction. The pending
        /// private-state snapshot uses it as its key.
        extrinsic_hash: ExtrinsicHash,
        /// The failure of the submit or of the wait.
        source: SubmitError,
        /// Whether a pending private-state snapshot was recorded for this
        /// transaction. When `true`, the Display appends reconciliation
        /// guidance for the on-disk snapshot.
        snapshot_written: bool,
    },

    /// The transaction landed in a block, but the chain did not apply it.
    /// The variant of `not_applied` tells the two cases apart:
    /// [`NotApplied::PartialSuccess`] (the guaranteed phase committed, at least
    /// one fallible segment failed) and [`NotApplied::Failure`] (the dispatch
    /// errored entirely, so no phase ran). Each variant holds the
    /// [`TransactionReceipt`]. A partial success of a call that the SDK split
    /// at a `kernel.checkpoint()` applied the part before the split, with its
    /// state writes and events.
    /// [`Contract::indexer_events_at`](crate::Contract::indexer_events_at)
    /// with the block hash of the receipt gives those events. Unlike [`SubmissionWait`], the
    /// chain gave a verdict. `PendingCall::get_receipt` drops the orphan
    /// pending snapshot, when the call recorded one, with `mark_failed`
    /// before it returns this error.
    ///
    /// [`SubmissionWait`]: ContractError::SubmissionWait
    #[error("{not_applied}")]
    TransactionFailed {
        /// The verdict of the chain.
        not_applied: NotApplied,
        /// The private state that the call's witnesses computed, from the
        /// snapshot that `get_receipt` dropped. `None` when the call recorded
        /// no snapshot, and for the best-block wait of
        /// [`PendingDeploy::into_contract`](crate::PendingDeploy::into_contract),
        /// which keeps the snapshot.
        ///
        /// The journal head stays at the state before the call. A partial
        /// success can apply the part of the call before a
        /// `kernel.checkpoint()`, so this state can be the only record of a
        /// value that the witnesses gave to that part, such as a one-time
        /// secret. To keep it, [`record`](crate::NextPrivateState::record) it
        /// with the receipt in `not_applied`.
        next_private_state: Option<Box<crate::NextPrivateState>>,
    },

    /// The chain gave its verdict, and the private-state store did not settle
    /// the snapshot of the call or the deploy.
    ///
    /// Read `verdict` before you send the call again: when it is `Ok`, the chain
    /// applied the call, and a second send pays for a second call. The return
    /// value of an applied call is lost, and
    /// [`Contract::indexer_events_at`](crate::Contract::indexer_events_at) with
    /// the block hash of the receipt gives its events.
    ///
    /// When the store failed, the snapshot stays pending, and the next call on
    /// the contract starts from it. Correct the store error, then settle the
    /// snapshot under the extrinsic hash of the receipt: call
    /// [`confirm`](midnight_provider::PrivateStateProvider::confirm) after an
    /// `Ok`, or
    /// [`mark_failed`](midnight_provider::PrivateStateProvider::mark_failed)
    /// after an `Err`. When `source` is
    /// [`SnapshotNotFound`](midnight_provider::PrivateStateError::SnapshotNotFound),
    /// a `mark_failed` of an earlier call already dropped the snapshot, and
    /// `next_private_state` holds the only copy of the state.
    #[error(
        "{}, and the private-state store did not settle its snapshot: {source}",
        match &**verdict {
            Ok(applied) => format!(
                "the chain applied transaction {} in block {}, so do not send it again",
                applied.transaction_hash,
                hex::encode(applied.block_hash)
            ),
            Err(not_applied) => not_applied.to_string(),
        }
    )]
    SnapshotUnsettled {
        /// The receipt when the chain applied the transaction, or why it did
        /// not apply.
        verdict: Box<Result<TransactionReceipt, NotApplied>>,
        /// The private state of the snapshot.
        next_private_state: Box<crate::NextPrivateState>,
        /// The failure of the store.
        source: midnight_provider::PrivateStateError,
    },

    /// A deploy did not complete before the deploy deadline.
    ///
    /// The deadline bounds the wait for a block and the read of the deployed
    /// contract together, and `in_block` tells which stage timed out. Each
    /// stage has a different recovery:
    ///
    /// - `None`: no block included the deploy before the deadline. The deploy
    ///   can still land until its TTL passes, and a transaction that is not in
    ///   a block before its TTL never lands. A read that finds the contract at
    ///   `address` shows that it landed. Do not deploy again before the TTL
    ///   passes: a second deploy pays a second fee and makes a second contract.
    /// - `Some`: the chain applied the deploy in that block, and only the read
    ///   of the contract's state did not succeed. Connect to `address` with
    ///   [`Contract::at`]. A verdict from a best-block wait is provisional
    ///   until the block is final.
    ///
    /// [`Contract::at`]: crate::Contract::at
    #[error(
        "deploy of contract {address} did not complete within {timeout:?}. {}",
        match in_block {
            None => format!(
                "No block included transaction {transaction_hash} yet, and it can \
                 still land until its TTL passes: do not deploy again before then."
            ),
            Some(in_block) => format!(
                "Block {} applied transaction {transaction_hash}, but the read of \
                 the contract did not succeed: connect with `Contract::at`.",
                hex::encode(in_block.block_hash)
            ),
        }
    )]
    DeployTimeout {
        /// The address of the deployed contract.
        address: String,
        /// The Midnight transaction that carries the deploy. When `in_block`
        /// is `Some`, it is the same as `in_block.transaction_hash`.
        transaction_hash: TransactionHash,
        /// The length of the deadline, from the start of
        /// [`PendingDeploy::into_contract`](crate::PendingDeploy::into_contract).
        timeout: Duration,
        /// Where the chain applied the deploy, or `None` when no block
        /// included it before the deadline.
        // Boxed for the size limit below the enum.
        in_block: Option<Box<TransactionReceipt>>,
    },

    /// A circuit call or a deploy could not record its pending private-state
    /// snapshot.
    ///
    /// The call or the deploy records the snapshot before it submits the
    /// transaction, so it stopped before the submit. Nothing reached the
    /// chain, no snapshot exists, and the wallet has the inputs that the build
    /// reserved back. Fix the store error in `source`, then try again.
    #[error(
        "`append_pending` failed for extrinsic {:x}: {source}. The \
         transaction was not submitted, and nothing reached the chain: fix the \
         store error, then try again.",
        **extrinsic_hash
    )]
    PendingSnapshotFailed {
        /// The extrinsic hash of the transaction that the SDK did not submit.
        // Boxed for the size limit below the enum.
        extrinsic_hash: Box<ExtrinsicHash>,
        /// The private-state store error that prevented the snapshot.
        source: midnight_provider::PrivateStateError,
    },

    /// The contract state holds no verifier key equal to the circuit's local
    /// key, so the node refuses the proof of a call.
    ///
    /// A call checks the key after it reads the state, before the circuit
    /// runs. The call reserves no input and makes no proof. `reason` says what
    /// the state holds for the circuit.
    ///
    /// The check reads the state at the call's block: the `at_block` pin, else
    /// the best block. The node verifies the proof against the state at the
    /// block that includes the call. So a maintenance update between the two
    /// blocks can make the node refuse a call that passed the check.
    #[error("the local verifier key of circuit `{circuit}` does not match the contract: {reason}")]
    VerifierKeyMismatch {
        /// The circuit that the call names.
        circuit: String,
        /// What the contract state holds for the circuit.
        reason: KeyMismatch,
    },

    #[error("maintenance error: {0}")]
    Maintenance(String),

    /// A read from the indexer failed. Only
    /// [`Contract::latest_events`](crate::Contract::latest_events) and
    /// [`Contract::indexer_events_at`](crate::Contract::indexer_events_at)
    /// return it.
    #[error("indexer read failed")]
    Indexer {
        /// True when a retry is likely to clear the failure. Each read lists
        /// the failures of each kind. A read that failed with false can still
        /// succeed later, for example after an upgrade of an indexer with no
        /// `contractEvents`.
        retryable: bool,
        /// The cause: the indexer client's error, or why the read refused
        /// the indexer's answer.
        source: Box<dyn std::error::Error + Send + Sync>,
    },
}

// From 128 bytes on, clippy's `result_large_err` warns in each crate that
// returns this error, and every `Result` here pays that size. In this crate,
// clippy measures the variants alone and can miss it.
const _: () = assert!(size_of::<ContractError>() < 128);

/// What a contract state holds for a circuit whose local verifier key it does
/// not hold. See [`ContractError::VerifierKeyMismatch`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyMismatch {
    /// The contract has no operation for the circuit. The contract does not
    /// define the circuit, or a maintenance update removed it.
    Missing,
    /// The contract's operation for the circuit holds no verifier key, so no
    /// call of the circuit verifies until a maintenance update inserts one.
    Keyless,
    /// The contract holds a different verifier key for the circuit. The local
    /// artifacts come from another compile of the contract, or a maintenance
    /// update changed the key.
    Mismatched,
}

impl std::fmt::Display for KeyMismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Missing => "the contract has no operation for the circuit",
            Self::Keyless => "the contract's operation for the circuit holds no verifier key",
            Self::Mismatched => "the contract holds a different verifier key for the circuit",
        })
    }
}

impl From<ProviderError> for ContractError {
    fn from(error: ProviderError) -> Self {
        match error {
            ProviderError::NotApplied(not_applied) => Self::TransactionFailed {
                not_applied: *not_applied,
                next_private_state: None,
            },
            other => Self::Provider(other),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use midnight_provider::PrivateStateError;

    /// The call wait errors name the transaction hash, which the chain's
    /// `TxApplied` event names. A snapshot failure says that the call did not
    /// submit the transaction. Each names the whole extrinsic hash, the key of
    /// the snapshot.
    /// thiserror does not warn when a Display leaves out a field. A snapshot
    /// failure that says "submitted" sends the caller to look for a
    /// transaction that never left the process.
    #[test]
    fn call_errors_name_what_the_caller_reconciles_with() {
        // Distinct bytes, so a Display that prints only the extrinsic hash
        // does not match the transaction hash.
        let transaction_hash = TransactionHash::from([0xab; 32]);
        let extrinsic_hash = ExtrinsicHash::repeat_byte(0xcd);
        let cases = [
            (
                ContractError::SubmissionWait {
                    address: "0200aa".into(),
                    transaction_hash: Box::new(transaction_hash),
                    extrinsic_hash,
                    source: SubmitError::Dropped {
                        message: "pool full".into(),
                    },
                    snapshot_written: false,
                },
                transaction_hash.to_string(),
            ),
            (
                ContractError::PendingSnapshotFailed {
                    extrinsic_hash: Box::new(extrinsic_hash),
                    source: PrivateStateError::Io("disk full".into()),
                },
                "not submitted".to_string(),
            ),
        ];
        for (err, expected) in cases {
            let message = err.to_string();
            assert!(
                message.contains(&expected),
                "expected {expected:?} in: {message}"
            );
            assert!(
                message.contains(&format!("{extrinsic_hash:x}")),
                "expected the whole extrinsic hash in: {message}"
            );
        }
    }
}
