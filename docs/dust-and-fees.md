# Dust and Fee Payment on Midnight

## Overview

Every Midnight transaction costs a fee denominated in DUST (atomic unit: SPECK). There is only one practical way to pay fees for normal transactions: spending real dust UTXOs. A separate bootstrap mechanism ("generationless fee availability") pays the fee of a dust registration transaction only. It works once per tNIGHT UTXO that the wallet held before its first registration, not once per wallet.

## tNIGHT, DUST, and Units

| Token  | Atomic unit | Ratio              |
|--------|-------------|--------------------|
| tNIGHT | STAR        | 1 tNIGHT = 10^6 STAR |
| DUST   | SPECK       | 1 DUST = 10^15 SPECK  |

The ledger parameters define the relationship between NIGHT holdings and DUST:

- `night_dust_ratio` (currently 5,000,000,000): max DUST capacity per NIGHT in
  SPECK/STAR. Equivalently, 5 DUST per 1 tNIGHT.
- `generation_decay_rate` (currently 8,267): generation rate in SPECK/STAR/second.
- Time to full capacity: `night_dust_ratio / generation_decay_rate` ~ 604,814
  seconds (~7 days).

Dust generation is time-based. A tNIGHT UTXO generates Dust when a registration creates it, or when it reaches an address that is already registered. No staking or external chain interaction is required.

## How Fees Work: The Two Mechanisms

### 1. Generationless Fee Availability (dust registration only)

A tNIGHT UTXO that does not generate Dust accrues "virtual dust" over time. This virtual dust exists only for the purpose of paying the fee on a **dust registration transaction**. It cannot be used for normal transfers, contract calls, or any other transaction type.

#### The formula

Computed per tNIGHT UTXO:

```
dt = current_time - utxo_creation_time
rate = utxo_value * generation_decay_rate
virtual_dust = min(dt * rate, utxo_value * night_dust_ratio)
```

The ledger sums it over the tNIGHT inputs of the registration's guaranteed offer that do not generate Dust. A registration that the SDK builds spends one such input.

#### Why it works once per UTXO

Two protocol constraints limit this mechanism:

1. **Requires a registration in the intent's `dust_actions`.** The ledger's
   `generationless_fee_availability()` function reads
   `parent_intent.dust_actions.ctime` to compute the UTXO age, and only a
   registration declares `allow_fee_payment`. Normal transactions (transfers,
   contract calls) carry no registration. They pay with Dust spends instead,
   which need actual dust UTXOs.

2. **`night_indices` filter.** A registration creates a Dust generation entry for the NIGHT output it creates, and `fresh_dust_output()` stores that output's nonce in the ledger's `night_indices` set. A NIGHT output to an address that is already registered gets the same entry with no registration. `generationless_fee_availability()` skips every input whose nonce is in `night_indices`, so a UTXO that generates Dust has no virtual dust. Each tNIGHT UTXO that reached the wallet before its address was registered funds one registration: the one that spends it. The UTXO that this registration creates, and NIGHT that arrives later, generate real Dust instead.

#### How to use it

Send `TransactionRequest::register_dust()`. The wallet puts a `DustRegistration` in the `dust_actions` of the intent that spends and re-creates the tNIGHT UTXO in its guaranteed unshielded offer (the node validates that the input exists and computes its age):

```rust
DustRegistration {
    night_key,                                      // the wallet's unshielded verifying key
    dust_address: Some(Sp::new(dust_public_key)),   // the wallet's Dust key, or a target
    allow_fee_payment,                              // computed virtual dust amount
    signature: Some(Sp::new(Signature::default())), // a placeholder until the wallet signs
}
```

The registration and the spent input hold a placeholder signature through the proof. After the proof, the wallet signs the intent once, and the signature fills both.

### 2. Spending Dust UTXOs (normal fee payment)

This is the mechanism used by all wallets (including Lace) for every normal
transaction after the initial dust registration.

After its registration, each tNIGHT UTXO "generates" a corresponding dust UTXO on-chain. These are real UTXOs tracked in two global Merkle trees (commitment tree and generation tree). The dust grows over time following the same linear formula as generationless availability, but tracked on-chain as spendable state.

