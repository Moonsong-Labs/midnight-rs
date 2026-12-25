# Per-contract private state

Some Compact contracts use **witnesses** that are themselves stateful: a counter the caller keeps secret, an unspent-note set, a running commitment opening. The witness value the circuit consumes on call _N+1_ depends on what happened on call _N_. That "between calls" data is the contract's **private state**: it never touches the chain, but it has to survive across calls and across process restarts.

This document explains the private-state model on Midnight and how it's stored in this SDK as a per-transaction journal. `PendingCall::get_receipt` reconciles automatically against the chain's verdict: on a finalized `TxApplied` it confirms the snapshot, and on `PartialSuccess` / `Failure` it cascade-drops the snapshot via `mark_failed` so the next call's witness baseline is the last-known-good state. A manual `mark_failed` (which cascades through `depends_on`) remains available for a caller who learns out of band that a `Confirmed` snapshot should be reverted.

## The model

A Midnight contract call runs the circuit locally to produce a transcript and a ZK proof. Witnesses are the circuit's private inputs. In the full Compact model a witness is not a pure function of its arguments: it reads the current private state and may mutate it as a side effect:

```
witness(currentPrivateState, ...args) -> (newPrivateState, value)
```

The chain only ever sees the proof and the disclosed outputs. The `newPrivateState` is kept off-chain by whoever built the transaction. Lose it and you can no longer produce correct witnesses for the next call.

A Compact contract has exactly one `PS` (private state) type per address: a struct whose fields are the contract's private variables. All witnesses on a given contract operate on that one struct, so storing one blob per contract address is the whole model. Fields within the blob aren't separately addressed. Multiple `PS` slots at the same address are not a Compact concept.

## The journal

