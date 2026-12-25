use std::sync::Arc;
use std::time::Duration;

use midnight_provider::MidnightProvider;
use midnight_typed_state::{ContractMaintenanceVerifyingKey, ContractState, InMemoryDB};
use midnight_types::build::MaybeWallet;
use midnight_types::{BlockHash, ExtrinsicHash, MidnightWallet, TxEnvelope};

use crate::address::IntoContractAddress;
use crate::constructor::Constructor;
use crate::deploy::deployed_state;
use crate::error::ContractError;
use crate::state::populate_verifier_keys;
use crate::zk_config::{IntoZkConfig, ZkConfigProvider};
use midnight_provider::{
    PendingTx, PreparedTx, PrivateStateError, PrivateStateProvider, ProviderError, TransactionHash,
    TransactionReceipt,
};

/// A circuit call that landed on chain: the circuit's own result and events,
/// plus the identity of the transaction that carried it.
///
/// The identity is what lets a caller log the call, link to it in an explorer,
/// or reconcile it against their own records. Deploys have always exposed this
/// through `PendingDeploy`; calls used to compute it, branch on it, and throw
/// it away.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallOutcome<T> {
    /// The circuit's return value.
    pub value: T,
    /// Hash of the extrinsic that carried the call.
    pub extrinsic_hash: ExtrinsicHash,
    /// Hash of the Midnight transaction the extrinsic carried, the identity
    /// the indexer keys on. See [`PendingTx::transaction_hash`].
    pub transaction_hash: TransactionHash,
    /// Hash of the block it landed in.
    pub block_hash: BlockHash,
    /// The events that the circuit emitted, in emission order. They come from
    /// the local run of the call, and the chain emits the same events. See
    /// [`ExecutionResult::events`](crate::runtime::ExecutionResult::events).
    /// [`Misc::decode_event`](crate::runtime::Misc::decode_event)
    /// decodes a `Misc` event.
    pub events: Vec<crate::runtime::VersionedLogItem<InMemoryDB>>,
}

impl<T> CallOutcome<T> {
    /// Replace the circuit result, keeping the transaction identity and the
    /// events.
    pub fn map<U>(self, f: impl FnOnce(T) -> U) -> CallOutcome<U> {
        CallOutcome {
            value: f(self.value),
            extrinsic_hash: self.extrinsic_hash,
            transaction_hash: self.transaction_hash,
            block_hash: self.block_hash,
            events: self.events,
        }
    }
}

/// The result of a circuit call that ran with no proof, fee or transaction.
///
/// It holds the circuit's value, the ledger after the call and the events that
/// the circuit emitted, from a run on the contract's state at one block.
/// The `simulate` method of a generated call builder returns it. The result
/// is true for the block that the run read. A later block can change the
/// outcome of the real call.
#[derive(Debug, Clone)]
pub struct Simulated<T, L> {
    /// The circuit's return value.
    pub value: T,
    /// The contract's ledger state after the call.
    pub ledger: L,
    /// The block whose state and time the run read.
    pub block_hash: BlockHash,
    /// The events that the circuit emitted, in emission order. See
    /// [`ExecutionResult::events`](crate::runtime::ExecutionResult::events).
    /// [`Misc::decode_event`](crate::runtime::Misc::decode_event)
    /// decodes a `Misc` event.
    pub events: Vec<crate::runtime::VersionedLogItem<InMemoryDB>>,
}

/// The private state that a call's witnesses computed, which the contract's
/// private-state journal does not hold.
///
/// A fee-less call returns it in [`FeeLessCall::next_private_state`]. A call
/// that the chain did not apply returns it in
/// [`ContractError::TransactionFailed`]. [`record`](Self::record) writes it
/// to the journal.
///
/// Its `Debug` prints only the address and the length, because a private
/// state can hold a secret.
pub struct NextPrivateState {
    store: Arc<dyn PrivateStateProvider>,
    address: String,
    /// The extrinsic that wrote the journal head that the witnesses started
    /// from, or `None` when they started from an empty journal.
    depends_on: Option<[u8; 32]>,
    state: Vec<u8>,
}

impl NextPrivateState {
    /// The state in the encoding of the journal.
    pub fn as_bytes(&self) -> &[u8] {
        &self.state
    }

    /// Record the state as the head of the contract's journal, confirmed in
    /// the block of `receipt`. The next call on the contract starts from it.
    ///
    /// Give the receipt of the transaction that carried the call, after the
    /// chain applied the call. For a fee-less call, that is the payer's
    /// receipt. A caller in another process than the payer builds the
    /// receipt from the payer's hashes.
    ///
    /// # Errors
    ///
    /// After an error the caller still holds the state, and can read it with
    /// [`as_bytes`](Self::as_bytes).
    ///
    /// - [`PrivateStateError::JournalConflict`] when the journal head is no
    ///   longer the state that the witnesses started from, because another
    ///   call on the contract changed it. The record writes nothing.
    /// - [`PrivateStateError::SnapshotAlreadyExists`] when the journal holds
    ///   a snapshot under the receipt's extrinsic hash.
    /// - Another [`PrivateStateError`] when the store fails. A failed confirm
    ///   leaves the state as a `Pending` snapshot under the receipt's
    ///   extrinsic hash.
    pub async fn record(&self, receipt: &TransactionReceipt) -> Result<(), PrivateStateError> {
        self.append_pending(receipt.extrinsic_hash).await?;
        self.confirm(receipt).await
    }

    /// Append the state as a `Pending` snapshot under `extrinsic_hash`, on the
    /// journal head that the witnesses started from.
    async fn append_pending(&self, extrinsic_hash: ExtrinsicHash) -> Result<(), PrivateStateError> {
        self.store
            .append_pending(
                &self.address,
                extrinsic_hash.0,
                self.depends_on,
                &self.state,
            )
            .await
    }

    /// Confirm the `Pending` snapshot of the state in the block of `receipt`.
    async fn confirm(&self, receipt: &TransactionReceipt) -> Result<(), PrivateStateError> {
        // No height: subxt reports only the block hash, which alone identifies
        // the block.
        self.store
            .confirm(
                &self.address,
                receipt.extrinsic_hash.0,
                None,
                receipt.block_hash.0,
            )
            .await
    }
}

impl std::fmt::Debug for NextPrivateState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NextPrivateState")
            .field("address", &self.address)
            .field("len", &self.state.len())
            .finish_non_exhaustive()
    }
}

/// A circuit call proven and signed with no Dust fee, for another wallet to
/// pay.
///
/// The `without_fee` method of a generated call builder returns it. The SDK
/// records no private-state snapshot for it, because the SDK does not see the
/// verdict of a transaction that another party submits.
#[derive(Debug)]
pub struct FeeLessCall {
    /// The transaction. A send refuses it. Hand its bytes
    /// ([`TxEnvelope::into_bytes`]) to the payer, who completes them with
    /// `TransactionRequest::sponsor`. A drop hands back the wallet inputs
    /// that it reserved.
    pub tx: TxEnvelope,
    /// The private state after the call's witnesses. `None` when the
    /// witnesses left it as it was.
    ///
    /// [`record`](NextPrivateState::record) it with the payer's receipt
    /// after the payer's transaction applied. Until then, the next call on
    /// the contract starts from the state before this call.
    pub next_private_state: Option<NextPrivateState>,
}

/// A circuit call that ran locally, before the build of its transaction
/// reserves an input or makes a proof.
struct RanCall {
    /// The contract's state and the block time that the run read.
    state: crate::state::StateAtBlock,
    /// The contract's address.
    address: midnight_types::ContractAddress,
    /// The source of the keys that the build proves with.
    zk_config: Arc<dyn ZkConfigProvider>,
    /// The circuit's verifier key as `zk_config` served it, which the run
    /// checked against the contract state.
    verifier_key: Vec<u8>,
    /// The result of the run.
    exec_result: crate::runtime::ExecutionResult,
    /// The private state of the run.
    private_state: PrivateStateChange,
}

/// A circuit call built and proven, before it is submitted.
struct BuiltCall {
    /// The signed transaction, and the reservation of the wallet inputs that
    /// it spends.
    transaction: TxEnvelope,
    /// The private state of the call.
    private_state: PrivateStateChange,
}

/// The private state of a call, before and after its witnesses ran.
struct PrivateStateChange {
    /// The private state the witnesses started from.
    baseline: Vec<u8>,
    /// The private state after the witnesses ran.
    after: Vec<u8>,
    /// The extrinsic that wrote `baseline`, when the journal has a head.
    depends_on: Option<[u8; 32]>,
}

impl PrivateStateChange {
    /// Whether the witnesses changed the private state. A state cleared to
    /// empty counts as a change.
    fn changed(&self) -> bool {
        self.after != self.baseline
    }

    /// The state after the witnesses, for `store` to hold in the journal of
    /// `address`. `None` when the witnesses left the state as it was, or with
    /// no store.
    fn into_next(
        self,
        store: Option<Arc<dyn PrivateStateProvider>>,
        address: &str,
    ) -> Option<NextPrivateState> {
        let store = store.filter(|_| self.changed())?;
        Some(NextPrivateState {
            store,
            address: address.to_owned(),
            depends_on: self.depends_on,
            state: self.after,
        })
    }
}

