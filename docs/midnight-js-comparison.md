# How this SDK relates to midnight-js

[`midnight-js`](https://github.com/midnightntwrk/midnight-js) is the TypeScript reference implementation maintained by the Midnight Foundation. This document compares this SDK with midnight-js 6.0.0, and with the wallet SDK and the DApp connector API where it names them. It maps their abstractions onto ours and explains the deliberate differences. It also lists the parts of Midnight that the JavaScript tooling exposes and this SDK does not (see [Open gaps](#open-gaps)).

Read this if you are coming from midnight-js, or if you want to know which Midnight mechanics actually exist on the chain — independent of any particular SDK.

## Two different shapes for the same chain

**midnight-js** is built as a set of small, pluggable provider interfaces. Each concern is a separate package and a separate interface, and a "real" application wires them together:

```ts
// `ContractProviders` of a ledger 9 contract is `MidnightProviders`:
MidnightProviders = {
  privateStateProvider:    PrivateStateProvider    // local persistent per-contract state + signing keys
  publicDataProvider:      PublicDataProvider      // indexer reads
  zkConfigProvider:        ZKConfigProvider        // fetches prover/verifier/zkir per circuit
  proofProvider:           ProofProvider           // proves unproven txs
  walletProvider:          WalletProvider          // balances txs, holds spending keys
  midnightProvider:        MidnightProvider        // submits txs (NOTHING else)
  config:                  MidnightConfig          // network id, and the TTL of every tx
  contractModuleProvider?: ContractModuleProvider  // compiled modules of cross-contract callees
  loggerProvider?:         LoggerProvider
}
```

**midnight-rs** bundles most of these into one [`MidnightProvider`](../crates/midnight-provider/src/provider.rs). The name is the same as a midnight-js interface, but the scope is much wider. Our `MidnightProvider<W>` holds the node WebSocket connection, a `Prover`, an optional private-state store and the submission path. It also holds the wallet `W` that it gets. It calls the wallet only through the `MidnightWallet` trait, which funds and signs. The wallet keeps the indexer endpoint that it synced from (see [Endpoints](#endpoints)).

| midnight-js abstraction       | midnight-rs equivalent                                                                              |
| ----------------------------- | --------------------------------------------------------------------------------------------------- |
| `MidnightProvider.submitTx`   | `MidnightProvider::send_tx_envelope`, or `send_transaction` for a `TransactionRequest`              |
| `PublicDataProvider`          | The `NodeApi` trait, which `MidnightProvider` implements: `get_contract_state` and the block reads. The contract event reads of `Contract` use the indexer (see [Contract events](#contract-events)) |
| `WalletProvider`              | The `MidnightWallet` trait, which `Wallet` implements (`fund_transaction` funds, `sign_transaction` signs), plus `merge_transactions` / `TransactionRequest::sponsor` (see "Combining and balancing transactions") |
| `ProofProvider`               | `Prover`, set with `with_prover`: `Prover::local()` by default, or `Prover::remote(url)` |
| `ZKConfigProvider`            | The `ZkConfigProvider` trait, set with `with_zk_config`, where a path gives the default `FsZkConfigProvider` |
| `MidnightConfig`              | None. The node gives the network, and each transaction takes its own TTL (see [The TTL of a transaction](#the-ttl-of-a-transaction)) |
| `ContractModuleProvider`      | None. The interpreter refuses a cross-contract call (see [Open gaps](#open-gaps)) |
| `PrivateStateProvider`        | `midnight-private-state` crate (`FsPrivateStateProvider`); threaded through witnesses via `WitnessContext` — see below |
| `LoggerProvider`              | The `tracing` crate facade — implicit, not a provider                                               |

Neither shape is right or wrong. The TS split lets you swap a remote prover, a browser-wallet-based balancer, or an HTTP-fed `ZKConfigProvider` without touching the rest. Our bundled shape is shorter to set up and statically typed end-to-end at the cost of less swappability. The proof backend (`with_prover`) and the zk artifact source (`with_zk_config`) are pluggable.

### Endpoints

midnight-js names the public endpoints with `networks.preview()`, `networks.preprod(token)` and `networks.mainnet(token)`. Blockfrost serves the indexer and the node RPC of preprod and mainnet, and midnight-js puts the Blockfrost `project_id` in the query of each URL. midnight-rs has no presets, so the caller gives each URL:

- The wallet sync takes an [`IndexerEndpoint`](../crates/midnight-indexer-client/src/endpoint.rs) or a URL string. `IndexerEndpoint::new("https://midnight-preprod.blockfrost.io/api/v0").with_credential("project_id", token)?` sends the token in a request header. The indexer client refuses a URL with a query, because it writes the URL into logs and error messages. It follows no redirect, so the header never goes to another host. The wallet keeps the endpoint for its later resyncs.
- `MidnightProvider::new` takes the node URL as it is, so a Blockfrost node URL keeps its `?project_id=` query. The provider writes the URL into its logs and its `Debug` with no query and no user name or password. The `DEBUG` level of the targets `jsonrpsee-client` and `subxt-reconnecting-rpc-client` writes the URL into the log on each connect and reconnect. With a credential in the URL, keep that level off for those targets.
- `Contract::latest_events` and `Contract::indexer_events_at` take an indexer URL with no credential, so they do not reach Blockfrost.

### Remote proving

`Prover::remote(url)` follows the request rules of midnight-js's `httpClientProofProvider`. Each `/check` or `/prove` request has a deadline of 300 s, retries included. The client retries a 5xx answer or a transport failure up to three times. It waits for the server's `Retry-After`, or for an exponential backoff. It follows no redirect, because the request body holds the witness values. Like midnight-js, it logs a warning for an `http://` URL to a host other than loopback. As in midnight-js, each request goes to `/check` or `/prove` under the path of the URL, with the query of the URL after that path. So a token in the query reaches the server.

The differences:

- midnight-js retries only 429, 500 and 503. midnight-rs retries every 5xx.
- midnight-js retries a full queue (429) up to three times. midnight-rs retries it until the deadline, with a backoff of at most 10 s, as the wallet SDK does.
- midnight-rs keeps at most 10 requests of one `Prover` at its server, the default job queue of a ledger 9 proof server, as the wallet SDK does. midnight-js sets no such limit.
- midnight-js takes a timeout and request headers, such as an API key. `Prover::remote` takes a URL only.
- midnight-rs keeps the user name, the password and the query of the URL out of its logs, its errors and its `Debug`. midnight-js writes the URL, its query included, into its errors.
- midnight-js refuses a URL that does not parse, or whose scheme is not `http` or `https`, when the provider is made. `Prover::remote` cannot fail, so the provider refuses such a URL at each transaction, before the wallet funds it.

## Transaction lifecycle

The two SDKs agree on what *needs* to happen to land a transaction; they slice the steps differently.

### midnight-js: pipeline as four explicit provider calls

```
proofProvider.proveTx(unproven)        → proven           (ZK proofs)
walletProvider.balanceTx(proven)       → finalized        (Dust fees, binding randomness)
midnightProvider.submitTx(finalized)   → txId
publicDataProvider.watchForTxData(id)  → FinalizedTxRead  (no bound unless maxWaitMs sets one)
```

Each step is a separate provider, so you can plug in a remote prover, a browser wallet, etc.

### midnight-rs: combined `fill` then `send`

```
provider.fill(TransactionRequest::transfer([...])).await
    │
    └─ internally:
       1. fill: the network, the ledger parameters and the TTL from node queries
       2. MidnightWallet::fund_transaction: resync the wallet against the
          indexer, select inputs from local state, balance Dust fees
          (speculative_spend loop), and reserve them
       3. prove (with the provider's prover: in process by default, or
          Prover::remote set with with_prover)
       4. MidnightWallet::sign_transaction → TxEnvelope

provider.send_tx_envelope(envelope).await → PendingTx
pending.get_receipt().await             → TransactionReceipt
```

The "balance" step runs inside the wallet's funding because it iterates between balancing and mock-proving until the Dust fee is right. The real proof follows in the provider, with the wallet free. For **your own** transaction there is no standalone `proveTx` you call separately.

What you *can* do is stop before submission and get the signed transaction back: `fill` returns the `TxEnvelope` without a send, and `TxEnvelope::into_bytes` gives its proven bytes. A contract call's `contract.circuits().<circuit>().without_fee().await` returns the call with no fee, for a sponsor. That is the hook the multi-party flows in the next section build on.

The one-shot paths (`provider.send_transaction(request).await` and `Contract::deploy(...).send().await`) collapse the fill, the proof and the submit into one call. The wait is a call on the pending handle that they return.

### The TTL of a transaction

midnight-js applies `config.ttlSeconds` of the provider set to every transaction that it builds, and passes it to `walletProvider.balanceTx`. By default, midnight-rs gives a transaction the chain's `global_ttl`, the longest TTL that the chain accepts. A `TransactionRequest`, a generated call builder, a `DeployBuilder` and a `ContractMaintenance` each take a shorter TTL with `with_ttl`. A shorter TTL bounds how long a transaction that never confirms can still land, and so how long the wallet holds its inputs. A reservation of a build that pays with Dust can end before the TTL, when its Dust leaves the chain's grace period (see [Pending reservations](wallet.md#pending-reservations)).

## Combining and balancing transactions (multi-party)

Several parties can contribute to one transaction (atomic swaps, or "one wallet pays the fees for another's transaction"). midnight-js expresses this with two wallet-SDK primitives. midnight-rs mirrors both, with one gap.

### Merging proven transactions

**midnight-js:** `Transaction.merge(other)` combines two already-proven, each-self-funded transactions into one, unioning their Zswap offers and intents and summing the binding randomness. This is the symmetric case: each party already paid its own fees.

**midnight-rs:** the free function [`merge_transactions(&[bytes, ...])`](../crates/midnight-provider/src/pipeline.rs) does the same, deserializing proven `FinalizedTransaction`s and folding them with the ledger's `Transaction::merge`. Feed it the bytes of `TxEnvelope::into_bytes`:

```rust,ignore
let mine = contract.circuits().withdraw(coin).without_fee().await?.tx.into_bytes();   // proven, not sent
let merged = merge_transactions(&[mine, counterparty_bytes])?;
provider.send_transaction(TransactionRequest::sponsor(merged)).await?;
```

**Segment constraint.** `Transaction::merge` rejects two inputs that both carry an intent at the same segment. The rustdoc of [`merge_transactions`](../crates/midnight-provider/src/pipeline.rs) gives the segment of each kind of build. Both SDKs give each contract call a random segment (midnight-js with `Transaction.fromPartsRandomized`). In `withContractScopedTransaction`, midnight-js moves a colliding segment before it proves the calls. midnight-rs merges proven transactions, so a collision fails the merge. The practical multi-party shape is "one party pays": the contributors fill fee-less (`without_fee`), and one party sponsors with `TransactionRequest::sponsor` (next section).

One subtlety that shapes both SDKs: a bare proven *offer* cannot be merged, only a whole transaction carries the binding randomness the merge needs, and proving discards the per-input randomness a loose offer would require. So the artifacts exchanged are always full transactions, not offers.

### Balancing someone else's transaction (one party pays the fees)

**midnight-js:** `walletProvider.balanceTx(tx, ttl?)` is a single primitive that takes a transaction carrying only its *effects* and makes it submittable: the calling wallet adds inputs to cover any token deficit **and** pays the Dust fees from its own coins. Whoever calls it is the payer. In a two-party swap, Party 1 builds an unbalanced transaction and Party 2 balances it with `balanceTx`.

**midnight-rs:** the same work is split across two calls, matching the two roles:

- [`TransactionRequest::without_fee`](../crates/midnight-types/src/request.rs), the Party-1 side. A request with the fee turned off fills a proven, token-balanced transaction that pays no Dust. Dust is the general fee token, so `without_fee` is not shielded-specific: it applies to a transfer of shielded or unshielded payments, and a generated contract-call builder has its own `.without_fee()`. The result is a `TxEnvelope` that a send refuses (it is not valid alone); hand its bytes (`into_bytes`) to the payer. A contract call's `.without_fee()` gives a `FeeLessCall`: the `TxEnvelope` (`tx`), and the private state after the call's witnesses (`next_private_state`, ↔ midnight-js `private.nextPrivateState` of `createUnprovenCallTx`). The SDK records no snapshot for it, because only the payer sees the verdict. After the payer's transaction applied, the caller writes the state to the journal with `NextPrivateState::record` and the payer's receipt. The record refuses the state when another call changed the journal head after the witnesses ran.
- [`TransactionRequest::sponsor(bytes)`](../crates/midnight-types/src/request.rs), the Party-2 (payer) side. Takes the other party's proven, fee-less transaction and pays its Dust fees from *this* wallet. `send_transaction` sends the completed transaction. It hands the Dust back when the node never gets it, when the node rejects it, or when the chain applies no part of it. The fill draws Dust for the fee estimate and prices each round with a mock proof, until the Dust covers the (growing) fee. It then proves the fee intent once and merges it in. It is the same balancing loop a transfer runs, but against a finished external transaction and leaving its proofs untouched.

```rust,ignore
// Party 1 (owns the coin, pays nothing): a fee-less transaction.
let partial = alice
    .fill(
        TransactionRequest::transfer([Payment::Shielded { token, amount: 5, to: alice_recipient }])
            .without_fee(),
    )
    .await?
    .into_bytes();
// Party 2 (pays all the fees):
bob.send_transaction(TransactionRequest::sponsor(partial)).await?;
```

**The remaining gap.** midnight-js's `balanceTx` also covers a **token deficit** from the balancing wallet: the balancer can supply its *own* tokens, not just fees, in a *single* unbalanced transaction. Our `TransactionRequest::sponsor` is **fee-only**: it pays the Dust fee, and the fill refuses a deficit of any token. This matters only for the asymmetric shape where one wallet both provides the missing tokens and pays the fees for another's transaction. The native two-party swap (next section) does not need it. Its two mirrored halves cancel their tokens on merge, and only the Dust fee is left to cover. The refusal also guards the payer against bytes that ask it to pay tokens. So a sponsor that covers tokens first needs a way for the payer to state the terms that it agreed to.

### Native two-party token swaps

**midnight-js:** the wallet-SDK's `initSwap` builds one side of a cross-token swap: an unproven transaction recipe that gives one token and takes another, net unbalanced. It pays no fee unless its `payFees` option is set, and its legs can be shielded or unshielded. Two mirrored halves merge into a balanced swap a sponsor funds and submits.

**midnight-rs:** [`TransactionRequest::shielded_swap(give, give_amount, receive, receive_amount)`](../crates/midnight-types/src/request.rs) is the equivalent. Each party fills its half: a fee-less Zswap offer that spends `give_amount` of `give` and creates an output for `receive_amount` of `receive` payable to itself, with give-side change returned. The half is net unbalanced (`+give`, `-receive`) and so inherently fee-less. The two halves are exact mirrors, so merging them cancels both tokens into a balanced, fee-less transaction whose only shortfall is Dust, which `TransactionRequest::sponsor` covers:

```rust,ignore
// Party A: give dx of X, receive dy of Y (to A's own wallet).
let a_half = alice.fill(TransactionRequest::shielded_swap(token_x, dx, token_y, dy)).await?;
// Party B: the exact mirror.
let b_half = bob.fill(TransactionRequest::shielded_swap(token_y, dy, token_x, dx)).await?;

// A sponsor (either party or a third party) combines and pays the fees:
let swap = merge_transactions(&[a_half.into_bytes(), b_half.into_bytes()])?;
sponsor.send_transaction(TransactionRequest::sponsor(swap)).await?;
```

Because each half carries only a guaranteed Zswap offer and no intent, two halves merge with no segment collision, and the sponsor's fee intent rides its own segment. The two halves must carry exactly mirrored `(token, amount)` pairs. Otherwise the merge holds a deficit or a surplus of a token, and the sponsor refuses it. The builder cannot enforce the counterparty's side. A half gives and takes shielded tokens only. See [`examples/shielded-swap`](../examples/shielded-swap) for the end-to-end flow.

### Spending your own coin in a call, and coin discovery

Two smaller pieces round out the parity:

- **Naming a coin.** midnight-js's balancer auto-selects coins by amount, and so does the wallet for a call: it covers each shielded deficit of the call, such as a `receiveShielded(coin)`, with coins it selects, and returns the change. It covers an unshielded token that the guaranteed part of a call takes with `receiveUnshielded` from UTXOs it selects, and returns the change too. `Wallet::spendable_shielded_coins()` enumerates the wallet's coins with their nonces and nullifiers, and `contract.circuits().<circuit>().with_shielded_inputs([coin])` names exact, nullifier-pinned coins that the wallet spends first.
- **Coin discovery.** midnight-js returns the coins that a call creates for the caller as `newCoins`, in the private data of the call result. Our analogue is `with_coin_encryption_keys` on a call: it attaches a discovery ciphertext to circuit-created outputs so the recipient finds them through normal sync (no `watchFor`). Different mechanism, same goal.

## Guaranteed vs Fallible transaction phases

A Midnight transaction has **two phases** that execute in order. midnight-js's governance code documents the model explicitly; the same rules apply to transactions built by this SDK.

**Guaranteed phase.** Runs first. Covers fee payment, Zswap input/output validity, signature checks. If anything in this phase fails, the transaction applies nothing. Normally the node rejects it at submission and the extrinsic never reaches a block, so there is no on-chain record at all. The exception is a dispatch that errors: the extrinsic still lands in a block, the pallet emits `System::ExtrinsicFailed` rather than an outcome event, and the SDK reports that as `NotApplied::Failure`.

**Fallible phase.** Runs second. Covers contract calls, verifier-key updates, and other state mutations that the chain wants to record even on failure. If the fallible phase fails, the transaction **is included in a block** but its `TransactionResult` is `PartialSuccess` (or `Failure`) rather than `SucceedEntirely`. Fees are still paid; the partial mutation is **not** applied.

midnight-rs and the wallet SDK that midnight-js uses both put a NIGHT transfer in the fallible unshielded offer. The time to dismiss counts the application of the guaranteed unshielded offer, and there each NIGHT input and output updates the Dust generation tree. So a guaranteed transfer of a few NIGHT UTXOs is refused. When the fallible offer of a transfer that pays NIGHT fails, the transaction still pays the fee and the shielded payments, and drops every unshielded payment. A transfer with no NIGHT payment keeps its unshielded offer guaranteed.

Practical consequences for SDK callers:

- `pending.get_receipt().await` returning successfully means the extrinsic carrying the transaction is in a finalized block, and the chain applied the transaction there. A transaction that landed but did not apply fails the wait with `ProviderError::NotApplied`.
- A contract call can land on-chain and still do nothing useful. A contract call's `get_receipt` reports that as `ContractError::TransactionFailed`, and on the `send_transaction` path `get_receipt` reports it as `ProviderError::NotApplied`. An `Ok` from either means the call applied.
- For multi-step intents (e.g. shielded offer + contract call), one segment can succeed while another fails. The chain records this as `PartialSuccess`.
- Before the wait returns `NotApplied`, it hands back to the wallet the inputs that the transaction did not spend. After a `Failure` that `System::ExtrinsicFailed` confirms, all inputs go back. After a `PartialSuccess`, each reserved unshielded UTXO that the `Midnight::UnshieldedTokens` event of the transaction does not list as spent goes back. That event names no shielded coin and no Dust, so the shielded coins of a failed segment stay reserved until the reservation expires. The wallet SDK reads the failed segments from the indexer instead, and frees their inputs.

`get_receipt` returns [`TransactionReceipt`](../crates/midnight-provider/src/submit.rs), which carries the block hash, the extrinsic hash and the Midnight transaction hash. The chain's verdict comes from the events the pallet emits for the transaction, read off the block the SDK is already waiting on, so separating "the extrinsic is in a block" from "the transaction applied" needs no indexer and no second call. Only a transaction that the chain applied (`TxApplied`) reaches the caller as `Ok`. For a partial success and a failure, the wait fails with `ProviderError::NotApplied`, so `?` stops on a transaction that did not apply:

```rust,ignore
let pending = provider
    .send_transaction(TransactionRequest::transfer([Payment::Unshielded {
        token: NIGHT,
        amount: 100,
        to: recipient,
    }]))
    .await?;
pending.get_receipt().await?;
```

A caller that branches on the outcome matches the result of the wait. The variant of the `NotApplied` tells the two failures apart, and each variant holds the `TransactionReceipt`:

```rust,ignore
match pending.get_receipt().await {
    Ok(receipt) => { /* applied */ }
    Err(ProviderError::NotApplied(not_applied)) => match *not_applied {
        NotApplied::PartialSuccess(_) => { /* guaranteed phase committed, a fallible segment did not */ }
        NotApplied::Failure(_)        => { /* the dispatch errored: the extrinsic is on chain, the
                                              transaction applied nothing, and no fees were taken */ }
    },
    Err(other) => { /* no verdict: see `SubmitError` below */ }
}
```

What the events do not carry is which segment failed. Every transaction the SDK builds holds one fallible segment that can fail, so `PartialSuccess` is unambiguous there. A call pays its Dust fee in an intent of its own, at segment `0xFEED` or at the first free segment above it. A transfer with an unshielded payment, a Dust registration, a deploy or a maintenance update carries its Dust fee in its intent at segment 1. That intent also holds the unshielded payments, the registration or the contract action. A transfer with no unshielded payment has no other intent, so its segment-1 intent holds the Dust actions alone. For a transfer that pays NIGHT, `PartialSuccess` means that its unshielded payments failed and its shielded payments applied. The ledger applies all Dust spends and registrations in the guaranteed phase, before any fallible segment, so they cannot fail with the fallible part. A merged multi-party transaction (`merge_transactions`, two `shielded_swap` halves) holds several fallible segments, and the SDK does not report which of them failed.

When `get_receipt` fails with no verdict, the error is `ProviderError::Submission` carrying a typed [`SubmitError`](../crates/midnight-provider/src/submit.rs) instead of a string to parse. The variants encode the retry semantics: `Invalid` is a definitive node rejection (safe to rebuild and resubmit), and `Dropped` and `NodeError` are not (the tx may still be re-included; resubmitting the same inputs risks a double spend). `WatchStream` means that the watch subscription itself broke while the fate of the tx stayed unknown. `VerdictFetch` means that the tx is in a block, but the SDK could not read its outcome events.

## Contract events

A Compact circuit emits an event (MIP-0002) with `emit`. midnight-js returns the events of a call as `Ledger9CallResultPublic.logEvents`, in emission order across the whole call tree. Each `Ledger9LogEvent` carries the address of the contract that emitted it, and `Ledger9ContractLog.decodeAll` (compact-js `ContractLog.decodeAll`) decodes them.

midnight-rs returns the events in the `events` field of `CallOutcome` (from `PendingCall::get_receipt`) and of `Simulated` (from `.simulate()`). The interpreter puts them on `ExecutionResult::events`. Each item is the upstream `VersionedLogItem`, re-exported with its `LogEventType` from `midnight_contract::runtime`. It holds a version, an event type and the event data as a raw `StateValue`. `Misc::decode_event`, from the same module, decodes a `Misc` event into its `name` and `payload`. A custom Compact event is a `Misc`.

The differences:

- An item carries no address. The interpreter refuses a cross-contract call, so every event comes from the called contract, and the caller has its address.
- `ContractLog.decodeAll` decodes every event type. The SDK decodes only `Misc`. The ten standard events (`ShieldedSpend` to `Unpaused`) have no typed decode, so read their data with the cell helpers of `midnight_typed_state`, such as `cell_as`.
- `ContractLog.decodeAll` marks a version 0 item as degraded. It reads every other version with the version 1 layout, and does not check the width of the data. `Misc::decode_event` returns a `DecodeEventError` for a version other than 1 and for data that is not one cell under the alignment `bytes(288)`.
- The local run decodes each event as the ledger 9 VM does, so the SDK returns the event that the chain emits.

### The events of other calls

midnight-js reads the events of other calls from the indexer. `PublicDataProvider.queryContractEvents` reads a page of the events of one contract, and `contractEventsObservable` replays them from a cursor, then follows the chain. midnight-rs also reads them from the indexer, with two reads on the contract handle. `Contract::latest_events` reads the indexer, as `queryContractEvents` and `contractEventsObservable` do. `Contract::indexer_events_at` reads one block. The node publishes no contract events, and its outcome event of a partly successful transaction does not say which segments applied, so midnight-rs has no node read of events.

| | `contract.latest_events(indexer_url, from)` | `contract.indexer_events_at(indexer_url, block_hash)` |
|---|---|---|
| Purpose | the latest events of this contract | the events of this contract at a given block, with no event above it |
| Source | the indexer: a `contractEvents` subscription bounded by `toBlock` | the indexer: a `contractEvents` subscription from the block's height to the same height |
| Selection | from a start block to the indexer's latest block | one block, by hash. `None` when the indexer does not hold it |

Each read gives `ContractEvent` records. `Misc::decode_event` decodes a `Misc` event. `CallOutcome.events` stays the way to get the events of your own call.

### The latest events, from the indexer

`Contract::latest_events(indexer_url, from)` reads the indexer's `contractEvents` subscription, from the block at `from` to the indexer's latest block at the start of the read. It returns `LatestEvents`. Its `blocks` hold one `BlockEvents { height, hash, events }` for each block with an event of the contract, by height. Its `next_height` is the first height that the read did not cover. `FromBlock::Latest` starts at the indexer's latest block. To follow the contract, read again from `FromBlock::Height(next_height)`.

The differences:

- The read reaches preview, the devnets and a self-hosted indexer of the 4.4 line. It takes no credential, so it does not reach Blockfrost. It does not reach an indexer of the 4.3 line, which has no `contractEvents`. The indexer marks `contractEvents` `@beta`.
- The indexer leaves out a transaction that Council, TechnicalCommittee, FederatedAuthority or the Scheduler dispatches. The events of such a transaction are missing, with no error.
- The indexer runs each finalized transaction on its own copy of the ledger. The node does not check that run, and midnight-rs has no second source for the events.
- The SDK decodes each `ContractEvent` from `raw`, the ledger event that the indexer stores, and not from the fields that the indexer decodes. It checks that the ledger event is a `ContractLog` of the contract, from the transaction of its row, in the range of the read.
- The read has no page. It holds every event of its range in memory.
- Each row, and the end of the read, must come within 60 s of the one before. If not, the read fails with `ContractError::Indexer`, with `retryable` true.

### The events of a block, from the indexer

`Contract::indexer_events_at(indexer_url, block_hash)` reads the events of one block from the indexer. It queries the indexer for the block with `block_hash`, then reads the `contractEvents` subscription at the height of that block only. So a caller that reads the contract state at a finalized block can read the events of that block, and of no block above it. It returns `None` when the indexer does not hold the block: the indexer holds finalized blocks only, and trails the node. It refuses a block answer or a row with another hash. Each other difference of `latest_events` applies to it too.

## ZK artifacts

A Compact circuit compiles to three files per circuit name `<C>`:

| File                 | Purpose                                                       | Consumer                                |
| -------------------- | ------------------------------------------------------------- | --------------------------------------- |
| `keys/<C>.prover`    | Prover key — generates the ZK proof for a transcript          | Local / remote prover                   |
| `keys/<C>.verifier`  | Verifier key — embedded in `ContractState.operations` on deploy. The node uses it to verify proofs. | `ContractState` (on-chain) + node verifier |
| `zkir/<C>.bzkir`     | Zero-knowledge intermediate representation — the circuit's arithmetic layout | Prover                                  |

**midnight-js** abstracts all three behind the `ZKConfigProvider` abstract class. Implementations include:

- `node-zk-config-provider`: reads from the file system (server-side Node).
- `fetch-zk-config-provider`: fetches over HTTP (browser, embedded clients).

Both check the size and the SHA-256 of each file against the integrity manifest that compactc writes. `ZKConfigProvider.asKeyMaterialProvider` hands the artifacts to a browser wallet that proves through the DApp connector (`dapp-connector-proof-provider`). This lets a browser app or a no-filesystem environment ship the same SDK as a server-side app.

**midnight-rs** abstracts them behind its own `ZkConfigProvider` trait, which `with_zk_config` takes. A path gives the default `FsZkConfigProvider`, which reads the `keys/` and `zkir/` subdirectories of that path. To serve the artifacts from an embedded bundle, memory or a remote service, implement the trait and pass an `Arc` of it. `FsZkConfigProvider` does not read the integrity manifest.

Before a call runs its circuit, midnight-rs compares the circuit's local verifier key with the key in the contract state. It refuses a difference with `ContractError::VerifierKeyMismatch`, before any proof. midnight-js checks every circuit when `findDeployedContract` connects, or only the circuits that its `circuitIds` option names. A failed check throws `ContractTypeError`. A ledger 9 call refuses a missing operation, or an operation with no verifier key (`BlankVerifierKeySlotError`), before the proof. It does not compare the keys.

Before the proof, both SDKs also check the unproven call with the ledger. midnight-js 6.0.0 does it with `assertCallTxWellFormed`, and midnight-rs does it in the fill of a call. Both run `wellFormed` on a blank ledger with the network and the chain's ledger parameters, with the proof, signature, balance and limit checks off. midnight-js checks at the wall-clock time, and midnight-rs at the chain time that the TTLs count from. A refusal in midnight-rs is `ProviderError::Wallet(WalletError::Transfer(_))`, and its message names the ledger's reason.

## Contract maintenance / governance

The chain supports three governance operations on a deployed contract:

- **Insert verifier key.** Add a verifier key for a circuit ID. The ledger refuses an insert when the circuit already has a key of that version, so a rotation removes the old key and inserts the new one in one update. Needed when you add circuits after deployment or rotate ZK setup.
- **Remove verifier key.** Mark a circuit as no longer callable.
- **Replace contract maintenance authority.** Change which signing key controls future maintenance updates.

midnight-js: see `packages/contracts/src/governance/` (`submit-insert-vk-tx.ts`, `submit-remove-vk-tx.ts`, `submit-replace-authority-tx.ts`).

midnight-rs: exposed via `Contract::maintenance()` on a contract handle, which returns a `ContractMaintenance` builder. Chain `insert_verifier_key`, `remove_verifier_key`, and `replace_authority` (applied in order, atomically, in one signed update), then `prepare()` for a `PreparedMaintenance`. `with_ttl` gives the update a shorter TTL. `prepare()` checks the verifier-key steps in order against the contract state. It refuses an insert for a circuit that has a key, and a removal for a circuit with no key. Signing is caller-controlled: read `data_to_sign()`, attach signatures with `sign(committee_index, key)` / `add_signature(...)`, then call `send()`, which submits the update and returns a `PendingTx`. No step gives the proven bytes without a submit. The initial authority is set at deploy via `DeployBuilder::with_maintenance_authority`, and `Contract::maintenance_authority()` reads the current committee. The SDK never stores a key. See [`contract-maintenance-governance.md`](./contract-maintenance-governance.md).

## Per-contract private state

Some contracts use witnesses that are themselves stateful (counters, secret balances, etc.). midnight-js stores a private state through `PrivateStateProvider`, under the contract address and a `privateStateId` that the app chooses. It stores the signing key of the contract under the contract address. The `level-private-state-provider` package backs this with LevelDB, encrypts the private state at rest with a password from `privateStoragePasswordProvider`, and supports encrypted export / import.

midnight-rs: the `midnight-private-state` crate has a `PrivateStateProvider` trait plus a filesystem default (`FsPrivateStateProvider`) that stores opaque per-contract private-state blobs, with password-encrypted (Argon2id + AES-256-GCM) export/import. It has no slot for a contract's signing key: contract maintenance signs with a key that the caller holds (see [`contract-maintenance-governance.md`](./contract-maintenance-governance.md)). Unlike midnight-js, it stores the private state in plaintext at rest, and only the export is encrypted. Attach it with `MidnightProvider::with_private_state(...)`. See [`private-state.md`](./private-state.md).

Each change to a journal holds an exclusive lock on `<root>/journal.lock`, so several stores and several processes can share one root (see [the filesystem default](./private-state.md#filesystem-default-fsprivatestateprovider)). The midnight-js LevelDB store runs the operations on one database in call order within a process, and LevelDB refuses a second Node process.

Private state is also **threaded** through witness execution, matching midnight-js. `WitnessProvider::call_witness(ctx, name, args)` takes a `&mut WitnessContext` carrying the mutable private state (the analogue of midnight-js's `(ctx, ...args) => [newPS, result]`). When a `PrivateStateProvider` is attached, a circuit call loads the contract's state before execution and threads it through the witnesses. It records the state after the call as a `Pending` snapshot before the submit. It then settles the snapshot by the chain's verdict (see [`private-state.md`](./private-state.md)). So stateful-witness contracts work across calls without the caller managing storage. midnight-js writes the next private state only after the chain applies the whole call, and midnight-rs confirms its snapshot then. After any other verdict both keep the old state, and put the computed one on the error: midnight-js on `TxFailedError`, midnight-rs on `ContractError::TransactionFailed`. A partial success can apply the part of a call before a `kernel.checkpoint()`, so the caller can keep that state (`NextPrivateState::record`).

Private state is keyed by contract address only. A Compact contract has exactly one private-state type shared by all its witnesses, so a store holds one blob per contract (the caller packs every private variable into it). midnight-js adds the `privateStateId` to the key, so one store can hold several private states for one contract. A program that holds two private states for one contract uses two stores (see [Two private states on one contract](./private-state.md#two-private-states-on-one-contract)). `findDeployedContract` can store an `initialPrivateState` when it connects. `Contract::at` takes no private state, and the `Witnesses` value carries that data instead (see [Starting a joined contract from off-chain data](./private-state.md#starting-a-joined-contract-from-off-chain-data)).

## Deploy and the constructor

Both SDKs run the contract's Compact constructor locally when they deploy, and deploy the state that it leaves. midnight-js runs `contractExec.initialize(initialPrivateState, ...args)` from `deployContract` (`packages/contracts/src/unproven-deploy-tx.ts`). midnight-rs runs the constructor's analyzed IR with the interpreter, from the generated `Contract::deploy`. Both run it with the wallet's coin public key for `ownPublicKey()` and the wall-clock time. midnight-js runs it at the zero contract address, `dummyContractAddress()`, so `kernel.self()` there reads zeros ([LFDT-Minokawa/compact#117](https://github.com/LFDT-Minokawa/compact/issues/117)). midnight-rs runs it with no address, and refuses a constructor that reads `kernel.self()`.

| midnight-js `deployContract` option | midnight-rs generated `DeployBuilder` |
| --- | --- |
| `args` | `with_constructor_args(..)`, typed from the constructor's parameters. It exists only for a constructor with parameters. |
| `initialPrivateState` | `with_initial_private_state(state)`, after `with_witnesses(&w)`. They exist only for a contract with witnesses. |
| `privateStateId` | none: the journal keys the private state by the contract address (see [Per-contract private state](#per-contract-private-state)) |
| none | `with_initial_state(state)`: deploy `state` as it is and skip the constructor |

The differences:

- midnight-js stores the private state with `privateStateProvider.set` after the deploy finalizes, and only when the caller gives a `privateStateId`. It refuses an `initialPrivateState` without a `privateStateId`, and the reverse, with `IncompleteDeployContractPrivateStateConfig`. Without either, it stores nothing, also when the constructor's witnesses leave a private state. midnight-rs records the private state as a `Pending` snapshot before the submit, as for a call. It refuses a private state to record when no store is attached.
- midnight-js drops the ledger effects of the constructor, and puts its Zswap outputs into the guaranteed offer of the deploy (`zswapStateToOffer`). midnight-rs refuses a constructor with a ledger effect, a Zswap input or a Zswap output, with `ContractError::Construction`, before any proof.
- compact-js gives the contract a maintenance authority with one key from a sampled signing key. midnight-rs keeps the empty committee unless the caller sets one with `with_maintenance_authority`.

## Open gaps

This section lists what a program can do with the JavaScript tooling and cannot do with midnight-rs. It then lists the differences that midnight-rs keeps on purpose. Each gap names what it waits on:

- **An open design decision.** The maintainers have not chosen the shape or the scope.
- **An upstream change.** A release of the compiler, the ledger or midnight-node must come first.
- **A consumer.** midnight-rs adds a public item only when a program other than its own tests needs it.
- **Implementation work only.** Nothing blocks it.

### What the JavaScript tooling has that midnight-rs lacks

#### Contracts

- **Artifacts of the release compiler.** midnight-rs reads the analyzed IR that only a [fork of the compiler](../README.md#compile-a-contract) at 0.37 writes, and `contract!` refuses an artifact of another compiler line. For every midnight-rs source that both accept, the fork writes the same ZKIR and contract JavaScript as upstream compactc 0.37. *Waits on:* an upstream change (a release compiler that writes the analyzed IR).
- **Cross-contract calls.** midnight-js runs a circuit that calls another contract: `Ledger9CrossContractConfig` and the `contractModuleProvider` resolve each callee to its compiled module. midnight-rs generates bindings for such a circuit, but the interpreter refuses the call with `InterpreterError::Unsupported`. *Waits on:* an open design decision.
- **Some generic structs at two instantiations.** `contract!` gives an exported generic struct one generic Rust struct, such as `Pair<T>` for `Pair<Field>` and `Pair<Bytes<32>>`, as compactc's TypeScript gives one generic type. It refuses two cases: a generic struct that the contract does not export, at two instantiations, because the analyzed IR prints no declaration for it; and a struct with a size parameter, used at a size other than the printed default. *Waits on:* implementation work in the compiler fork, which must print the declaration of every struct and the size parameters of a declaration.
- **Merkle tree paths for witnesses.** The JavaScript ledger accessor of a Merkle tree finds the path of a leaf with `findPathForLeaf`. midnight-rs has no such accessor method. The caller finds the path before the call. `contract_state()` of the generated ledger view gives the state, and slot 0 of a tree field holds the ledger's `MerkleTree` (`StateValue::BoundedMerkleTree`). Its `find_path_for_leaf` and `path_for_leaf` return a `MerklePath` with public fields, which the caller copies into the generated `MerkleTreePath` that the witness returns. *Waits on:* a consumer.
- **Typed standard events.** `ContractLog.decodeAll` decodes the standard events and `Misc`. midnight-rs decodes `Misc` only (see [Contract events](#contract-events)). *Waits on:* a consumer that reads a standard event.
- **Witnesses that read the ledger.** A midnight-js witness gets the ledger state and the address of the contract beside the private state. A midnight-rs witness gets the private state, and its `Witnesses` value can carry other data. *Waits on:* an open design decision.
- **Shielded coins that a contract holds.** midnight-js builds a call that spends a coin that the contract holds, such as the coin of a vault or an escrow. It proves the spend against the Zswap state of the contract. A midnight-rs call spends a coin of the contract only when the same call creates it, and refuses any other with `ContractError::Construction`. *Waits on:* an open design decision.

#### Transactions

- **Calls and deploys that are built but not proven.** midnight-js `createUnprovenCallTx` and `createUnprovenDeployTx` return the unproven transaction with its private state and its new coins, and store nothing. The wallet SDK gives the fee of a transaction before the submit, and proves an unproven transaction that the caller holds. midnight-rs proves inside `fill`, and gives no fee quote. A call's `.without_fee()` gives proven bytes and the next private state. *Waits on:* an open design decision on a build-only stage for calls and deploys.
- **Several calls of one contract in one transaction.** midnight-js `withContractScopedTransaction` runs several calls of one contract in order, each on the state that the call before it left, and sends them as one transaction. midnight-rs gives each call a segment of its own, so calls built apart merge (see [Merging proven transactions](#merging-proven-transactions)). Each of those calls runs on the contract state from before the merge, so the calls of one contract cannot build on each other. *Waits on:* implementation work.
- **Token deficits of a foreign transaction, and swaps with unshielded legs.** `balanceTx` covers the token deficits of a transaction that another party built, and `initSwap` takes unshielded legs. `TransactionRequest::sponsor` pays the Dust fee only, and `shielded_swap` takes shielded tokens only (see [the remaining gap](#balancing-someone-elses-transaction-one-party-pays-the-fees)). *Waits on:* an open design decision on how a payer states the terms that it agreed to. Tracked in [#401](https://github.com/Moonsong-Labs/midnight-rs/issues/401).
- **The verdict of a transaction that the process does not track.** midnight-js `watchForTxData` finds any transaction on the indexer. midnight-rs gets a verdict only through the `PendingTx` of the send. After a restart, a dropped handle, or a wait that fails with `SubmitError::WatchStream`, the SDK cannot tell whether the transaction landed. *Waits on:* a consumer of the node read of block bodies and events that it needs. Tracked in [#398](https://github.com/Moonsong-Labs/midnight-rs/issues/398).
- **A relay with no wallet.** midnight-js submits a finished transaction through `MidnightProvider.submitTx`, and the wallet SDK through `submitTransaction`. midnight-rs relays finished bytes with `TransactionRequest::sponsor`, which needs a provider with a synced wallet. *Waits on:* a consumer.
- **Moving or ending Dust generation.** The wallet SDK deregisters NIGHT from Dust generation, and can register a UTXO that already generates Dust. midnight-rs registers only a tNIGHT UTXO that generates no Dust. When every tNIGHT UTXO of the wallet generates Dust, for its own key or for another key, a registration fails. In that state the wallet cannot move the generation to another key. No request ends the generation. *Waits on:* a consumer.
- **A second Dust selection, largest first.** When its coin order uses up the Dust before it covers the fee, the wallet SDK tries once more with the largest Dust outputs first. midnight-rs takes the order of the midnight-node helpers that it links, and makes no second try. *Waits on:* an upstream change, a ledger 9 release of the helpers with that order.

#### Wallet

- **Streams of chain data.** midnight-js `PublicDataProvider` gives RxJS streams, such as `contractStateObservable` and `unshieldedBalancesObservable`, and waits for one record, such as `watchForContractState`. midnight-rs reads contract state at a block, and has no stream of contract state or contract balance. For the wallet, `WalletBuilder::sync_with_progress` reports the progress of the first sync as `SyncProgress` events. `Wallet::sync_in_background` then returns a `BackgroundSync`. Its `wait_until` waits until a condition on the balance holds, and its `last_error` gives the error of the last pass. *Waits on:* a consumer.
- **Transaction history.** The wallet SDK keeps one entry for each transaction, with its status, fees and coins, and the DApp connector pages it with `getTxHistory`. The midnight-rs wallet keeps no history. *Waits on:* a consumer. Tracked in [#399](https://github.com/Moonsong-Labs/midnight-rs/issues/399).
- **Balance details.** The wallet SDK shows the coins of unconfirmed transactions. A midnight-rs balance shows the change of a sent transaction only after a sync sees the transaction. `DustBalance::cap_speck` gives the cap of the DApp connector's `getDustBalance`, counting only tNIGHT that still generates Dust. *Waits on:* a consumer.
- **The wallet state as bytes.** The wallet SDK serializes the state of each wallet as a versioned snapshot, and the app stores it where it likes. midnight-rs keeps the wallet state in a directory. *Waits on:* an open design decision.
- **Other keys and signers.** The wallet SDK derives keys at any account and address index, and can use the ECDSA unshielded key. It signs the unshielded parts of a transaction through a callback, such as an MPC or HSM signer. A midnight-rs wallet uses the default account and index and the Schnorr key, and keeps its keys in process. *Waits on:* an open design decision, and an upstream change in midnight-node for another account or index.
- **Dust sync with no full replay.** The wallet SDK has an opt-in Dust sync that reads only the Dust data of the wallet from the indexer. The midnight-rs wallet replays every ledger 9 Dust event of the chain, in batches. *Waits on:* an open design decision, because the indexer marks some of the queries that it needs `@beta`, and the node serves no Dust tree.
- **A Dust estimate for a registration.** The wallet SDK estimates the fee of a registration, and waits until the NIGHT has generated enough Dust to pay it. midnight-rs fails a registration that the Dust cannot pay with `WalletError::InsufficientDust`, and gives no estimate. *Waits on:* an open design decision.
- **Terms and Conditions.** The wallet SDK reads the URL and the SHA-256 hash of the network's Terms and Conditions, which a wallet app shows to its user. midnight-rs has no such read. *Waits on:* a consumer, such as a wallet app.
- **Network presets.** midnight-js names the public endpoints with `networks.preview()`, `networks.preprod(token)` and `networks.mainnet(token)`. midnight-rs takes each URL from the caller (see [Endpoints](#endpoints)). *Waits on:* a consumer.

#### Private state

- **Encryption at rest.** The midnight-js LevelDB store encrypts each private state and signing key with a key from a password. `FsPrivateStateProvider` writes them in plaintext, to files that only the owner can read on Unix, and encrypts only the export. *Waits on:* an open design decision that also covers the wallet store, which keeps the Dust secret key in plaintext. Tracked in [#400](https://github.com/Moonsong-Labs/midnight-rs/issues/400).
- **A store with bounded growth.** The midnight-js store keeps one value for each contract address and private-state id. The midnight-rs journal adds a file for each call that changes the private state, and keeps every confirmed one. *Waits on:* an open design decision, because a prune must keep the import of an older export working.

#### Proving and artifacts

- **Proof server options.** midnight-js takes a timeout and request headers, such as an API key, for its proof server. `Prover::remote` takes a URL only. A token in the query of that URL reaches the server, as in midnight-js (see [Remote proving](#remote-proving)). *Waits on:* a consumer.
- **A custom proof backend.** midnight-js takes any `ProofProvider`. midnight-rs proves in process or on a proof server, and `Prover::custom` exists only with the `test-util` feature. *Waits on:* a consumer.
- **ZK artifacts over HTTP, and their manifest.** midnight-js fetches artifacts over HTTP, and checks each file against the integrity manifest that compactc writes (see [ZK artifacts](#zk-artifacts)). midnight-rs reads the file system, or a `ZkConfigProvider` that the caller writes, and checks no manifest. *Waits on:* a consumer for an HTTP provider, and implementation work only for the manifest check.

### Deliberate differences

- **Ledger 8 eras.** midnight-js 6.0.0 reads the ledger era of the network for each operation, and runs contracts of the ledger 8 toolchain. Its test kits cover the fork from ledger 8 to ledger 9. midnight-rs builds and reads ledger 9 transactions only, because every public network runs ledger 9. The wallet still reads the shielded coins that it received before the fork (see [Sync](./wallet.md#sync)).
- **Indexer-backed reads.** midnight-js reads contract state, blocks, transactions, deploy records and the protocol version from the indexer. midnight-rs reads contract state, blocks and the verdicts of its own transactions from the node. It uses the indexer only for the wallet sync and for contract events, which the node does not publish. It adds no other read that only the indexer serves, such as the deploy record of a contract address.
- **An indexer that lags.** The wallet SDK and midnight-rs both compare the latest block of the indexer with the finalized block of the node, at the lower of the two heights, and different blocks there fail the sync with `WalletError::IndexerChainMismatch`. The wallet SDK does not report sync completion while the indexer lags. midnight-rs logs a warning and does not fail the sync, because each funding syncs first (see [Indexer trust model](./wallet.md#indexer-trust-model)).
- **A wait with a timeout parameter.** midnight-js bounds a wait with `WatchOptions.maxWaitMs`. midnight-rs sets no deadline on a wait. The caller wraps the wait in `tokio::time::timeout`, and reads the hashes of the transaction before the wait. A node reconnect and the chainHead pin limit of the node both end a wait with `SubmitError::WatchStream`. A caller timeout works only up to that point (see the `PendingTx` docs). `DeployBuilder::with_deploy_timeout` bounds only the wait of `into_contract` when no `get_receipt` ran before it.
- **A TTL per transaction.** midnight-js takes one `ttlSeconds` for a provider set. midnight-rs takes a TTL for each transaction, with the chain's `global_ttl` as the default (see [The TTL of a transaction](#the-ttl-of-a-transaction)).
- **Typed errors.** midnight-js gives each error a code from a table. midnight-rs gives typed error enums, which a caller matches by variant.
- **The DApp connector and the browser.** The DApp connector API, browser storage, the choice of a crypto backend and an injected WebSocket serve a JavaScript program in a browser. A Rust program has no use for them.
- **One Dust registration for each NIGHT UTXO.** The wallet SDK registers a set of NIGHT UTXOs in one transaction. midnight-rs registers one tNIGHT UTXO per transaction, the one that carries the most Dust to claim. A registration of several UTXOs puts the others in the fallible offer, and the outputs there start their Dust generation again from zero.
- **Shielded sync through the indexer.** The indexer can scan for the shielded coins of a wallet in a session that holds the viewing key. midnight-rs replays every Zswap event in the process, as the JS wallet does, and never sends the viewing key to the indexer.
- **Release by drop.** midnight-js providers release their connections with `dispose`. A midnight-rs node connection closes when the provider and every `PreparedTx` and `PendingTx` from it drop.
- **No command line tool, faucet client or test kit.** compact-js has a command line tool for contract operations. The JS test kits start a devnet stack for each test file, and request tokens from a faucet. midnight-rs is a library, and its devnet stack (`make dev-up`) is the test setup (see the [Quick start](../README.md#quick-start)).
- **Private state per contract.** midnight-js keys a private state by the contract address and a `privateStateId` that the app chooses. midnight-rs keys it by the contract address only (see [Per-contract private state](#per-contract-private-state)).

## When to use which SDK

- **midnight-js** — browser dApps, Node.js services, anywhere you want to plug a browser wallet, swap a remote prover, or fetch keys over HTTP. The provider split makes this natural.
- **midnight-rs** — Rust services and CLIs, embedded / signing-server use cases, anywhere a typed `?`-everywhere experience matters more than runtime swappability.

The two SDKs target the same chain and read the output of the same compiler line. midnight-js 6.0.0 runs the output of compactc 0.37, and midnight-rs reads the analyzed IR of a [forked Compact compiler](../README.md#compile-a-contract) at 0.37. For every midnight-rs source that both compilers accept, the fork writes the same ZKIR and contract JavaScript as upstream compactc 0.37. midnight-rs refuses a circuit that calls another contract (see [Open gaps](#open-gaps)).
