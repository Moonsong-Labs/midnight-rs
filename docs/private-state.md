# Per-contract private state

Some Compact contracts use **witnesses** that are themselves stateful: a counter the caller keeps secret, an unspent-note set, a running commitment opening. The witness value the circuit consumes on call _N+1_ depends on what happened on call _N_. That "between calls" data is the contract's **private state**: it never touches the chain, but it has to survive across calls and across process restarts.

This document explains the private-state model on Midnight and how this SDK stores it in a journal per contract. `PendingCall::get_receipt` settles the snapshot of a call by the verdict of the chain. A finalized `TxApplied` confirms the snapshot. A `PartialSuccess` or a `Failure` drops it with `mark_failed`, so the witnesses of the next call start from the state before the call.

## The model

A Midnight contract call runs the circuit locally to produce a transcript and a ZK proof. Witnesses are the circuit's private inputs. In the full Compact model a witness is not a pure function of its arguments: it reads the current private state and may mutate it as a side effect:

```
witness(currentPrivateState, ...args) -> (newPrivateState, value)
```

The chain only ever sees the proof and the disclosed outputs. The `newPrivateState` is kept off-chain by whoever built the transaction. Lose it and you can no longer produce correct witnesses for the next call.

A Compact contract has exactly one `PS` (private state) type per address: a struct whose fields are the contract's private variables. All witnesses on a given contract operate on that one struct, so storing one blob per contract address is the whole model. Fields within the blob aren't separately addressed. Multiple `PS` slots at the same address are not a Compact concept.

## The journal