Normal transactions pay fees with Dust spends. The fee loop of a funding calls
`DustWallet::speculative_spend()` on the wallet's Dust, which produces ZK
proofs with valid Merkle paths from both trees.

#### What this requires

The wallet must replay **all** `dustLedgerEvents` from genesis, sequentially.
Both Merkle trees are global (they contain entries for every wallet on the
network), and the replay enforces strict sequential insertion
(`mt_index == expected_next`). Skipping events or starting from a non-zero
index is not supported.

A replay of about 500,000 Dust events from genesis takes about 30 minutes. Later syncs resume from the last saved cursor and are fast.

Reverse-order replay (newest to oldest) is not possible because Merkle tree
construction depends on prior insertions. The trees enforce sequential insertion
via `mt_index == expected_next` checks.

#### Why a fresh wallet still replays from genesis

The dust Merkle trees are **global**, not per-wallet. A fresh wallet's dust
UTXOs are leaves in a tree that contains every wallet's UTXOs on the entire
network. To spend a dust UTXO at position #523,847, `DustLocalState::spend()`
calls `commitment_tree.path_for_leaf()` and `generating_tree.path_for_leaf()`,
which compute sibling hashes from the target leaf up to the root. That path
depends on every other leaf in the tree, including those inserted before the
wallet existed.

**This is an implementation limitation, not a protocol requirement.** The ZK
proof only needs the Merkle *path* (log2(N) sibling hashes), not the full
tree. See "Possible optimizations" below for approaches that could eliminate
the genesis replay.

#### Operational impact

Developers building on Midnight hit this in practice. Common issues reported
on the forum and in community channels:

- ~15 minute cold starts for dust sync on preprod (longer as the chain grows).
- `InsufficientFunds` errors when Merkle roots go stale. The dust root history
  has a pruning window of ~1 hour. If the wallet sits idle between sync and
  submit, roots get pruned and spend proofs become invalid, even though
  `dust.balance(now)` still reports a large value.
- The recommended workaround is a long-running daemon that keeps dust state
  warm with continuous polling (~3s intervals), resyncing a delta before
  each transaction submission.

#### Possible optimizations

The indexer serves a route that avoids the full replay, and the JS wallet SDK uses it in an opt-in sync. The `dustGenerations` subscription gives the generations of one Dust address at a block, with collapsed Merkle tree updates for the leaves of other wallets. The `dustNullifierTransactions` subscription finds the transactions that spend the wallet's Dust, by nullifier prefix. The `dustCommitmentMerkleTreeUpdate` query gives a range of the commitment tree as one collapsed update. The indexer marks `dustGenerations` and `dustCommitmentMerkleTreeUpdate` as `@beta`. midnight-rs does not use this route: its Dust sync replays every `dustLedgerEvents` event.

The approaches below are other ways to remove the genesis replay.

1. **Indexer-provided Merkle paths on demand**: the indexer could serve
   current paths for specific UTXOs (similar to Bitcoin SPV). The wallet
   would need ~2.2 KB per UTXO instead of the full tree. The indexer
   already computes and stores Merkle paths internally
   (`DustGenerationDtimeUpdate` events contain `merkle_path: Vec<DustMerklePathEntry>`
   in the domain model and in the database JSON column), but the GraphQL
   API layer strips these fields before serving them to clients.

2. **Re-expose stripped fields**: the simplest change. The indexer's
   `DustGenerationDtimeUpdate` and `DustInitialUtxo` GraphQL types could
   include the `generation_info`, `generation_index`, and `merkle_path`
   fields that are already stored. This is a ~150-line change in the API
   layer with no backend or schema changes. However, paths from historical
   events become stale as the tree grows, so this alone doesn't eliminate
   the need to process all events. It does eliminate the need to maintain
   the full tree in memory.

3. **Tree snapshots**: both trees implement `Serialize`/`Deserialize`. A
   trusted snapshot at a recent block would let fresh wallets start from
   there instead of genesis. Adds a large payload (~1-100 MB depending
   on tree fullness).