Rather than a single mutable slot per address, this SDK stores private state as an append-only **journal** of [`Snapshot`](../crates/midnight-private-state/src/lib.rs)s, one per submitted transaction whose witnesses actually modified the private state (a call whose post-buffer matches the baseline is a no-op and no snapshot is recorded). A deploy that has a private state records the first snapshot of the new contract (see [Threading through a deploy](#threading-through-a-deploy)). Each snapshot is keyed by the producing tx's `extrinsic_hash` and, once the chain finalizes that tx, by the block it landed in (`block_hash` + `block_height`). Snapshots have a small lifecycle:

| Status      | Meaning                                                                                                                                                                                                |
| ----------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `Pending`   | Tx submitted; finality not yet established. The snapshot is the SDK's best guess at the post-call state. Subsequent calls may chain off it (using its bytes as the next witness baseline).             |
| `Confirmed` | Tx finalized on chain AND the Midnight pallet reported `TxApplied` for the extrinsic (full success: every fallible segment applied). `PendingCall::get_receipt` only promotes Pending to Confirmed in this case. `PartialSuccess` / `Failure` are handled automatically: the snapshot is cascade-dropped via `mark_failed` and the call returns `ContractError::TransactionFailed`. |

A snapshot whose tx is later discovered to have been **reorged out** or to have **failed in the fallible phase** is dropped via [`PrivateStateProvider::mark_failed`]. Drops cascade: every snapshot that transitively `depends_on` the failed one is dropped too, so the journal head always represents a chain-consistent state.

### Trait surface

Lives in the `midnight-private-state` crate, re-exported from `midnight-provider`. Async (via `async_trait`) so non-filesystem backends are possible.

```rust
#[async_trait]
pub trait PrivateStateProvider: Send + Sync {
    /// Append a new pending snapshot. `depends_on` should be the current head's
    /// extrinsic_hash (or `None` for the first snapshot at this address).
    async fn append_pending(
        &self,
        address: &str,
        extrinsic_hash: [u8; 32],
        depends_on: Option<[u8; 32]>,
        state: &[u8],
    ) -> Result<(), PrivateStateError>;

    /// Promote a pending snapshot to confirmed. `block_height` is optional
    /// so callers that only know the block hash can encode "unknown"
    /// explicitly instead of passing a sentinel that is indistinguishable
    /// from a genuine genesis-block confirmation.
    async fn confirm(
        &self,
        address: &str,
        extrinsic_hash: [u8; 32],
        block_height: Option<u64>,
        block_hash: [u8; 32],
    ) -> Result<(), PrivateStateError>;

    /// Drop a snapshot and every snapshot transitively depending on it.
    async fn mark_failed(&self, address: &str, extrinsic_hash: [u8; 32]) -> Result<(), PrivateStateError>;

    /// Read the journal head, the next call's witness baseline.
    async fn head(&self, address: &str) -> Result<Option<Vec<u8>>, PrivateStateError>;
    async fn head_extrinsic(&self, address: &str) -> Result<Option<[u8; 32]>, PrivateStateError>;

    /// Inspect / drop the journal.
    async fn snapshots(&self, address: &str) -> Result<Vec<Snapshot>, PrivateStateError>;
    async fn forget(&self, address: &str) -> Result<(), PrivateStateError>;
    async fn forget_all(&self) -> Result<(), PrivateStateError>;

    /// Encrypted export and import of the journal.
    async fn export_private_states(&self, opts: &ExportOptions) -> Result<EncryptedExport, PrivateStateError>;
    async fn import_private_states(&self, data: &EncryptedExport, opts: &ImportOptions) -> Result<ImportResult, PrivateStateError>;
}
```

The `data` field on a snapshot is opaque `Vec<u8>`. The caller owns the encoding of its PS type and packs every private variable into the one blob.

### Filesystem default: `FsPrivateStateProvider`

A store belongs to one wallet. `FsPrivateStateProvider::for_wallet(base, wallet_address)` puts the store root at `<base>/<sha256(wallet_address)>`, so two wallets on one machine never share a journal. Give the wallet's unshielded address: `Wallet::unshielded_address` of the synced wallet, or `Seed::unshielded_address(network)` before a sync. Its bech32 prefix names the network, so each network also gets its own store. `FsPrivateStateProvider::with_default_dir(wallet_address)` uses `~/.midnight/private-state/` as the base. `FsPrivateStateProvider::new(root)` takes the store root directly, and that root also belongs to one wallet.

Under the store root, one directory per contract address, one file per snapshot:

```
<base>/
  <sha256(wallet_address)>/                            # the store root of one wallet
    journal.lock                                       # locked around each journal change
    states/
      <sha256(address)>/
        address.txt                                    # plaintext address marker (export reads this)
        <020-padded-unix-nanos>-<extrinsic_hash>.json  # one per snapshot
          { status, extrinsicHash, blockHeight?, blockHash?, dependsOn?, data: base64 }
```

`forget_all` and `export_private_states` act on the store of one wallet. They do not touch the store of another wallet under the same base.

Every change to a journal, `forget` and `forget_all` included, holds an exclusive lock on `<root>/journal.lock`, and so does the read of an export. So stores on one root, in one process or in several, never interleave their changes, and an export never reads a journal in the middle of a change. A call that waits for the lock of another store blocks its thread. A call that takes the lock creates the root and the lock file when they do not exist. It opens the lock file for writing, so an export fails where the caller cannot write that file, for example on a read-only filesystem. Clones of one store share a mutex, which each change takes before the file lock, so a call that waits for a change of a clone does not block its thread. Where the platform or the filesystem has no file lock, the store makes the change without it. Then only clones of one store wait for each other.

On Unix, the store creates its directories with mode 0700 and its files with mode 0600, so no other local user can read the private state. An existing directory keeps its mode. Other platforms keep their default permissions.

Snapshot filenames begin with a 020-padded nanosecond timestamp purely for human inspection (a directory listing reads in append-time order). The journal head is derived from the `dependsOn` graph: the head is the snapshot no other snapshot depends on. Filename order is not load-bearing, since an export/import round-trip rewrites timestamps. Snapshots carry the producing tx's `extrinsic_hash` plus a `dependsOn` link to the previous snapshot at that address; `mark_failed` walks that graph to cascade-drop dependents. Writes go to a `.tmp` sibling, which is synced to disk and `rename`d into place, and on Unix the directory is synced after the rename. So a crash or a power loss never leaves a half-written file.

State is stored **plaintext at rest**. Encryption is applied on export, which is the secure-transport surface.

### Provider integration

`MidnightProvider` carries an optional `Arc<dyn PrivateStateProvider>`, set with `.with_private_state(provider)` and read with `.private_state()`. It is optional because contracts with stateless witnesses never need it.

### Threading through a circuit call

When a `PrivateStateProvider` is attached, a circuit call does the work around execution in the steps below. The generated `.send()` does steps 1 to 4 and returns a `PendingCall`. Its `get_receipt` does steps 5 and 6:

1. **Load.** `store.head_with_extrinsic(address)` returns both the witness baseline and the previous snapshot's `extrinsic_hash` (captured for the new snapshot's `depends_on`) in a single read, so a concurrent `append_pending` can't produce a torn read where the two come from different journal versions.
2. **Execute.** Each `call_witness` receives `&mut WitnessContext`. A witness reads the buffer with `private_state` and replaces it with `set_private_state`.
3. **Prepare.** `provider.prepare(result)` builds the unsigned extrinsic for the proven tx locally from the node's metadata *without submitting it*, exposing the `extrinsic_hash` the tx will have once it lands. The node validates the tx only at submit. The `PreparedTx` holds the reservation of the build, so a call that stops before its submit hands its inputs back to the wallet. `send_call_with` then decodes the circuit's result, so a result that does not decode stops the call before the append.
4. **Append pending.** *Before* the tx reaches the mempool, the post-call buffer is written as a `Pending` snapshot keyed by that `extrinsic_hash`. Recording first closes the window where a crash between submit and append would leave a tx on the wire with no journal entry, so the next call would build on a stale baseline. `append_pending` also rejects a write whose `depends_on` is no longer the journal's leaf (`JournalConflict`), which together with the journal lock stops two concurrent calls on the same contract from branching the journal.

   The tx is then submitted. A failure before the append (for example, the SDK cannot reach the node or build the extrinsic) writes no snapshot. A failed append (`ContractError::PendingSnapshotFailed`) submits nothing. Both hand the inputs of the build back to the wallet before the error returns. A failed submit call (`SubmitError::SubmitRpc`) does not say whether the node holds the tx (see its docs). So the call keeps the `Pending` snapshot and returns `ContractError::SubmissionWait`. The recovery is the same as in step 5.
5. **Wait.** `PendingCall::get_receipt` blocks until the chain has finalized the tx. The SDK sets no deadline on the wait, so the caller chooses one, for example with `tokio::time::timeout`. subxt can still end the watch (see the `PendingTx` docs). A `PendingCall` that the caller drops leaves the snapshot `Pending`, as after a `SubmissionWait`. A timeout drops it too. The recovery below is the same.

   Past finality the block can't be reorged out under honest-majority assumptions. The wait derives the verdict from the `Midnight` pallet's outcome events (`TxApplied` / `TxPartialSuccess`) or `System::ExtrinsicFailed`. It returns the `TransactionReceipt` for `TxApplied`, and fails with `ProviderError::NotApplied` for the other verdicts (step 6). On timeout or any other wait error the pending snapshot is **left on disk**: cancelling the wait does not retract the tx from the mempool (per `PendingTx` docs), so the tx may still land. Such a failed wait surfaces as `ContractError::SubmissionWait`, which carries the `address` of the contract, the `transaction_hash` (the ledger's identity for the tx), the `extrinsic_hash` (the key of the snapshot) and the `SubmitError` of the failed wait as typed fields, so the caller can match its kind (`Invalid` means definitively rejected, safe to `mark_failed`; `Dropped` / `NodeError` / `WatchStream` mean the tx's fate is unknown; `VerdictFetch` means the tx is in a block but its outcome events couldn't be read, so only the verdict is unknown). A caller's own timeout drops the `PendingCall`, so it reads the hashes before the wait. Either way the tx can still land until its TTL passes. The SDK has no lookup of a tx by hash, so the caller finds the fate on the chain with the check that the `SubmissionWait` docs describe: a finalized block whose `Midnight::TxApplied` event names the `transaction_hash` applied the tx. The caller then calls `confirm` (it applied) or `mark_failed` (it did not) with the `extrinsic_hash`. A `TxPartialSuccess` event that names the tx can mean that the chain applied the part of the call before a `kernel.checkpoint()`. Then `confirm` with the block of that event keeps the state of the call, as `NextPrivateState::record` does in step 6, and `mark_failed` drops it.
6. **Settle.** `PendingCall::get_receipt` does the confirm or the `mark_failed` before it returns. `TxApplied`: promote the snapshot to `Confirmed` with the block hash (and `None` block_height; the model doesn't depend on the height for correctness). `NotApplied` (`PartialSuccess` or `Failure`): cascade-drop the Pending snapshot via `mark_failed` and return `ContractError::TransactionFailed` so the caller knows the chain didn't advance. Its `not_applied` field is a typed `NotApplied` enum, not a string, so callers match on the variant. Each variant wraps the `TransactionReceipt`. Its `next_private_state` field holds the state of the dropped snapshot. A partial success can apply the part of the call before a `kernel.checkpoint()`, so that state can be the only record of a value that the witnesses gave to that part, such as a one-time secret. To keep it, record it with the receipt in `not_applied`, as below. When the store fails to settle the snapshot, `get_receipt` returns `ContractError::SnapshotUnsettled`. Its `verdict` field holds the verdict of the chain, and its `next_private_state` field holds the state. After an applied call, correct the store error and call `confirm`. Do not send the call again.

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

The deploy does steps 3 and 4 of a call, with no `depends_on`, because the address is new. An empty private state records nothing, so a deploy needs a store only for a private state that is not empty. Without one, the deploy fails with `ContractError::Construction` before any proof. `PendingDeploy::get_receipt` settles the snapshot as in step 6. An `into_contract` with no `get_receipt` before it waits for the best block only, and leaves it `Pending`. The first call on the contract starts from it, `Pending` or `Confirmed`.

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

Give `contract.address()`, the lower-case hex form that the calls use, because the store keys each journal by the exact string. `None` means that no call or deploy recorded a state, so the next call starts from `Default`. The head can be a `Pending` snapshot whose transaction has no verdict yet.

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

A submitted contract call builds a tx with one contract call. The ledger splits the call's transcript at each `kernel.checkpoint()`: the part before the split can go to the guaranteed phase, and the rest to the fallible phase. A call with no checkpoint lands whole in one phase, so for it `PartialSuccess` means that the contract action did not apply. For a call with a checkpoint, `PartialSuccess` can mean that the part before the split applied. Its Dust fee intent is a second fallible segment, but that segment holds nothing that the fallible phase can refuse. The Pending snapshot is dropped via `mark_failed` and the call returns `ContractError::TransactionFailed`. Its `not_applied` variant tells a partial success from a failure, and its `next_private_state` holds the state of the dropped snapshot. Callers that learn out of band that a tx in `Confirmed` state should be reverted can still invoke `mark_failed` manually.

## Recovery and rollback

The journal model naturally supports two recovery flavors:

- **User-initiated rollback.** `PrivateStateProvider::mark_failed(address, extrinsic_hash)` drops a snapshot and every snapshot that transitively depends on it. Use when an application discovers a tx didn't actually apply, or when reverting to a known-good point for debugging.
- **Chain-driven recovery (lazy).** A future call into the contract should verify the most recent confirmed snapshots are still in the canonical chain: query the node for each snapshot's `block_hash`; if the node doesn't know it, the block was reorged out and that snapshot (plus its dependents) gets `mark_failed`ed. This automatic check is not yet wired into the call path; the trait surface supports it.

## Termination hazard

If the process stops after the pending append and before the submit, the snapshot is on disk for a tx that never reached the node. The next call treats it as the head. Reconcile it: when the TTL passes and the chain holds no such tx, call `mark_failed` on it. If the process stops during the submit, the fate of the tx is unknown, as after a `SubmitError::SubmitRpc`.

If the process is interrupted between the pending append and `get_receipt`, the pending snapshot is on disk. The next run treats it as the current head; once the chain catches up, manual `confirm` (or, when wired, automatic confirmation via finality detection) promotes it. If the tx actually failed, `mark_failed` drops it. midnight-js has the same hazard and documents it as a known limitation; this SDK does the same.

A deploy's snapshot needs no reconcile. No contract exists at its address unless the deploy lands, and then the snapshot holds the right private state.

## Limitations and future work

- **Block height in confirm**: `confirm` takes `block_height: Option<u64>`, and `PendingCall::get_receipt` passes `None` because subxt's `TransactionInBlock` only exposes the hash. A follow-up that fetches the height via a one-shot block query will fill this in; the model doesn't depend on it for correctness.
- **Automatic re-org reconciliation on call entry**, described above. The trait and storage support it; the contract path doesn't invoke it yet.
- **A call that starts while an earlier call's snapshot is `Pending` builds on that snapshot.** That is the case before the earlier call has a verdict, or before you reconcile a snapshot that its error kept. If the chain did not apply the earlier call, its `mark_failed` also drops the later snapshot through the cascade, even a `Confirmed` one. When the later call then gets its verdict, its `get_receipt` finds no snapshot to settle and fails with `ContractError::SnapshotUnsettled`, which holds the verdict and the state. So start the next call on a contract only after the snapshot of the earlier call is no longer `Pending`. Two calls that read the same head cannot both append: `append_pending` refuses the second with `JournalConflict`.
- **Plaintext at rest.** Only export is encrypted.

See [`midnight-js-comparison.md`](./midnight-js-comparison.md) for the broader mapping between the two SDKs.