/// Refuse to build a call for a contract with witnesses when no private-state
/// store is attached.
///
/// Without a store the witness baseline is an empty buffer and the post-call
/// buffer is discarded, so the call still succeeds and proves while the private
/// state silently resets to its default on every call. Failing at build time
/// mirrors midnight-js, which rejects the same configuration before building
/// anything.
fn require_private_state_for_witnesses(
    declares_witnesses: bool,
    has_store: bool,
) -> Result<(), ContractError> {
    if declares_witnesses && !has_store {
        return Err(ContractError::Construction(
            "this contract declares witnesses, which read and write private state, but no \
             private-state provider is attached: call `MidnightProvider::with_private_state(...)`. \
             Without one every call would silently start from the default private state."
                .into(),
        ));
    }
    Ok(())
}

/// Refuse a deploy with a private state to record when no private-state store
/// is attached. An empty private state is the witnesses' `Default`, which
/// needs no record.
fn require_store_for_private_state(
    private_state: &[u8],
    has_store: bool,
) -> Result<(), ContractError> {
    if !private_state.is_empty() && !has_store {
        return Err(ContractError::Construction(
            "the deploy has a private state to record, but no private-state provider is \
             attached: call `MidnightProvider::with_private_state(...)`"
                .into(),
        ));
    }
    Ok(())
}

/// The error for a deploy or a call with no zk config.
fn missing_zk_config() -> ContractError {
    ContractError::Construction(
        "missing zk config, call .with_zk_config(...) on the builder".into(),
    )
}

/// Settle a call or a deploy on the contract at `address` from the result of
/// its finality wait: return its [`TransactionReceipt`] when the chain applied
/// it, and an error when it did not.
///
/// `snapshot` is its pending snapshot under `extrinsic_hash`, or `None` when
/// it recorded none. An applied transaction confirms the snapshot. A
/// transaction that the chain did not apply drops it with `mark_failed`, so the
/// orphan never becomes the next call's witness baseline. When the store
/// refuses either one, [`ContractError::SnapshotUnsettled`] holds the verdict. A
/// wait with no verdict keeps the snapshot, and returns the error of
/// [`wait_failed`].
async fn settle(
    address: &str,
    snapshot: Option<NextPrivateState>,
    extrinsic_hash: ExtrinsicHash,
    transaction_hash: TransactionHash,
    waited: Result<TransactionReceipt, ProviderError>,
) -> Result<TransactionReceipt, ContractError> {
    let verdict = match waited {
        Ok(applied) => Ok(applied),
        Err(ProviderError::NotApplied(not_applied)) => Err(*not_applied),
        Err(error) => {
            return Err(wait_failed(
                address,
                extrinsic_hash,
                transaction_hash,
                snapshot.is_some(),
                error,
            ));
        }
    };
    let next_private_state = match snapshot {
        None => None,
        Some(next) => {
            let settled = match &verdict {
                Ok(applied) => next.confirm(applied).await,
                Err(_) => next.store.mark_failed(address, extrinsic_hash.0).await,
            };
            let next = Box::new(next);
            if let Err(source) = settled {
                return Err(ContractError::SnapshotUnsettled {
                    verdict: Box::new(verdict),
                    next_private_state: next,
                    source,
                });
            }
            Some(next)
        }
    };
    verdict.map_err(|not_applied| ContractError::TransactionFailed {
        not_applied,
        next_private_state,
    })
}

/// The error of a submit, or of a wait, that failed for a transaction on the
/// contract at `address`.
///
/// A [`SubmitError`](midnight_provider::SubmitError) gives no verdict, so it
/// becomes [`ContractError::SubmissionWait`], which names the transaction and
/// the contract.
fn wait_failed(
    address: &str,
    extrinsic_hash: ExtrinsicHash,
    transaction_hash: TransactionHash,
    snapshot_written: bool,
    error: ProviderError,
) -> ContractError {
    match error {
        ProviderError::Submission(source) => ContractError::SubmissionWait {
            address: address.to_owned(),
            transaction_hash: Box::new(transaction_hash),
            extrinsic_hash,
            source,
            snapshot_written,
        },
        other => other.into(),
    }
}

/// Record the `Pending` snapshot of a call or a deploy when its private state
/// changed, then submit the transaction.
///
/// Returns the submitted transaction, and the snapshot when it recorded one.
/// A failed record drops `prepared`, which hands its inputs back, before it
/// returns.
async fn record_and_submit(
    address: &str,
    prepared: PreparedTx,
    private_state: PrivateStateChange,
    store: Option<Arc<dyn PrivateStateProvider>>,
) -> Result<(PendingTx, Option<NextPrivateState>), ContractError> {
    let extrinsic_hash = prepared.extrinsic_hash();
    let transaction_hash = prepared.transaction_hash();
    // Without a snapshot (no store, or the witnesses left the state
    // unchanged), the call has nothing to settle, and no error tells the
    // caller to reconcile one.
    let snapshot = private_state.into_next(store, address);

    if let Some(snapshot) = &snapshot {
        // If `append_pending` fails (e.g. SnapshotAlreadyExists from a retry, a
        // JournalConflict from a concurrent call, or an InvalidFormat journal)
        // the tx has NOT been submitted yet, so we hand its inputs back,
        // surface the error and stop before anything hits the wire.
        if let Err(source) = snapshot.append_pending(extrinsic_hash).await {
            drop(prepared);
            return Err(ContractError::PendingSnapshotFailed {
                extrinsic_hash,
                source,
            });
        }
    }

    // Keep the snapshot on a failed submit: a `SubmitRpc` does not say
    // whether the node holds the tx.
    match prepared.send().await {
        Ok(pending) => Ok((pending, snapshot)),
        Err(error) => Err(wait_failed(
            address,
            extrinsic_hash,
            transaction_hash,
            snapshot.is_some(),
            error,
        )),
    }
}

/// A submitted circuit call, before the chain's verdict.
///
/// The `send` method of a generated call builder returns it. Use it to read
/// the transaction's hashes before the wait, or to choose the deadline of the
/// wait. Call [`get_receipt`](Self::get_receipt) to finish the call.
///
/// A dropped `PendingCall` does not retract the transaction, which can still
/// land. It leaves the call's private-state snapshot `Pending`, as a
/// [`ContractError::SubmissionWait`] does, and the recovery is the same.
///
/// Call `get_receipt` before you start the next call on the same contract.
/// A call that starts before the verdict builds on this call's `Pending`
/// snapshot. A `mark_failed` of this snapshot then also drops the snapshot of
/// the later call. `docs/private-state.md` describes the hazard.
#[must_use = "call `get_receipt`: a dropped `PendingCall` leaves its private-state snapshot `Pending`"]
pub struct PendingCall<T> {
    /// The address of the contract that the call names.
    address: String,
    pending: PendingTx,
    value: T,
    events: Vec<crate::runtime::VersionedLogItem<InMemoryDB>>,
    /// The call's `Pending` snapshot, or `None` when the call recorded none.
    snapshot: Option<NextPrivateState>,
}

impl<T> PendingCall<T> {
    /// The hash of the submitted extrinsic. The call's private-state snapshot
    /// uses it as its key.
    pub fn extrinsic_hash(&self) -> ExtrinsicHash {
        self.pending.extrinsic_hash()
    }

    /// The hash of the Midnight transaction the extrinsic carries. See
    /// [`PendingTx::transaction_hash`].
    pub fn transaction_hash(&self) -> TransactionHash {
        self.pending.transaction_hash()
    }

    /// Wait for finality, then settle the call's private-state snapshot.
    ///
    /// The wait ends when the call is in a finalized block. A call that the
    /// chain applied confirms its snapshot. A call that the chain did not apply
    /// drops its snapshot with `mark_failed` before the error returns.
    ///
    /// The SDK sets no deadline on the wait. subxt can end it: see the
    /// [timeouts of `PendingTx`](PendingTx#timeouts-and-cancellation). To bound
    /// the wait, wrap it in [`tokio::time::timeout`]. Read the hashes before
    /// you call it, because a timeout drops the handle.
    ///
    /// # Errors
    ///
    /// - [`ContractError::SubmissionWait`] when the wait fails with no verdict.
    ///   The snapshot stays `Pending`.
    /// - [`ContractError::TransactionFailed`] when the chain did not apply the
    ///   call. Its `next_private_state` holds the state of the dropped
    ///   snapshot, for the caller to record when part of the call applied.
    /// - [`ContractError::SnapshotUnsettled`] when the store cannot confirm or
    ///   drop the snapshot. Its `verdict` tells whether the chain applied the
    ///   call.
    pub async fn get_receipt(self) -> Result<CallOutcome<T>, ContractError> {
        let Self {
            address,
            pending,
            value,
            events,
            snapshot,
        } = self;
        let extrinsic_hash = pending.extrinsic_hash();
        let transaction_hash = pending.transaction_hash();
        let waited = pending.get_receipt().await;
        let receipt = settle(&address, snapshot, extrinsic_hash, transaction_hash, waited).await?;
        Ok(CallOutcome {
            value,
            extrinsic_hash,
            transaction_hash: receipt.transaction_hash,
            block_hash: receipt.block_hash,
            events,
        })
    }
}

impl<T: std::fmt::Debug> std::fmt::Debug for PendingCall<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PendingCall")
            .field("address", &self.address)
            .field("pending", &self.pending)
            .field("value", &self.value)
            .field("snapshot_written", &self.snapshot.is_some())
            .finish_non_exhaustive()
    }
}

// ---------------------------------------------------------------------------
// AsMidnightProvider — trait so owned, borrowed, and smart-pointer
// `MidnightProvider` values can drive the deploy/connect builders.
// ---------------------------------------------------------------------------