This SDK stores the private state of a contract as a **journal** of [`Snapshot`](../crates/midnight-private-state/src/lib.rs)s. Each submitted transaction whose witnesses changed the private state appends one. A call that leaves the state as it was appends none. A deploy that has a private state records the first snapshot of the new contract (see [Threading through a deploy](#threading-through-a-deploy)).

The `extrinsic_hash` of the transaction identifies its snapshot. A snapshot is in one of two states:

- **Pending.** The transaction has no verdict yet, and `block_hash` is `None`. The snapshot is the SDK's best guess at the state after the call. The next call can build on it.
- **Confirmed.** The chain finalized the transaction and applied every fallible segment (`TxApplied`). `block_hash` names the block.

The last snapshot is the journal head, and the witnesses of the next call start from it. So each snapshot builds on the one before it. `mark_failed` of a pending snapshot therefore also drops every snapshot after it.

The journal keeps only what a verdict can still change: the last confirmed snapshot, and every snapshot from the first pending one on. A confirm drops the confirmed snapshot that it replaces. The SDK confirms a snapshot only in a finalized block, so no older state is necessary, and `mark_failed` refuses a confirmed snapshot (`SnapshotConfirmed`).

### Trait surface

Lives in the `midnight-private-state` crate, re-exported from `midnight-provider`. Async (via `async_trait`) so non-filesystem backends are possible.

```rust
#[async_trait]
pub trait PrivateStateProvider: Send + Sync {
    /// Append a pending snapshot. `depends_on` is the extrinsic hash of the
    /// journal head, or `None` for the first snapshot at this address.
    async fn append_pending(
        &self,
        address: &str,
        extrinsic_hash: [u8; 32],
        depends_on: Option<[u8; 32]>,
        state: &[u8],
    ) -> Result<(), PrivateStateError>;

    /// Confirm a pending snapshot in a finalized block.
    async fn confirm(
        &self,
        address: &str,
        extrinsic_hash: [u8; 32],
        block_hash: [u8; 32],
    ) -> Result<(), PrivateStateError>;

    /// Drop a pending snapshot and every snapshot after it.
    async fn mark_failed(&self, address: &str, extrinsic_hash: [u8; 32]) -> Result<(), PrivateStateError>;

    /// Read the journal head, the next call's witness baseline.
    async fn head_with_extrinsic(
        &self,
        address: &str,
    ) -> Result<Option<(Vec<u8>, [u8; 32])>, PrivateStateError>;
    async fn head(&self, address: &str) -> Result<Option<Vec<u8>>, PrivateStateError>;
    async fn head_extrinsic(&self, address: &str) -> Result<Option<[u8; 32]>, PrivateStateError>;

    /// Inspect / drop the journal.
    async fn snapshots(&self, address: &str) -> Result<Vec<Snapshot>, PrivateStateError>;
    async fn forget(&self, address: &str) -> Result<(), PrivateStateError>;
    async fn forget_all(&self) -> Result<(), PrivateStateError>;
}
```

The `data` field on a snapshot is opaque `Vec<u8>`. The caller owns the encoding of its PS type and packs every private variable into the one blob.

### Filesystem default: `FsPrivateStateProvider`

A store belongs to one wallet. `FsPrivateStateProvider::for_wallet(base, wallet_address)` puts the store root at `<base>/<sha256(wallet_address)>`, so two wallets on one machine never share a journal. Give the wallet's unshielded address: `Wallet::unshielded_address` of the synced wallet, or `Seed::unshielded_address(network)` before a sync. Its bech32 prefix names the network, so each network also gets its own store. `FsPrivateStateProvider::with_default_dir(wallet_address)` uses `~/.midnight/private-state/` as the base. `FsPrivateStateProvider::new(root)` takes the store root directly, and that root also belongs to one wallet.

Under the store root, each contract address has one file:

```
<base>/
  <sha256(wallet_address)>/         # the store root of one wallet
    journal.lock                    # locked around each journal change
    states/
      <sha256(address)>.json        # the journal of one contract
        { address, snapshots: [{ extrinsicHash, blockHash?, data: base64 }] }
```

Each change writes the whole journal to a `.tmp` sibling, which is synced to disk and renamed into place, and on Unix the directory is synced after the rename. So a reader sees the journal before the change or after it, and a crash or a power loss never leaves a half-written file.

`forget_all` and `export_private_states` act on the store of one wallet. They do not touch the store of another wallet under the same base.

Every change to a journal, `forget` and `forget_all` included, holds an exclusive lock on `<root>/journal.lock`. So stores on one root, in one process or in several, never lose a change of each other. A call that waits for the lock of another store blocks its thread. A call that takes the lock creates the root and the lock file when they do not exist. A read takes no lock. Clones of one store share a mutex, which each change takes before the file lock, so a call that waits for a change of a clone does not block its thread. Where the platform or the filesystem has no file lock, the store makes the change without it. Then only clones of one store wait for each other.

On Unix, the store creates its directories with mode 0700 and its files with mode 0600, so no other local user can read the private state. An existing directory keeps its mode. Other platforms keep their default permissions.

State is stored **plaintext at rest**. Only an export is encrypted.

`export_private_states` puts the journals of all contracts in one envelope, encrypted with a password. `import_private_states` restores them. When the store already holds a journal for a contract of the envelope, the `ConflictStrategy` decides: keep the existing journal, replace it, or fail before any write (the default).

### Provider integration

`MidnightProvider` carries an optional `Arc<dyn PrivateStateProvider>`, set with `.with_private_state(provider)` and read with `.private_state()`. It is optional because contracts with stateless witnesses never need it.

### Threading through a circuit call

When a `PrivateStateProvider` is attached, a circuit call does the work around execution in the steps below. The generated `.send()` does steps 1 to 4 and returns a `PendingCall`. Its `get_receipt` does steps 5 and 6:

1. **Load.** `store.head_with_extrinsic(address)` returns both the witness baseline and the previous snapshot's `extrinsic_hash` (captured for the new snapshot's `depends_on`) in a single read, so a concurrent `append_pending` can't produce a torn read where the two come from different journal versions.
2. **Execute.** Each `call_witness` receives `&mut WitnessContext`. A witness reads the buffer with `private_state` and replaces it with `set_private_state`.
3. **Prepare.** `provider.prepare(result)` builds the unsigned extrinsic for the proven tx locally from the node's metadata *without submitting it*, exposing the `extrinsic_hash` the tx will have once it lands. The node validates the tx only at submit. The `PreparedTx` holds the reservation of the build, so a call that stops before its submit hands its inputs back to the wallet. `send_call_with` then decodes the circuit's result, so a result that does not decode stops the call before the append.
4. **Append pending.** *Before* the tx reaches the mempool, the post-call buffer is written as a pending snapshot keyed by that `extrinsic_hash`. Recording first closes the window where a crash between submit and append would leave a tx on the wire with no journal entry, so the next call would build on a stale baseline. `append_pending` also rejects a write whose `depends_on` is no longer the journal head (`JournalConflict`). With the journal lock, that stops two concurrent calls on the same contract from losing a state.

   The tx is then submitted. A failure before the append (for example, the SDK cannot reach the node or build the extrinsic) writes no snapshot. A failed append (`ContractError::PendingSnapshotFailed`) submits nothing. Both hand the inputs of the build back to the wallet before the error returns. A failed submit call (`SubmitError::SubmitRpc`) does not say whether the node holds the tx (see its docs). So the call keeps the pending snapshot and returns `ContractError::SubmissionWait`. The recovery is the same as in step 5.
5. **Wait.** `PendingCall::get_receipt` blocks until the chain has finalized the tx. The SDK sets no deadline on the wait, so the caller chooses one, for example with `tokio::time::timeout`. subxt can still end the watch (see the `PendingTx` docs). A `PendingCall` that the caller drops leaves the snapshot pending, as after a `SubmissionWait`. A timeout drops it too. The recovery below is the same.

   Past finality the block can't be reorged out under honest-majority assumptions. The wait derives the verdict from the `Midnight` pallet's outcome events (`TxApplied` / `TxPartialSuccess`) or `System::ExtrinsicFailed`. It returns the `TransactionReceipt` for `TxApplied`, and fails with `ProviderError::NotApplied` for the other verdicts (step 6). On timeout or any other wait error the pending snapshot is **left on disk**: cancelling the wait does not retract the tx from the mempool (per `PendingTx` docs), so the tx may still land. Such a failed wait surfaces as `ContractError::SubmissionWait`, which carries the `address` of the contract, the `transaction_hash` (the ledger's identity for the tx), the `extrinsic_hash` (the key of the snapshot) and the `SubmitError` of the failed wait as typed fields, so the caller can match its kind (`Invalid` means definitively rejected, safe to `mark_failed`; `Dropped` / `NodeError` / `WatchStream` mean the tx's fate is unknown; `VerdictFetch` means the tx is in a block but its outcome events couldn't be read, so only the verdict is unknown). A caller's own timeout drops the `PendingCall`, so it reads the hashes before the wait. Either way the tx can still land until its TTL passes. The SDK has no lookup of a tx by hash, so the caller finds the fate on the chain with the check that the `SubmissionWait` docs describe: a finalized block whose `Midnight::TxApplied` event names the `transaction_hash` applied the tx. The caller then calls `confirm` (it applied) or `mark_failed` (it did not) with the `extrinsic_hash`. A `TxPartialSuccess` event that names the tx can mean that the chain applied the part of the call before a `kernel.checkpoint()`. Then `confirm` with the block of that event keeps the state of the call, as `NextPrivateState::record` does in step 6, and `mark_failed` drops it.
6. **Settle.** `PendingCall::get_receipt` does the confirm or the `mark_failed` before it returns. `TxApplied`: confirm the snapshot with the block hash. `NotApplied` (`PartialSuccess` or `Failure`): drop the pending snapshot with `mark_failed` and return `ContractError::TransactionFailed` so the caller knows the chain didn't advance. Its `not_applied` field is a typed `NotApplied` enum, not a string, so callers match on the variant. Each variant wraps the `TransactionReceipt`. Its `next_private_state` field holds the state of the dropped snapshot. A partial success can apply the part of the call before a `kernel.checkpoint()`, so that state can be the only record of a value that the witnesses gave to that part, such as a one-time secret. To keep it, record it with the receipt in `not_applied`, as below. When the store fails to settle the snapshot, `get_receipt` returns `ContractError::SnapshotUnsettled`. Its `verdict` field holds the verdict of the chain, and its `next_private_state` field holds the state. After an applied call, correct the store error and call `confirm`. Do not send the call again.

The fee-less call of a call builder, `.without_fee()`, records no snapshot, because the SDK does not see the verdict of a transaction that another party submits. It returns a `FeeLessCall`: the transaction (`tx`), and the state after step 2 (`next_private_state`), which is `None` when the witnesses left the state as it was. The caller records the state after the payer's transaction applied, with the payer's receipt:

```rust,ignore
let call = contract.circuits().with_witnesses(&witnesses).contribute().without_fee().await?;
let bytes = call.tx.into_bytes(); // to the payer
// ... the payer sponsors the call and returns its receipt
if let Some(state) = call.next_private_state {
    state.record(&receipt).await?;
}
```

`NextPrivateState::record` appends the state on the journal head that the witnesses started from, under the extrinsic hash of the receipt, and confirms it in the receipt's block. When another call on the contract changed the journal head after the witnesses ran, the record fails with `PrivateStateError::JournalConflict` and writes nothing. The caller keeps the state after an error. A `NextPrivateState` lives in memory only, so a caller that can stop before the payer's verdict keeps the bytes of `as_bytes()` itself. Until the caller records the state, the next call on the contract starts from the state before the fee-less call. [`examples/combine-and-sponsor`](../examples/combine-and-sponsor) shows the flow.

The generated witness adapter writes the buffer only when the `serde_json` encoding of the state changes, and an empty buffer counts as the encoding of `Default`. So a call whose witnesses only read the state records no snapshot. A `PrivateState` with a `HashMap` can encode in another key order with no change of value, which reads as a change. Prefer an ordered map, such as a `BTreeMap`.

A private state must read back unchanged after a `serde_json` round trip. `serde_json` writes a NaN or an infinite `f64` as `null`, `Some(None)` in an `Option<Option<T>>` reads back as `None`, and a `#[serde(skip)]` field reads back as its default.

### Threading through a deploy

A deploy records the private state of the new contract as its first snapshot. The constructor's witnesses start from the state of the generated `with_initial_private_state`, and the deploy records the state that they leave. With `with_initial_state`, which skips the constructor, the deploy records the initial private state as it is.

The deploy does steps 3 and 4 of a call, with no `depends_on`, because the address is new. An empty private state records nothing, so a deploy needs a store only for a private state that is not empty. Without one, the deploy fails with `ContractError::Construction` before any proof. `PendingDeploy::get_receipt` settles the snapshot as in step 6. An `into_contract` with no `get_receipt` before it waits for the best block only, and leaves it pending. The first call on the contract starts from it, pending or confirmed.

### Reading the private state

The SDK has no typed read of the private state, and the store has no `set`: a state enters the journal only as the snapshot of a transaction. To read the state, keep a clone of the `Arc` that you give to `with_private_state`. Then decode the journal head with `serde_json`, the encoding that the generated code writes:

```rust,ignore
let store: Arc<dyn PrivateStateProvider> =
    Arc::new(FsPrivateStateProvider::for_wallet(&base, &wallet_address));
let provider = provider.with_wallet(&wallet).with_private_state(Arc::clone(&store));
// ...
let state: MyPrivateState = match store.head(contract.address()).await? {
    Some(bytes) => serde_json::from_slice(&bytes)?,
    None => MyPrivateState::default(),
};
```

Give `contract.address()`, the lower-case hex form that the calls use, because the store keys each journal by the exact string. `None` means that no call or deploy recorded a state, so the next call starts from `Default`. The head can be a pending snapshot whose transaction has no verdict yet.

### Starting a joined contract from off-chain data

`Contract::at` takes no private state, so the witnesses of a joined contract start from `Default` while the store holds no state for the contract. To start from data that you hold off-chain, put the data in your `Witnesses` value and set `PrivateState = Option<T>`. A witness gets `&self`, so it can build the state when it finds `None`:

```rust,ignore
struct MyWitnesses {
    initial: MyState,
}

impl my_contract::Witnesses for MyWitnesses {
    type PrivateState = Option<MyState>;

    fn next_value(&self, ps: &mut Option<MyState>) -> Result<u64, my_contract::WitnessError> {
        let state = ps.get_or_insert_with(|| self.initial.clone());
        Ok(state.advance())
    }
}
```

The store holds no state for the contract until a `.send()` call runs a witness that changes the state. That call records the state as its snapshot. A `.without_fee()` call records nothing: its caller records the state after the payer's verdict (see [Threading through a circuit call](#threading-through-a-circuit-call)).

### Two private states on one contract

A store keeps one journal per contract address. A program that holds two private states for one contract, such as one wallet that plays both parties, uses two stores. Give each store its own root with `FsPrivateStateProvider::new`, and attach each store to its own `MidnightProvider`. Both providers can share one wallet, because `&Wallet` and `Arc<Wallet>` implement `MidnightWallet`. Connect one contract handle through each provider. Two wallets need nothing more, because `for_wallet` gives each wallet its own store.

### Fallible-phase verdict

The SDK reads the `Midnight` pallet's outcome events for the extrinsic and exposes them as the result of the wait:

- `Midnight::TxApplied` ↔ `Ok(TransactionReceipt)`: every fallible segment applied; the chain state advanced fully.
- `Midnight::TxPartialSuccess` ↔ `NotApplied::PartialSuccess`: guaranteed phase committed, at least one fallible segment failed.
- No `Midnight` outcome event and `System::ExtrinsicFailed` ↔ `NotApplied::Failure`: the dispatch errored entirely.

A submitted contract call builds a tx with one contract call. The ledger splits the call's transcript at each `kernel.checkpoint()`: the part before the split can go to the guaranteed phase, and the rest to the fallible phase. A call with no checkpoint lands whole in one phase, so for it `PartialSuccess` means that the contract action did not apply. For a call with a checkpoint, `PartialSuccess` can mean that the part before the split applied. Its Dust fee intent is a second fallible segment, but that segment holds nothing that the fallible phase can refuse. The SDK drops the pending snapshot with `mark_failed`, and the call returns `ContractError::TransactionFailed`. Its `not_applied` variant tells a partial success from a failure, and its `next_private_state` holds the state of the dropped snapshot.

## Termination hazard

If the process stops after the pending append and before the submit, the snapshot is on disk for a tx that never reached the node. The next call treats it as the head. Reconcile it: when the TTL passes and the chain holds no such tx, call `mark_failed` on it. If the process stops during the submit, the fate of the tx is unknown, as after a `SubmitError::SubmitRpc`.

If the process is interrupted between the pending append and `get_receipt`, the pending snapshot is on disk. The next run treats it as the current head; once the chain catches up, a manual `confirm` promotes it. If the tx actually failed, `mark_failed` drops it. midnight-js has the same hazard and documents it as a known limitation; this SDK does the same.

A deploy's snapshot needs no reconcile. No contract exists at its address unless the deploy lands, and then the snapshot holds the right private state.

## Limitations and future work

- **A call that starts while an earlier call's snapshot is pending builds on that snapshot.** That is the case before the earlier call has a verdict, or before you reconcile a snapshot that its error kept. If the chain did not apply the earlier call, its `mark_failed` also drops the later snapshot, even a confirmed one. When the later call then gets its verdict, its `get_receipt` finds no snapshot to settle and fails with `ContractError::SnapshotUnsettled`, which holds the verdict and the state. So start the next call on a contract only after the snapshot of the earlier call is no longer pending. Two calls that read the same head cannot both append: `append_pending` refuses the second with `JournalConflict`.
- **Plaintext at rest.** Only export is encrypted.

See [`midnight-js-comparison.md`](./midnight-js-comparison.md) for the broader mapping between the two SDKs.