4. **Node-side proof generation**: the node already has the full trees. It
   could generate dust spend proofs server-side, eliminating client-side
   tree maintenance entirely.

#### Why this hasn't been done (probable reason)

No official rationale has been stated. The dust spec
(`midnight-ledger/spec/dust.md`) describes a privacy technique for wallet
recovery: wallets should query commitments using bit-prefixes ("stochastic
filtering") rather than exact lookups, so the indexer cannot learn which
specific UTXOs a wallet owns. Serving exact Merkle paths for specific UTXOs
on demand would reveal which UTXOs the wallet intends to spend, undermining
this privacy property. This is consistent with the overall architecture
where clients build proofs locally and the indexer only serves opaque event
streams.

## Wallet Lifecycle

```
1. Fund wallet with tNIGHT
   |
2. Unshielded sync (~seconds) -- discovers tNIGHT UTXOs
   |
3. Dust registration transactions (use generationless fee availability)
   |  -- the ONLY transaction type that can use virtual dust for fees
   |  -- one per tNIGHT UTXO that the wallet holds, which it spends and re-creates
   |  -- links NIGHT address to DUST address
   |  -- creates the initial dust UTXO of the NIGHT output it re-creates
   |
4. Full dust sync (~30 min from genesis) -- replays dustLedgerEvents
   |  -- builds commitment tree + generation tree (global Merkle trees)
   |  -- required before any further transactions
   |
5. Normal transactions (transfers, contract calls, etc.)
      -- all pay fees by spending real dust UTXOs
```

## Dust Registration

Dust registration links a NIGHT address to a DUST address. It serves two
purposes in a single transaction:

1. **Address delegation**: tells the network which dust public key receives dust
   for this NIGHT address.
2. **Fee payment**: the `allow_fee_payment` field lets the transaction consume
   virtual dust (generationless availability) to pay its own fees.

After registration, the on-chain `apply_registration` function:

- Records the address delegation.
- Computes `dust_in` from generationless availability of the NIGHT inputs.
- Pays `fee_paid = min(fees_remaining, min(allow_fee_payment, dust_in))`.
- Creates dust UTXOs for each NIGHT output with `initial_value` proportional
  to the remaining virtual dust (`dust_in - fee_paid`).
- Stores NIGHT UTXO nonces in `night_indices` (preventing future generationless
  availability for these UTXOs).

The dust public key of a registration can belong to another wallet. `TransactionRequest::register_dust_to(key)` names it, and `parse_dust_address` reads the key from a `mn_dust_*` address (see [`wallet.md`](wallet.md#registration-to-another-dust-address)). The ledger keeps one delegation per NIGHT address, and each registration replaces it. Every NIGHT output that the address gets later generates dust for the key that the last registration named. A UTXO that already generates dust keeps the key of its generation entry until it is spent. The fee still comes from the generationless availability of the NIGHT input, so the dust public key changes nothing in the fee.

## Dust After the Fork to Ledger 9

The hard fork from ledger 8 to ledger 9 resets the chain's whole Dust state: every Dust UTXO, every address delegation and every entry in `night_indices`. The node's migration restores Dust generation for cNIGHT only.

So after the fork, no NIGHT that existed before it generates Dust, and a wallet has no Dust to pay a fee with. The wallet must register again:

- One registration covers one NIGHT UTXO. It spends the UTXO and creates it again, now generating. `DustBalance::unregistered_night_utxos` counts the UTXOs left to register.
- A registration pays its own fee from the generationless availability of the NIGHT it spends. The fork emptied `night_indices`, so every UTXO from before the fork has that availability again.
- NIGHT that arrives after the first registration generates Dust with no further call, because the address delegation exists again.
- A wallet that sent its Dust to another Dust address sends `register_dust_to` again, because the fork removed that delegation too.

A wallet that syncs after the fork reads the reset registration flags of its UTXOs from the indexer. The Dust replay skips the ledger 8 Dust events, because the fork emptied the Dust state that they built.

Dust accrues over time, so wait until the balance covers a fee before the first fee-paying transaction. A wallet with one registered UTXO has one Dust UTXO. Its first fee-paying transaction reserves that UTXO, and the next build fails with `WalletError::InsufficientDust` until a resync sees the Dust spend.

Before a second fee-paying build, register every NIGHT UTXO, or wait until the wallet sees the first Dust spend. [`wallet.md`](wallet.md#dust-registration) shows the registration loop. To wait, call `BackgroundSync::wait_until` on the background sync of the wallet, with `|b| b.dust.spendable_speck == b.dust.balance_speck`. That condition is true when no build reserves Dust. [`wallet.md`](wallet.md#background-sync) shows the wait.

## Dust Shortfalls

A build whose funding wallets cannot pay its fee fails with [`WalletError::InsufficientDust`](../crates/midnight-types/src/error.rs). Its `required` field is the Dust that the build asks for, and `available` is the Dust that the funding wallets can give, both in SPECK. `MidnightWallet::fund_transaction` resyncs the wallet first, so a build after a wait reads the new state.

Read the wallet's `DustBalance` (`wallet.balance().await.dust`) to find the next step:

- When `spendable_speck` is less than `balance_speck`, a pending build reserves Dust. Wait for its transaction to finalize. Then wait until `spendable_speck` equals `balance_speck`, with `BackgroundSync::wait_until` (see [Background sync](wallet.md#background-sync)). Then build again.
  - A build that never reaches the chain keeps its Dust reserved until a release hands it back, or until its TTL ends. The reservation travels with the transaction: the `TxEnvelope` of a fill, then the `PreparedTx`, then the `PendingTx`. A drop of the `TxEnvelope` or the `PreparedTx` releases it. `send_transaction`, and a maintenance update, send with `MidnightProvider::send_tx_envelope`, which releases when the node never gets the transaction or rejects it as `Invalid`. A contract call and a deploy prepare with `MidnightProvider::prepare`, so an error before the submit, or an `Invalid` at the wait, releases their Dust. The bytes of `TxEnvelope::into_bytes` keep their Dust reserved, so it waits for the TTL when they never land (see [Pending reservations](wallet.md#pending-reservations)).
- When `unregistered_night_utxos` is above 0 and `night_generates_dust` is false, no tNIGHT generates Dust. Register one tNIGHT UTXO with `TransactionRequest::register_dust` (see [Dust Registration](#dust-registration)). A registration has no funding wallets, so its shortfall reads an `available` of 0. It pays only from the generationless Dust of the tNIGHT it spends, and that Dust grows with the age of the UTXO. So when the registration itself falls short, wait, then register again.
- When the wallet holds no tNIGHT, no Dust accrues. The wallet must receive tNIGHT first.
- Otherwise, Dust accrues with time, so build again later.

## Wallet Sync Phases

The wallet sync has three independent phases:

1. **Unshielded sync** (~seconds): discovers tNIGHT UTXOs via the `unshieldedTransactions` subscription. Required for balance display and all transaction types.

2. **Zswap sync** (~seconds): replays `zswapLedgerEvents` for shielded coin tracking (Merkle tree). Required for shielded balance and shielded transfers.

3. **Dust sync** (~30 min from genesis): replays `dustLedgerEvents` for dust UTXO tracking (two global Merkle trees). Required for every transaction other than a dust registration.

The sync step of the `WalletBuilder` runs the three phases against the indexer at `indexer_url`: `.sync(&provider, indexer_url)`, or `.sync_with_progress(&provider, indexer_url)` for progress events. It replays the unshielded and zswap streams at the same time, then the Dust stream. A resync replays all three at the same time.

A brand-new wallet can submit its dust registrations, one per tNIGHT UTXO that it holds, without a dust sync. Every other transaction needs the dust sync.

## What Lace / the Midnight Toolkit Does

The official Midnight toolkit (used by Lace wallet) follows this exact pattern:

- `register_dust_address.rs`: uses `add_dust_registration()` with generationless fees for each registration.
- `contract_call.rs`, `single_tx.rs`, and all other transaction builders: use
  `set_funding_seeds()`, which requires real dust UTXOs with valid Merkle proofs.

There is no general-purpose "virtual dust" payment path in the toolkit. Every
normal transaction requires a fully synced `DustWallet` with up-to-date Merkle
trees.