/// Types that can hand out a reference to a `MidnightProvider`, owned or
/// borrowed.
///
/// Implemented directly for `MidnightProvider<W>`, and transitively for
/// `&T`, `Box<T>`, and `Arc<T>` where `T: AsMidnightProvider`.
///
/// A deploy, a call or a maintenance update needs
/// `Self::Wallet: MidnightWallet`. A ledger read and a simulated call need
/// none.
pub trait AsMidnightProvider {
    /// The wallet that the provider holds, or `()` when it holds none.
    type Wallet: MaybeWallet;

    /// The provider.
    fn as_midnight_provider(&self) -> &MidnightProvider<Self::Wallet>;
}

impl<W: MaybeWallet> AsMidnightProvider for MidnightProvider<W> {
    type Wallet = W;

    fn as_midnight_provider(&self) -> &MidnightProvider<W> {
        self
    }
}

impl<T: AsMidnightProvider + ?Sized> AsMidnightProvider for &T {
    type Wallet = T::Wallet;

    fn as_midnight_provider(&self) -> &MidnightProvider<T::Wallet> {
        (**self).as_midnight_provider()
    }
}

impl<T: AsMidnightProvider + ?Sized> AsMidnightProvider for Box<T> {
    type Wallet = T::Wallet;

    fn as_midnight_provider(&self) -> &MidnightProvider<T::Wallet> {
        (**self).as_midnight_provider()
    }
}

impl<T: AsMidnightProvider + ?Sized> AsMidnightProvider for Arc<T> {
    type Wallet = T::Wallet;

    fn as_midnight_provider(&self) -> &MidnightProvider<T::Wallet> {
        (**self).as_midnight_provider()
    }
}

// ---------------------------------------------------------------------------
// DeployBuilder — typestate builder for deploying a contract.
// ---------------------------------------------------------------------------

/// Builder for deploying a contract.
///
/// Typically accessed via `Contract::deploy(&provider)`. Call
/// [`send`](Self::send) to submit the deploy, then
/// [`PendingDeploy::into_contract`] to get the [`Contract`].
///
/// The deploy carries the state of
/// [`with_initial_state`](Self::with_initial_state). Without one, it runs the
/// [constructor](Self::with_constructor) and deploys the state that it leaves.
///
/// # Example
///
/// ```rust,no_run
/// # mod counter {
/// #     compact_bindgen::contract!("../../devnet/contracts/counter/compiled/compiler/analyzed-ir.sexp");
/// # }
/// # async fn deploy(
/// #     provider: midnight_provider::MidnightProvider<midnight_wallet::Wallet>,
/// # ) -> Result<(), midnight_contract::ContractError> {
/// let contract = counter::Contract::deploy(&provider)
///     .with_zk_config(counter::ZK_CONFIG_DIR)
///     .send()
///     .await?
///     .into_contract()
///     .await?;
/// # Ok(())
/// # }
/// ```
#[must_use = "does nothing until sent"]
pub struct DeployBuilder<'a, P> {
    provider: P,
    initial_state: Option<ContractState<InMemoryDB>>,
    constructor: Option<Constructor>,
    constructor_args: Vec<(&'a str, crate::runtime::Value)>,
    witnesses: Box<dyn crate::runtime::WitnessProvider + 'a>,
    initial_private_state: Vec<u8>,
    zk_config: Option<Arc<dyn ZkConfigProvider>>,
    deploy_timeout: Duration,
    maintenance_authority: Option<(Vec<ContractMaintenanceVerifyingKey>, u32)>,
    declared_circuits: Option<Vec<String>>,
    declares_witnesses: bool,
    ttl: Option<Duration>,
}

impl<'a, P> DeployBuilder<'a, P> {
    pub(crate) fn new(provider: P) -> Self {
        Self {
            provider,
            initial_state: None,
            constructor: None,
            constructor_args: Vec::new(),
            witnesses: Box::new(crate::runtime::NoWitnesses),
            initial_private_state: Vec::new(),
            zk_config: None,
            deploy_timeout: Duration::from_secs(60),
            maintenance_authority: None,
            declared_circuits: None,
            declares_witnesses: false,
            ttl: None,
        }
    }

    /// Record whether this contract declares witnesses, so calls on the
    /// resulting handle refuse to build without a private-state provider.
    /// Generated contracts set this from the compiled artifact.
    pub fn with_declared_witnesses(mut self, declares_witnesses: bool) -> Self {
        self.declares_witnesses = declares_witnesses;
        self
    }

    /// Declare the circuits this contract defines, so deployment registers
    /// exactly those entry points.
    ///
    /// Generated contracts set this from the compiled artifact. Without it the
    /// deployed operation set is whatever verifier keys happen to sit in the
    /// artifact directory, which makes a stale file a bogus entry point and a
    /// key that failed to build a silently missing one.
    pub fn with_declared_circuits(
        mut self,
        circuits: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        self.declared_circuits = Some(circuits.into_iter().map(Into::into).collect());
        self
    }

    /// Deploy `state` as it is, and skip the constructor.
    ///
    /// Accepts anything that converts to `ContractState<InMemoryDB>`, including
    /// the generated `LedgerInitialState` (via its `Into` impl).
    pub fn with_initial_state(mut self, state: impl Into<ContractState<InMemoryDB>>) -> Self {
        self.initial_state = Some(state.into());
        self
    }

    /// Run `constructor` before any proof, and deploy the state that it leaves.
    ///
    /// `ownPublicKey()` returns the wallet's coin public key, and the clock
    /// checks read the wall-clock time. `kernel.self()` fails, because the
    /// contract gets its address from the deploy. The generated
    /// `Contract::deploy` sets the contract's constructor.
    pub fn with_constructor(mut self, constructor: Constructor) -> Self {
        self.constructor = Some(constructor);
        self
    }

    /// Set the arguments of the constructor, as (source name, value) pairs.
    /// The generated `with_constructor_args` takes them typed.
    pub fn with_constructor_args(mut self, args: Vec<(&'a str, crate::runtime::Value)>) -> Self {
        self.constructor_args = args;
        self
    }

    /// Answer the witness calls of the constructor with `witnesses`.
    pub fn with_witnesses(mut self, witnesses: impl crate::runtime::WitnessProvider + 'a) -> Self {
        self.witnesses = Box::new(witnesses);
        self
    }

    /// Set the private state that the constructor's witnesses start from.
    ///
    /// The deploy records the private state that the constructor leaves, or
    /// this one when it runs no constructor, as the first snapshot of the new
    /// contract. The snapshot is `Pending` until
    /// [`PendingDeploy::get_receipt`] settles it, and the first call starts
    /// from it. An empty private state, the default, is the witnesses'
    /// `Default`, and the deploy records nothing.
    pub fn with_initial_private_state(mut self, private_state: Vec<u8>) -> Self {
        self.initial_private_state = private_state;
        self
    }

    /// Set the source of the contract's compiled ZK artifacts (prover/verifier
    /// keys, ZKIR). Accepts a compiled-contract directory path (`"compiled"`, a
    /// `PathBuf`, …) or any custom [`ZkConfigProvider`] wrapped in an `Arc` — see
    /// [`IntoZkConfig`]. Required for deployment and on-chain circuit calls.
    pub fn with_zk_config(mut self, zk_config: impl IntoZkConfig) -> Self {
        self.zk_config = Some(zk_config.into_zk_config());
        self
    }

    /// Set the deadline of [`PendingDeploy::into_contract`] (default: 60s).
    ///
    /// The deadline starts when `into_contract` starts, after `send` returns.
    /// It bounds the best-block wait that `into_contract` does when no
    /// [`PendingDeploy::get_receipt`] ran before it, and then the read of the
    /// deployed contract. An explicit `get_receipt` has no deadline. See
    /// [`PendingTx`] to bound one with `tokio::time::timeout`.
    pub fn with_deploy_timeout(mut self, timeout: Duration) -> Self {
        self.deploy_timeout = timeout;
        self
    }

    /// Keep the deploy transaction valid for `ttl` after the chain time of
    /// the fill, as
    /// [`TransactionRequest::with_ttl`](midnight_types::TransactionRequest::with_ttl)
    /// describes. For a `ttl` that the chain refuses, [`Self::send`] fails
    /// with [`ContractError::Provider`], which carries
    /// [`WalletError::TtlOutOfRange`](midnight_types::WalletError::TtlOutOfRange).
    pub fn with_ttl(mut self, ttl: Duration) -> Self {
        self.ttl = Some(ttl);
        self
    }

    /// Make the deployed contract governable by setting its maintenance
    /// authority to `committee` (the verifying keys allowed to authorize
    /// updates) with the given `threshold` (how many must sign).
    ///
    /// The SDK stores no signing key: each committee member keeps their own and
    /// signs maintenance operations externally (see
    /// [`Contract::maintenance`]). For a single-owner contract with a Schnorr
    /// key, pass `vec![ContractMaintenanceVerifyingKey::Schnorr(key.verifying_key())]`
    /// and `1`. A committee can mix Schnorr and ECDSA members.
    ///
    /// Without this the contract deploys with an empty committee and can never
    /// accept a maintenance update (verifier-key rotation, authority
    /// replacement).
    pub fn with_maintenance_authority(
        mut self,
        committee: Vec<ContractMaintenanceVerifyingKey>,
        threshold: u32,
    ) -> Self {
        self.maintenance_authority = Some((committee, threshold));
        self
    }
}

impl<P> DeployBuilder<'_, P>
where
    P: AsMidnightProvider + Send,
    P::Wallet: MidnightWallet,
{
    /// Fill, fund, prove, sign and send the deploy transaction without waiting
    /// for inclusion.
    ///
    /// Returns a [`PendingDeploy`] handle on which you can call
    /// [`PendingDeploy::get_receipt`] to wait for finality, then
    /// [`PendingDeploy::into_contract`] to read the deployed contract and
    /// obtain the [`Contract`]. Each wait fails with
    /// [`ContractError::TransactionFailed`] when the chain did not apply the
    /// deploy. `into_contract` waits for the best block itself when no
    /// `get_receipt` ran before it.
    ///
    /// Before the submit, the deploy records its private state as a `Pending`
    /// snapshot (see [`with_initial_private_state`](Self::with_initial_private_state)).
    /// The fee Dust that its build reserved goes back to the wallet when the
    /// node never gets the deploy, or when a wait reads
    /// [`SubmitError::Invalid`](midnight_provider::SubmitError::Invalid).
    /// [`ContractError::Provider`] carries the error of a fill.
    ///
    /// # Errors
    ///
    /// - [`ContractError::Construction`], before any proof, when the builder
    ///   has no zk config, no state and no constructor, or a missing
    ///   constructor argument. Also when the constructor has an effect that the
    ///   deploy does not carry, or when a private state to record has no
    ///   private-state store.
    /// - [`ContractError::Interpreter`], before any proof, when the
    ///   constructor or a witness fails, or when the constructor reads
    ///   `kernel.self()`.
    /// - [`ContractError::Provider`] when a wallet query, the build or the
    ///   proof fails.
    /// - [`ContractError::PendingSnapshotFailed`] when the store cannot record
    ///   the snapshot. The deploy submits nothing.
    /// - [`ContractError::SubmissionWait`] when the submit fails.
    pub async fn send(self) -> Result<PendingDeploy<P>, ContractError> {
        // Boxed; see the frame-size note on `MidnightProvider::fund_prove_sign`.
        Box::pin(self.send_inner()).await
    }

    async fn send_inner(self) -> Result<PendingDeploy<P>, ContractError> {
        let provider = self.provider.as_midnight_provider();

        let zk_config = self.zk_config.ok_or_else(missing_zk_config)?;

        let (state, private_state) = match (self.initial_state, self.constructor) {
            (Some(state), _) => (state, self.initial_private_state),
            (None, Some(constructor)) => {
                constructor.check_args(&self.constructor_args)?;
                let coin_public_key = provider.wallet().shielded_recipient().coin_public_key;
                constructor.run(
                    &self.constructor_args,
                    &*self.witnesses,
                    self.initial_private_state,
                    coin_public_key,
                    crate::local::block_timestamp(std::time::SystemTime::now()),
                )?
            }
            (None, None) => {
                return Err(ContractError::Construction(
                    "missing initial_state, call .with_initial_state(...) on the builder".into(),
                ));
            }
        };
        let store = provider.private_state();
        require_store_for_private_state(&private_state, store.is_some())?;

        let mut state = populate_verifier_keys(state, &zk_config, self.declared_circuits).await?;

        // Stamp the maintenance authority committee into the deployed state, if
        // requested. No signing key is stored — members sign ops externally.
        if let Some((committee, threshold)) = self.maintenance_authority {
            crate::maintenance::validate_committee(&committee, threshold)?;
            state = crate::maintenance::set_maintenance_authority(state, committee, threshold);
        }

        // Boxed; see the frame-size note on `MidnightProvider::fund_prove_sign`.
        let result = Box::pin(crate::ledger::deploy::deploy_funded(
            provider, &state, self.ttl,
        ))
        .await?;
        let address = result.address_hex();
        let prepared = Box::pin(provider.prepare(result.transaction)).await?;
        // The address is new, so its journal is empty.
        let private_state = PrivateStateChange {
            baseline: Vec::new(),
            after: private_state,
            depends_on: None,
        };
        let (pending, snapshot) =
            record_and_submit(&address, prepared, private_state, store).await?;

        Ok(PendingDeploy {
            stage: DeployStage::Sent(pending),
            address,
            zk_config,
            provider: self.provider,
            deploy_timeout: self.deploy_timeout,
            declares_witnesses: self.declares_witnesses,
            snapshot,
        })
    }
}

// ---------------------------------------------------------------------------
// PendingDeploy: handle for an in-flight deploy transaction.
// ---------------------------------------------------------------------------

/// Handle to an in-flight deploy. Returned by [`DeployBuilder::send`].
///
/// [`get_receipt`](Self::get_receipt) waits for the deploy to reach a
/// finalized block and settles the deploy's private-state snapshot.
/// [`into_contract`](Self::into_contract) reads the deployed contract from the
/// node and returns the [`Contract`]. With no `get_receipt` before it, it
/// waits for the best block only, and leaves the snapshot `Pending`.
pub struct PendingDeploy<P> {
    stage: DeployStage,
    address: String,
    zk_config: Arc<dyn ZkConfigProvider>,
    provider: P,
    deploy_timeout: Duration,
    declares_witnesses: bool,
    /// The deploy's `Pending` snapshot, until `get_receipt` settles it. `None`
    /// when the deploy recorded none.
    snapshot: Option<NextPrivateState>,
}

/// How far a deploy has come.
enum DeployStage {
    /// The node has the deploy, and no wait has seen it final.
    Sent(PendingTx),
    /// The chain applied the deploy in this finalized block. `into_contract`
    /// reads the contract there with no wait of its own.
    Final(TransactionReceipt),
}

impl<P> PendingDeploy<P> {
    /// The contract address the deploy will produce.
    pub fn address(&self) -> &str {
        &self.address
    }

    /// The hash of the submitted extrinsic. Format it with `{:x}` for its hex
    /// digest.
    pub fn extrinsic_hash(&self) -> ExtrinsicHash {
        match &self.stage {
            DeployStage::Sent(pending) => pending.extrinsic_hash(),
            DeployStage::Final(receipt) => receipt.extrinsic_hash,
        }
    }

    /// The hash of the Midnight transaction the deploy extrinsic carries. See
    /// [`PendingTx::transaction_hash`].
    pub fn transaction_hash(&self) -> TransactionHash {
        match &self.stage {
            DeployStage::Sent(pending) => pending.transaction_hash(),
            DeployStage::Final(receipt) => receipt.transaction_hash,
        }
    }

    /// Wait until the deploy transaction is in a finalized block, and return
    /// its receipt when the chain applied it there.
    ///
    /// Consumes `self` and returns it back, so a caller can chain
    /// [`into_contract`](Self::into_contract), which then reads the contract
    /// at the receipt's block with no wait of its own. A second call returns
    /// the same receipt. See [`PendingTx::get_receipt`] for the wait.
    ///
    /// The wait settles the deploy's private-state snapshot as a call's wait
    /// does: an applied deploy confirms it, and a deploy that the chain did not
    /// apply drops it.
    ///
    /// # Errors
    ///
    /// The errors of [`PendingCall::get_receipt`]. An `Err` consumes the handle.
    /// [`ContractError::SubmissionWait`] names the address of a contract that
    /// can still land.
    pub async fn get_receipt(self) -> Result<(TransactionReceipt, Self), ContractError> {
        let Self {
            stage,
            address,
            zk_config,
            provider,
            deploy_timeout,
            declares_witnesses,
            mut snapshot,
        } = self;
        let receipt = match stage {
            DeployStage::Final(receipt) => receipt,
            DeployStage::Sent(pending) => {
                let extrinsic_hash = pending.extrinsic_hash();
                let transaction_hash = pending.transaction_hash();
                let waited = pending.get_receipt().await;
                settle(
                    &address,
                    snapshot.take(),
                    extrinsic_hash,
                    transaction_hash,
                    waited,
                )
                .await?
            }
        };
        Ok((
            receipt,
            Self {
                stage: DeployStage::Final(receipt),
                address,
                zk_config,
                provider,
                deploy_timeout,
                declares_witnesses,
                snapshot,
            },
        ))
    }
}

impl<P> PendingDeploy<P>
where
    P: AsMidnightProvider + Send,
{
    /// Read the deployed contract from the node, at the block that applied the
    /// deploy, and return the [`Contract`].
    ///
    /// When no [`get_receipt`](Self::get_receipt) ran before it,
    /// `into_contract` first waits for the best block itself. That verdict is
    /// provisional, and the wait leaves the deploy's private-state snapshot
    /// `Pending`. One deadline, the deploy timeout from
    /// [`DeployBuilder::with_deploy_timeout`], bounds that wait and the read
    /// together.
    ///
    /// # Errors
    ///
    /// - [`ContractError::TransactionFailed`] when its own wait finds that the
    ///   chain did not apply the deploy.
    /// - [`ContractError::DeployTimeout`] when the deadline passes first. Its
    ///   `in_block` tells which stage timed out, and so which recovery applies.
    ///   A read that fails runs again until the deadline, so a failed read
    ///   also gives this error.
    /// - [`ContractError::NotFound`] when the node holds no contract at
    ///   [`address`](Self::address) in the block that applied the deploy.
    /// - [`ContractError::StateFetch`] when the node returns a contract state
    ///   that does not decode.
    /// - [`ContractError::SubmissionWait`] when its own wait fails with no
    ///   verdict. It names the address of a contract that can still land.
    pub async fn into_contract(self) -> Result<Contract<P>, ContractError> {
        let Self {
            stage,
            address,
            zk_config,
            provider,
            deploy_timeout,
            declares_witnesses,
            snapshot,
        } = self;
        let start = tokio::time::Instant::now();
        let receipt = match stage {
            DeployStage::Final(receipt) => receipt,
            DeployStage::Sent(pending) => {
                let extrinsic_hash = pending.extrinsic_hash();
                let transaction_hash = pending.transaction_hash();
                match tokio::time::timeout(deploy_timeout, pending.best_block_receipt()).await {
                    Ok(waited) => waited.map_err(|error| {
                        wait_failed(
                            &address,
                            extrinsic_hash,
                            transaction_hash,
                            snapshot.is_some(),
                            error,
                        )
                    })?,
                    Err(_elapsed) => {
                        return Err(ContractError::DeployTimeout {
                            address,
                            transaction_hash,
                            timeout: deploy_timeout,
                            in_block: None,
                        });
                    }
                }
            }
        };
        deployed_state(
            provider.as_midnight_provider(),
            &address,
            receipt,
            deploy_timeout.saturating_sub(start.elapsed()),
            deploy_timeout,
        )
        .await?;

        Ok(Contract {
            address,
            zk_config: Some(zk_config),
            provider,
            at_block: None,
            declares_witnesses,
        })
    }
}

// ---------------------------------------------------------------------------
// ConnectBuilder — typestate builder for connecting to a deployed contract.
// ---------------------------------------------------------------------------

/// Builder for referencing an already-deployed contract.
///
/// Typically accessed via `Contract::at(&provider, address)`. Call `.build()`
/// to get the `Contract<P>` handle. This is fully synchronous, no network
/// calls are made.
///
/// # Example
///
/// ```rust,no_run
/// # mod counter {
/// #     compact_bindgen::contract!("../../devnet/contracts/counter/compiled/compiler/analyzed-ir.sexp");
/// # }
/// # fn connect(provider: midnight_provider::MidnightProvider<midnight_wallet::Wallet>, address: &str) {
/// let contract = counter::Contract::at(&provider, address)
///     .with_zk_config(counter::ZK_CONFIG_DIR)
///     .build();
/// # }
/// ```
#[must_use = "call .build() to get the contract handle"]
pub struct ConnectBuilder<P> {
    provider: P,
    address: String,
    zk_config: Option<Arc<dyn ZkConfigProvider>>,
    at_block: Option<BlockHash>,
    declares_witnesses: bool,
}

impl<P> ConnectBuilder<P> {
    pub(crate) fn new(provider: P, address: impl IntoContractAddress) -> Self {
        Self {
            provider,
            address: address.into_contract_address_string(),
            zk_config: None,
            at_block: None,
            declares_witnesses: false,
        }
    }

    /// Record whether this contract declares witnesses, so a call can refuse to
    /// build without a private-state provider. Generated contracts set this
    /// from the compiled artifact.
    pub fn with_declared_witnesses(mut self, declares_witnesses: bool) -> Self {
        self.declares_witnesses = declares_witnesses;
        self
    }

    /// Set the source of the contract's compiled ZK artifacts (prover/verifier
    /// keys, ZKIR). Accepts a compiled-contract directory path (`"compiled"`, a
    /// `PathBuf`, …) or any custom [`ZkConfigProvider`] wrapped in an `Arc` — see
    /// [`IntoZkConfig`]. Required for on-chain circuit calls after connecting.
    pub fn with_zk_config(mut self, zk_config: impl IntoZkConfig) -> Self {
        self.zk_config = Some(zk_config.into_zk_config());
        self
    }

    /// Pin the state reads and the circuit calls to the block `hash`.
    /// Default is the node's best block. A circuit call runs at the time of
    /// that block. [`Contract::indexer_events_at`] takes its own block and
    /// ignores the pin. A circuit call or a full state read pinned to a block
    /// before the chain's hard fork to ledger 9 fails with
    /// [`ContractError::StateFetch`], which names the ledger 8 tag
    /// `contract-state[v6]`.
    pub fn at_block(mut self, hash: BlockHash) -> Self {
        self.at_block = Some(hash);
        self
    }

    /// Build the contract handle.
    ///
    /// This is synchronous. No network calls are made.
    pub fn build(self) -> Contract<P>
    where
        P: AsMidnightProvider,
    {
        Contract {
            address: self.address,
            zk_config: self.zk_config,
            provider: self.provider,
            at_block: self.at_block,
            declares_witnesses: self.declares_witnesses,
        }
    }
}

// ---------------------------------------------------------------------------
// Contract — a deployed contract handle
// ---------------------------------------------------------------------------

/// A deployed contract instance bound to a provider.
///
/// This is a stateless, immutable handle. It does not cache contract state.
/// Each circuit call reads the state and the block time from the node RPC
/// at one block: the `at_block` pin, else the node's best block. Ledger
/// queries go through the node RPC directly.
pub struct Contract<P> {
    address: String,
    zk_config: Option<Arc<dyn ZkConfigProvider>>,
    provider: P,
    /// Optional block pin of the state reads and the circuit calls. `None`
    /// means the node's best block.
    at_block: Option<BlockHash>,
    /// Whether the compiled contract declares witnesses, and so needs a
    /// private-state provider for its calls to be meaningful.
    declares_witnesses: bool,
}

impl<P: Clone> Clone for Contract<P> {
    fn clone(&self) -> Self {
        Self {
            address: self.address.clone(),
            zk_config: self.zk_config.clone(),
            provider: self.provider.clone(),
            at_block: self.at_block,
            declares_witnesses: self.declares_witnesses,
        }
    }
}

impl<P> std::fmt::Debug for Contract<P> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Contract")
            .field("address", &self.address)
            .finish_non_exhaustive()
    }
}

impl Contract<()> {
    /// Start building a deployment for this contract.
    ///
    /// `provider` can be an owned or borrowed `MidnightProvider`. The provider
    /// must have a synced wallet attached via `MidnightProvider::with_wallet`.
    pub fn deploy<'a, P>(provider: P) -> DeployBuilder<'a, P>
    where
        P: AsMidnightProvider,
    {
        DeployBuilder::new(provider)
    }

    /// Create a handle for an already-deployed contract at the given contract
    /// address: a hex string or a typed
    /// [`ContractAddress`](crate::ContractAddress) (see
    /// [`IntoContractAddress`]).
    ///
    /// This is synchronous, no network calls are made. Use `deploy()` to
    /// deploy a new contract.
    ///
    /// `provider` can be an owned or borrowed `MidnightProvider`.
    pub fn at<P>(provider: P, address: impl IntoContractAddress) -> ConnectBuilder<P>
    where
        P: AsMidnightProvider,
    {
        ConnectBuilder::new(provider, address)
    }
}

impl<P> Contract<P> {
    /// The contract's on-chain address (hex string).
    pub fn address(&self) -> &str {
        &self.address
    }

    /// Reference to the provider.
    pub fn provider(&self) -> &P {
        &self.provider
    }

    /// The block pin of the state reads and the circuit calls. `None` means
    /// the node's best block.
    pub fn at_block(&self) -> Option<BlockHash> {
        self.at_block
    }

    /// Maintenance / governance operations for this contract (verifier-key
    /// rotation, authority replacement). See
    /// [`ContractMaintenance`](crate::ContractMaintenance).
    ///
    /// Operations are signed externally by the committee members set at deploy
    /// via [`DeployBuilder::with_maintenance_authority`]; the SDK holds no key.
    /// Use [`Self::maintenance_authority`] to read the current committee.
    pub fn maintenance(&self) -> crate::maintenance::ContractMaintenance<'_, P>
    where
        P: AsMidnightProvider,
    {
        crate::maintenance::ContractMaintenance::new(self)
    }

    /// Read the contract's current maintenance authority (committee, threshold,
    /// and counter) from on-chain state.
    ///
    /// Use it to find your position in the committee — the index you sign at
    /// when calling [`PreparedMaintenance::add_signature`](crate::PreparedMaintenance::add_signature):
    ///
    /// ```rust,no_run
    /// # async fn find_index(
    /// #     contract: &midnight_contract::Contract<midnight_provider::MidnightProvider<midnight_wallet::Wallet>>,
    /// #     my_key: &midnight_contract::schnorr::SigningKey,
    /// # ) -> Result<(), midnight_contract::ContractError> {
    /// use midnight_contract::ContractMaintenanceVerifyingKey;
    ///
    /// let authority = contract.maintenance_authority().await?;
    /// let me = ContractMaintenanceVerifyingKey::Schnorr(my_key.verifying_key());
    /// let my_index = authority.committee.iter().position(|member| *member == me);
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// - [`ContractError::InvalidContractAddress`] when the handle's contract
    ///   address does not parse. This check comes before any query to the
    ///   node.
    /// - [`ContractError::NotFound`] when the node has no contract at the
    ///   address.
    /// - [`ContractError::StateFetch`] when the node's contract state does not
    ///   decode.
    /// - [`ContractError::Provider`] when the state query fails.
    pub async fn maintenance_authority(
        &self,
    ) -> Result<midnight_typed_state::ContractMaintenanceAuthority, ContractError>
    where
        P: AsMidnightProvider,
    {
        crate::address::parse_contract_address(&self.address)?;
        Ok(self.fetch_state().await?.maintenance_authority)
    }

    /// Fetch the contract's `ContractState`, honoring the handle's `at_block`
    /// pin (the node's best block when unpinned), through the node RPC.
    async fn fetch_state(&self) -> Result<ContractState<InMemoryDB>, ContractError>
    where
        P: AsMidnightProvider,
    {
        let provider = self.provider.as_midnight_provider();
        crate::state::fetch_state(provider, &self.address, self.at_block).await
    }

    /// Run a circuit call locally, with no proof, fee or transaction.
    ///
    /// It returns the circuit's value, the contract state after the call and
    /// the events that the circuit emitted.
    /// It does the work of a call before the build. It reads the state and
    /// the block time at the node's best block (or at the `at_block` pin), and
    /// runs the circuit IR locally at that time. The witnesses start from the
    /// head of the private-state journal. The run writes no journal entry,
    /// reserves no input, makes no proof and submits nothing.
    ///
    /// The provider needs a wallet only for a circuit that calls
    /// `ownPublicKey()`, which returns the wallet's coin public key. The
    /// handle needs no zk config.
    ///
    /// # Errors
    ///
    /// - [`ContractError::InvalidContractAddress`] when the handle's contract
    ///   address does not parse.
    /// - [`ContractError::Construction`] when the contract declares witnesses
    ///   and the provider has no private-state store.
    /// - [`ContractError::NotFound`] when the node has no contract at the
    ///   address.
    /// - [`ContractError::StateFetch`] when the node's contract state does not
    ///   decode.
    /// - [`ContractError::PrivateState`] when the store cannot read the
    ///   journal head.
    /// - [`ContractError::Interpreter`] when the circuit or a witness fails,
    ///   or when an argument does not encode. With no wallet on the provider,
    ///   a circuit that calls `ownPublicKey()` fails with this error.
    /// - [`ContractError::Provider`] when the read of the state or the block
    ///   time fails.
    #[doc(hidden)]
    pub async fn simulate_with(
        &self,
        circuit: &compact_analyzed_ir::Circuit,
        program: &compact_interpreter::Program<'_>,
        args: &[(&str, crate::runtime::Value)],
        witnesses: &dyn crate::runtime::WitnessProvider,
    ) -> Result<Simulated<crate::runtime::Value, ContractState<InMemoryDB>>, ContractError>
    where
        P: AsMidnightProvider,
    {
        // Boxed; see the frame-size note on `MidnightProvider::fund_prove_sign`.
        Box::pin(self.simulate_with_inner(circuit, program, args, witnesses)).await
    }

    async fn simulate_with_inner(
        &self,
        circuit: &compact_analyzed_ir::Circuit,
        program: &compact_interpreter::Program<'_>,
        args: &[(&str, crate::runtime::Value)],
        witnesses: &dyn crate::runtime::WitnessProvider,
    ) -> Result<Simulated<crate::runtime::Value, ContractState<InMemoryDB>>, ContractError>
    where
        P: AsMidnightProvider,
    {
        let provider = self.provider.as_midnight_provider();
        let address = crate::address::parse_contract_address(&self.address)?;

        let store = provider.private_state();
        require_private_state_for_witnesses(self.declares_witnesses, store.is_some())?;

        let state = crate::state::state_at_block(provider, &self.address, self.at_block).await?;

        let (mut private_state, _) = self.witness_baseline(store.as_deref()).await?;
        let coin_public_key = provider.coin_public_key();

        let run = crate::call::run_call(
            circuit,
            program,
            &state.contract_state,
            state.time,
            Some(address),
            args,
            witnesses,
            Some(&mut private_state),
            coin_public_key,
        )?;
        Ok(Simulated {
            value: run.result,
            ledger: run.state,
            block_hash: state.hash,
            events: run.events,
        })
    }

    /// Fill, fund, prove and sign a circuit call with no Dust fee, for another
    /// wallet to pay. Send nothing.
    ///
    /// A send refuses the transaction. Read its bytes with
    /// [`TxEnvelope::into_bytes`] and hand them to the payer, who completes
    /// them with `TransactionRequest::sponsor`, alone or after a
    /// [`merge_transactions`](midnight_provider::merge_transactions) with
    /// other transactions.
    ///
    /// The call records no private-state snapshot. When the witnesses change
    /// the private state, [`FeeLessCall::next_private_state`] holds the new
    /// state, for the caller to [`record`](NextPrivateState::record) after the
    /// payer's transaction applied. The build
    /// reserves the wallet inputs that the transaction spends, as
    /// [`Self::send_call_with`] does. A drop of the transaction hands them
    /// back. Its bytes keep them reserved until a sync sees the chain spend
    /// them, or until their TTL passes.
    ///
    /// # Errors
    ///
    /// - [`ContractError::InvalidContractAddress`] when the handle's contract
    ///   address does not parse.
    /// - [`ContractError::Construction`] when the contract declares witnesses
    ///   and the provider has no private-state store, or when the handle has
    ///   no zk config. Both checks come before any query to the node. It is
    ///   also the error when the zk config cannot read the circuit's verifier
    ///   key. That read comes after the state query and before the circuit
    ///   runs.
    /// - [`ContractError::NotFound`] when the node has no contract at the
    ///   address.
    /// - [`ContractError::StateFetch`] when the node's contract state does not
    ///   decode.
    /// - [`ContractError::VerifierKeyMismatch`] when the contract state does
    ///   not hold the circuit's local verifier key. The call reserves no input
    ///   and makes no proof.
    /// - [`ContractError::PrivateState`] when the store cannot read the
    ///   journal head.
    /// - [`ContractError::Interpreter`] when the circuit or a witness fails,
    ///   or when an argument does not encode.
    /// - [`ContractError::Serialization`] when the transaction or one of its
    ///   ledger values does not serialize.
    /// - [`ContractError::Provider`] when the read of the state or the block
    ///   time, or the fill fails.
    #[doc(hidden)]
    #[expect(
        clippy::too_many_arguments,
        reason = "the inputs of a call, as the generated call builder holds them"
    )]
    pub async fn without_fee_call_with(
        &self,
        circuit: &compact_analyzed_ir::Circuit,
        program: &compact_interpreter::Program<'_>,
        circuit_name: &str,
        args: &[(&str, crate::runtime::Value)],
        witnesses: &dyn crate::runtime::WitnessProvider,
        coin_encryption_keys: &[crate::ShieldedRecipient],
        shielded: crate::call::ShieldedInputs,
        ttl: Option<Duration>,
    ) -> Result<FeeLessCall, ContractError>
    where
        P: AsMidnightProvider,
        P::Wallet: MidnightWallet,
    {
        // Boxed; see the frame-size note on `MidnightProvider::fund_prove_sign`.
        Box::pin(self.without_fee_call_with_inner(
            circuit,
            program,
            circuit_name,
            args,
            witnesses,
            coin_encryption_keys,
            shielded,
            ttl,
        ))
        .await
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "the arguments of `without_fee_call_with`"
    )]
    async fn without_fee_call_with_inner(
        &self,
        circuit: &compact_analyzed_ir::Circuit,
        program: &compact_interpreter::Program<'_>,
        circuit_name: &str,
        args: &[(&str, crate::runtime::Value)],
        witnesses: &dyn crate::runtime::WitnessProvider,
        coin_encryption_keys: &[crate::ShieldedRecipient],
        shielded: crate::call::ShieldedInputs,
        ttl: Option<Duration>,
    ) -> Result<FeeLessCall, ContractError>
    where
        P: AsMidnightProvider,
        P::Wallet: MidnightWallet,
    {
        let store = self.provider.as_midnight_provider().private_state();
        require_private_state_for_witnesses(self.declares_witnesses, store.is_some())?;

        let ran = Box::pin(self.run_for_build(
            circuit,
            program,
            circuit_name,
            args,
            witnesses,
            store.as_deref(),
        ))
        .await?;

        let (built, _result) = Box::pin(self.build_call(
            ran,
            circuit,
            circuit_name,
            args,
            coin_encryption_keys,
            shielded,
            ttl,
            false,
        ))
        .await?;
        let BuiltCall {
            transaction,
            private_state,
        } = built;
        Ok(FeeLessCall {
            tx: transaction,
            next_private_state: private_state.into_next(store, &self.address),
        })
    }

    /// The head of the contract's private-state journal, which the witnesses
    /// start from, and the extrinsic that wrote it. With no `store`, or an
    /// empty journal, the witnesses start from an empty buffer.
    async fn witness_baseline(
        &self,
        store: Option<&dyn PrivateStateProvider>,
    ) -> Result<(Vec<u8>, Option<[u8; 32]>), ContractError> {
        let Some(store) = store else {
            return Ok((Vec::new(), None));
        };
        // `head_with_extrinsic` returns both fields from a single underlying
        // read, so a concurrent `append_pending` can't produce a torn read
        // where data and extrinsic_hash come from different journal versions.
        Ok(match store.head_with_extrinsic(&self.address).await? {
            Some((data, ext)) => (data, Some(ext)),
            None => (Vec::new(), None),
        })
    }

    /// Run the circuit on the state at the handle's block, for a call that the
    /// provider's wallet builds next. The witnesses start from the head of
    /// `store`'s journal.
    ///
    /// `ownPublicKey()` returns the coin public key of the wallet. The run
    /// reserves no input and makes no proof, so a failed `assert` costs no
    /// resync and no proof. Before the run, it checks the circuit's local
    /// verifier key against the state.
    async fn run_for_build(
        &self,
        circuit: &compact_analyzed_ir::Circuit,
        program: &compact_interpreter::Program<'_>,
        circuit_name: &str,
        args: &[(&str, crate::runtime::Value)],
        witnesses: &dyn crate::runtime::WitnessProvider,
        store: Option<&dyn PrivateStateProvider>,
    ) -> Result<RanCall, ContractError>
    where
        P: AsMidnightProvider,
        P::Wallet: MidnightWallet,
    {
        let provider = self.provider.as_midnight_provider();
        let address = crate::address::parse_contract_address(&self.address)?;
        let zk_config = self.zk_config.clone().ok_or_else(missing_zk_config)?;
        let state = crate::state::state_at_block(provider, &self.address, self.at_block).await?;
        let circuit_id = circuit_name.to_owned();
        let verifier_key = crate::zk_config::read_blocking(&zk_config, move |zk_config| {
            zk_config.verifier_key(&circuit_id)
        })
        .await
        .map_err(|e| ContractError::Construction(format!("verifier key {circuit_name}: {e}")))?;
        crate::state::check_verifier_key(&state.contract_state, circuit_name, &verifier_key)?;
        let (baseline, depends_on) = self.witness_baseline(store).await?;
        let coin_public_key = provider.wallet().shielded_recipient().coin_public_key;

        let mut private_state = baseline.clone();
        let exec_result = crate::call::run_call(
            circuit,
            program,
            &state.contract_state,
            state.time,
            Some(address),
            args,
            witnesses,
            Some(&mut private_state),
            Some(coin_public_key),
        )?;
        Ok(RanCall {
            state,
            address,
            zk_config,
            verifier_key,
            exec_result,
            private_state: PrivateStateChange {
                baseline,
                after: private_state,
                depends_on,
            },
        })
    }

    /// Build the proven transaction of a call that ran. When `pay_fees` is
    /// false the transaction is left fee-less. Returns the built call, with the
    /// wallet inputs that its build reserved, and the circuit's raw result.
    #[expect(
        clippy::too_many_arguments,
        reason = "the inputs of a call, as `without_fee_call_with` and `send_call_with` take them"
    )]
    async fn build_call(
        &self,
        ran: RanCall,
        circuit: &compact_analyzed_ir::Circuit,
        circuit_name: &str,
        args: &[(&str, crate::runtime::Value)],
        coin_encryption_keys: &[crate::ShieldedRecipient],
        shielded: crate::call::ShieldedInputs,
        ttl: Option<Duration>,
        pay_fees: bool,
    ) -> Result<(BuiltCall, crate::runtime::Value), ContractError>
    where
        P: AsMidnightProvider,
        P::Wallet: MidnightWallet,
    {
        // Boxed; see the frame-size note on `MidnightProvider::fund_prove_sign`.
        let transaction = Box::pin(crate::ledger::call::call_transaction(
            self.provider.as_midnight_provider(),
            circuit,
            args,
            &ran.exec_result,
            &ran.state.contract_state,
            ran.state.time,
            circuit_name,
            ran.address,
            ran.zk_config,
            &ran.verifier_key,
            coin_encryption_keys,
            shielded,
            ttl,
            pay_fees,
        ))
        .await?;
        Ok((
            BuiltCall {
                transaction,
                private_state: ran.private_state,
            },
            ran.exec_result.result,
        ))
    }

    /// Submit a circuit call, and return a [`PendingCall`] before the chain's
    /// verdict.
    ///
    /// It runs the circuit, builds and proves the funded transaction, and
    /// builds its extrinsic. Then it decodes the circuit's result with `decode`, records
    /// the private-state snapshot as `Pending`, and submits. A result that does
    /// not decode stops the call before the store records a snapshot and before
    /// the node gets the transaction. Call [`PendingCall::get_receipt`] to
    /// finish the call.
    ///
    /// # Errors
    ///
    /// - [`ContractError::InvalidContractAddress`] when the handle's contract
    ///   address does not parse.
    /// - [`ContractError::NotFound`] when the node has no contract at the
    ///   address.
    /// - [`ContractError::StateFetch`] when the node's contract state does not
    ///   decode.
    /// - [`ContractError::VerifierKeyMismatch`] when the contract state does
    ///   not hold the circuit's local verifier key. The call reserves no input
    ///   and makes no proof.
    /// - [`ContractError::PrivateState`] when the store cannot read the
    ///   journal head.
    /// - [`ContractError::Interpreter`] when the circuit or a witness fails,
    ///   or when an argument does not encode.
    /// - [`ContractError::Construction`] when the call transaction cannot be
    ///   made. For example, the handle has no zk config, or a contract with
    ///   witnesses has no private-state store.
    /// - [`ContractError::Serialization`] when the transaction or one of its
    ///   ledger values does not serialize.
    /// - [`ContractError::Provider`] when the read of the state or the block
    ///   time, the build or the proof fails. It is also the error when the
    ///   connection to the node or the build of the extrinsic fails. The call
    ///   records no snapshot and submits nothing.
    /// - The error of `decode` when the circuit's result does not decode. For
    ///   a generated call builder, that is [`ContractError::Interpreter`].
    ///   The call records no snapshot and submits nothing.
    /// - [`ContractError::PendingSnapshotFailed`] when the store cannot record
    ///   the snapshot. The call submits nothing.
    /// - [`ContractError::SubmissionWait`] when the submit call fails with
    ///   [`SubmitError::SubmitRpc`](midnight_provider::SubmitError::SubmitRpc).
    ///   The `Pending` snapshot stays, because the node can still hold the
    ///   transaction. The variant says how to reconcile it.
    ///
    /// The build reserves the wallet inputs that the transaction spends: the
    /// fee Dust, the coins of `shielded`, and the coins and UTXOs that the
    /// wallet selects for what the call takes from it. An error before the
    /// submit hands them back before it returns. A wait on the [`PendingCall`]
    /// that reads
    /// [`SubmitError::Invalid`](midnight_provider::SubmitError::Invalid) also
    /// hands them back. A wait that reads `NotApplied` hands back those that
    /// the transaction did not spend. Any other error from the submit on keeps
    /// them reserved until a sync sees the chain spend them, or until their TTL
    /// passes.
    #[doc(hidden)]
    #[expect(
        clippy::too_many_arguments,
        reason = "the inputs of a call, plus the decoder"
    )]
    pub async fn send_call_with<T>(
        &self,
        circuit: &compact_analyzed_ir::Circuit,
        program: &compact_interpreter::Program<'_>,
        circuit_name: &str,
        args: &[(&str, crate::runtime::Value)],
        witnesses: &dyn crate::runtime::WitnessProvider,
        coin_encryption_keys: &[crate::ShieldedRecipient],
        shielded: crate::call::ShieldedInputs,
        ttl: Option<Duration>,
        decode: impl FnOnce(crate::runtime::Value) -> Result<T, ContractError>,
    ) -> Result<PendingCall<T>, ContractError>
    where
        P: AsMidnightProvider,
        P::Wallet: MidnightWallet,
    {
        let provider = self.provider.as_midnight_provider();
        let store = provider.private_state();
        require_private_state_for_witnesses(self.declares_witnesses, store.is_some())?;

        // Each step is boxed; see the frame-size note on
        // `MidnightProvider::fund_prove_sign`.
        let mut ran = Box::pin(self.run_for_build(
            circuit,
            program,
            circuit_name,
            args,
            witnesses,
            store.as_deref(),
        ))
        .await?;
        let events = std::mem::take(&mut ran.exec_result.events);
        let (built, result) = Box::pin(self.build_call(
            ran,
            circuit,
            circuit_name,
            args,
            coin_encryption_keys,
            shielded,
            ttl,
            // The submit path always self-funds its fees.
            true,
        ))
        .await?;
        let BuiltCall {
            transaction,
            private_state,
        } = built;

        // Prepare the tx so its extrinsic_hash is known, then record the
        // pending snapshot keyed by that hash *before* submitting. Recording
        // first closes the window where a crash between submit and append
        // would leave the tx on the wire with no journal entry, so the next
        // call would build on a stale baseline. The trade is benign: if the
        // process dies after the append but before submit, the tx never
        // reached the mempool, leaving a provisional pending entry that
        // reconciliation resolves.
        let prepared = Box::pin(provider.prepare(transaction)).await?;

        // Decode before the append and the submit: an error after the submit
        // would leave the call in flight with no `PendingCall` to settle it.
        let value = match decode(result) {
            Ok(value) => value,
            Err(err) => {
                drop(prepared);
                return Err(err);
            }
        };

        let (pending, snapshot) = Box::pin(record_and_submit(
            &self.address,
            prepared,
            private_state,
            store,
        ))
        .await?;
        Ok(PendingCall {
            address: self.address.clone(),
            pending,
            value,
            events,
            snapshot,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CALL_ADDRESS: &str = "0200aa";
    const LAST_GOOD: [u8; 32] = [9; 32];
    /// The private state that the call's witnesses computed.
    const CALL_STATE: &[u8] = b"after";

    fn call_receipt() -> TransactionReceipt {
        TransactionReceipt {
            block_hash: BlockHash::repeat_byte(1),
            extrinsic_hash: ExtrinsicHash::repeat_byte(2),
            transaction_hash: [3; 32].into(),
        }
    }

    /// The state that a call's witnesses computed on top of the snapshot
    /// `LAST_GOOD`, and its store, whose journal holds only `LAST_GOOD`.
    fn ran_call() -> (tempfile::TempDir, NextPrivateState) {
        let dir = tempfile::TempDir::new().unwrap();
        let store = Arc::new(midnight_provider::FsPrivateStateProvider::new(dir.path()));
        let next = NextPrivateState {
            store,
            address: CALL_ADDRESS.to_owned(),
            depends_on: Some(LAST_GOOD),
            state: CALL_STATE.to_vec(),
        };
        (dir, next)
    }

    /// A call whose journal holds its pending snapshot on top of the snapshot
    /// `LAST_GOOD`, that snapshot, and the call's receipt.
    async fn landed_call() -> (tempfile::TempDir, NextPrivateState, TransactionReceipt) {
        let (dir, snapshot) = ran_call();
        let call = call_receipt();
        snapshot
            .store
            .append_pending(CALL_ADDRESS, LAST_GOOD, None, b"before")
            .await
            .unwrap();
        snapshot.append_pending(call.extrinsic_hash).await.unwrap();
        (dir, snapshot, call)
    }

    #[tokio::test]
    async fn an_applied_call_confirms_its_snapshot_in_its_block() {
        let (_dir, snapshot, call) = landed_call().await;
        let store = Arc::clone(&snapshot.store);

        settle(
            CALL_ADDRESS,
            Some(snapshot),
            call.extrinsic_hash,
            call.transaction_hash,
            Ok(call),
        )
        .await
        .expect("a call the chain applied must settle");

        let snapshots = store.snapshots(CALL_ADDRESS).await.unwrap();
        let snapshot = snapshots
            .iter()
            .find(|s| s.extrinsic_hash == hex::encode(call.extrinsic_hash))
            .expect("the call's snapshot stays in the journal");
        assert_eq!(
            snapshot.status,
            midnight_provider::SnapshotStatus::Confirmed
        );
        assert_eq!(snapshot.block_hash, Some(hex::encode(call.block_hash)));
    }

    /// A call the chain did not apply drops its pending snapshot before the
    /// error returns. Otherwise the orphan snapshot stays the journal head, and
    /// the next call builds on a state the chain never reached. The wait
    /// reports it as an error, so an arm that takes every wait error for an
    /// unknown fate keeps the orphan too. A `From<ProviderError>` that sends
    /// `NotApplied` to `ContractError::Provider` fails the variant check, and
    /// loses the state that the witnesses computed.
    #[tokio::test]
    async fn a_call_that_did_not_apply_leaves_the_last_good_snapshot_as_head() {
        let (_dir, snapshot, call) = landed_call().await;
        let store = Arc::clone(&snapshot.store);
        let waited = Err(midnight_provider::NotApplied::PartialSuccess(call).into());

        let err = settle(
            CALL_ADDRESS,
            Some(snapshot),
            call.extrinsic_hash,
            call.transaction_hash,
            waited,
        )
        .await
        .expect_err("a call the chain did not apply must fail");

        match err {
            ContractError::TransactionFailed {
                not_applied: midnight_provider::NotApplied::PartialSuccess(_),
                next_private_state,
            } => assert_eq!(
                next_private_state
                    .as_deref()
                    .map(NextPrivateState::as_bytes),
                Some(CALL_STATE),
                "the error must hand back the state that the call computed"
            ),
            other => panic!("expected TransactionFailed, got {other:?}"),
        }
        assert_eq!(
            store.head_extrinsic(CALL_ADDRESS).await.unwrap(),
            Some(LAST_GOOD)
        );
    }

    /// A store that cannot settle the snapshot does not change what the chain
    /// did. An error with only the store's failure looks like a call that never
    /// reached the chain, so the caller sends it again and pays twice.
    #[tokio::test]
    async fn a_store_that_cannot_settle_leaves_the_verdict_in_the_error() {
        let call = call_receipt();
        let not_applied = midnight_provider::NotApplied::PartialSuccess(call);
        for (waited, applied) in [(Ok(call), true), (Err(not_applied.into()), false)] {
            // The journal is empty, as after the `mark_failed` of an earlier
            // call.
            let (_dir, snapshot) = ran_call();

            let err = settle(
                CALL_ADDRESS,
                Some(snapshot),
                call.extrinsic_hash,
                call.transaction_hash,
                waited,
            )
            .await
            .expect_err("a snapshot that the store does not hold cannot settle");

            let ContractError::SnapshotUnsettled {
                verdict,
                next_private_state,
                source: PrivateStateError::SnapshotNotFound { .. },
            } = err
            else {
                panic!("expected SnapshotUnsettled, got {err:?}");
            };
            assert_eq!(verdict.is_ok(), applied);
            assert_eq!(next_private_state.as_bytes(), CALL_STATE);
        }
    }

    /// A partial success can apply the part of a call before a
    /// `kernel.checkpoint()`. Its caller then records the state that the error
    /// hands back, under the key of the snapshot that the settle dropped. A
    /// drop that leaves a trace of the snapshot refuses that key, and a record
    /// that skips the confirm leaves a `Pending` head that no verdict settles.
    #[tokio::test]
    async fn the_state_of_a_partial_success_records_as_the_confirmed_head() {
        let (_dir, snapshot, call) = landed_call().await;
        let store = Arc::clone(&snapshot.store);
        let waited = Err(midnight_provider::NotApplied::PartialSuccess(call).into());
        let Err(ContractError::TransactionFailed {
            next_private_state: Some(next),
            ..
        }) = settle(
            CALL_ADDRESS,
            Some(snapshot),
            call.extrinsic_hash,
            call.transaction_hash,
            waited,
        )
        .await
        else {
            panic!("a partial success must hand back the state");
        };

        next.record(&call).await.expect("record the state");

        let head = store
            .snapshots(CALL_ADDRESS)
            .await
            .unwrap()
            .into_iter()
            .find(|s| s.extrinsic_hash == hex::encode(call.extrinsic_hash))
            .expect("the record appends a snapshot under the call's key");
        assert_eq!(head.status, midnight_provider::SnapshotStatus::Confirmed);
        assert_eq!(head.depends_on, Some(hex::encode(LAST_GOOD)));
        assert_eq!(
            store.head(CALL_ADDRESS).await.unwrap().as_deref(),
            Some(CALL_STATE)
        );
    }

    /// The witnesses computed the state from the journal head of their run. A
    /// record on a head that another call moved since then writes a state that
    /// misses that call's change, with no error. A record that reads the head
    /// at record time, in place of the head of the run, does that.
    #[tokio::test]
    async fn a_record_after_another_call_moved_the_head_writes_nothing() {
        let (_dir, next) = ran_call();
        let store = Arc::clone(&next.store);
        let other_call = [5; 32];
        store
            .append_pending(CALL_ADDRESS, LAST_GOOD, None, b"before")
            .await
            .unwrap();
        store
            .append_pending(CALL_ADDRESS, other_call, Some(LAST_GOOD), b"other")
            .await
            .unwrap();

        let err = next
            .record(&call_receipt())
            .await
            .expect_err("a record on a moved head must fail");

        assert!(
            matches!(err, PrivateStateError::JournalConflict { .. }),
            "got {err:?}"
        );
        assert_eq!(
            store.head_extrinsic(CALL_ADDRESS).await.unwrap(),
            Some(other_call)
        );
    }

    /// A private state can hold a secret, and the `Debug` of an error reaches
    /// logs through `{:?}`, `unwrap` and tracing fields. A `Debug` that prints
    /// the state's bytes writes the secret to them.
    #[test]
    fn the_debug_of_a_failed_call_hides_its_private_state() {
        let (_dir, mut next) = ran_call();
        next.state = b"secret".to_vec();
        let err = ContractError::TransactionFailed {
            not_applied: midnight_provider::NotApplied::PartialSuccess(call_receipt()),
            next_private_state: Some(Box::new(next)),
        };
        let debug = format!("{err:?}");
        assert!(
            !debug.contains("secret") && !debug.contains(&format!("{:?}", b"secret".to_vec())),
            "the Debug must not print the state: {debug}"
        );
    }

    /// A wait that fails with no verdict leaves the call's fate unknown, so the
    /// pending snapshot stays: it is the only local record of a call that can
    /// still land. An arm that drops the snapshot on every wait error loses it.
    #[tokio::test]
    async fn a_call_of_unknown_fate_keeps_its_pending_snapshot() {
        let (_dir, snapshot, call) = landed_call().await;
        let store = Arc::clone(&snapshot.store);
        let waited = Err(ProviderError::Submission(
            midnight_provider::SubmitError::Dropped {
                message: "pool full".into(),
            },
        ));

        let err = settle(
            CALL_ADDRESS,
            Some(snapshot),
            call.extrinsic_hash,
            call.transaction_hash,
            waited,
        )
        .await
        .expect_err("a call of unknown fate must fail");

        assert!(
            matches!(
                err,
                ContractError::SubmissionWait {
                    snapshot_written: true,
                    ..
                }
            ),
            "got {err:?}"
        );
        assert_eq!(
            store.head_extrinsic(CALL_ADDRESS).await.unwrap(),
            Some(call.extrinsic_hash.0)
        );
    }

    /// bboard's constructor leaves the private state empty, so its deploy needs
    /// no store. A deploy with a private state and no store loses it.
    #[test]
    fn a_deploy_needs_a_store_only_for_a_private_state() {
        assert!(require_store_for_private_state(b"", false).is_ok());
        let err = require_store_for_private_state(b"[7]", false)
            .expect_err("a private state with no store must not deploy");
        assert!(
            matches!(&err, ContractError::Construction(msg) if msg.contains("with_private_state")),
            "the error must name the setter to call, got {err:?}"
        );
    }
}
