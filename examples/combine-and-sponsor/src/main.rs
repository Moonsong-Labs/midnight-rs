//! Combine-and-sponsor example — one party acts, another pays.
//!
//! B wants to do three things atomically: a shielded transfer, a call on a
//! counter, and a call on a secret counter whose witness changes B's private
//! state. But B holds **no Dust**, so it cannot pay fees. A (funded at
//! genesis) sponsors: it combines B's three proven, fee-less transactions into
//! one and pays all the fees. B never needs Dust of its own.
//!
//! Roles:
//! - A (seed 1, genesis-funded with NIGHT + Dust): deploys a counter and a
//!   secret counter, and is the fee payer. It seeds B with a shielded coin to
//!   spend.
//! - B (seed 2, no Dust): fills two fee-less contract calls and a fee-less
//!   shielded transfer, and hands all three to A. After A's transaction
//!   applies, B records the private state of its secret-counter call.
//!
//! The pieces this demonstrates:
//! - A fee-less contract call (`.without_fee()` on the call builder) and a
//!   fee-less transfer (`TransactionRequest::without_fee`). The transfer
//!   gives a `TxEnvelope`. The call gives a `FeeLessCall`, which holds the
//!   `TxEnvelope` (`tx`) and the private state after the call's witnesses
//!   (`next_private_state`). The bytes of each envelope (`into_bytes`) go to
//!   the payer.
//! - `merge_transactions(&[..])` (↔ midnight-js `Transaction.merge`):
//!   combine proven transactions into one that lands atomically. Each call
//!   puts its intent at a segment of its own, so two calls merge.
//! - `TransactionRequest::sponsor(bytes)` (↔ midnight-js
//!   `walletProvider.balanceTx`): pay another party's Dust fees.
//!   `send_transaction` sends the result, and hands the fee Dust back when
//!   the node never gets the transaction or rejects it.
//! - The record of a fee-less call's private state (↔ midnight-js
//!   `nextPrivateState` of `createUnprovenCallTx`). The SDK records nothing,
//!   because only A sees the verdict of the transaction. After A's receipt,
//!   B appends the state to its store, keyed by A's extrinsic hash, and
//!   confirms it. B's next call starts from that state.
//!
//! Nobody but the genesis-funded A needs Dust, so this runs on a fresh devnet
//! (a freshly funded wallet accrues Dust only over ~a week, so B could not
//! self-fund here anyway — which is exactly what sponsoring is for).
//!
//! ```bash
//! make dev-up   # from the repo root: starts the devnet and waits for a block
//! make run-combine-and-sponsor   # from the repo root
//! make dev-down   # from the repo root
//! ```

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, bail};
use midnight_core::provider::{
    FsPrivateStateProvider, Payment, PrivateStateProvider, TransactionRequest, merge_transactions,
};
use midnight_core::{MidnightProvider, Seed, Wallet};

mod counter {
    // Shared contract artifacts (see devnet/contracts/counter).
    midnight_core::contract!("../../devnet/contracts/counter/compiled/compiler/analyzed-ir.sexp");
}

mod secret_counter {
    // Shared contract artifacts (see devnet/contracts/secret-counter).
    midnight_core::contract!(
        "../../devnet/contracts/secret-counter/compiled/compiler/analyzed-ir.sexp"
    );
}

/// B's witness for the secret counter. Each call adds one to B's private
/// state and discloses the sum.
struct NextSecret;

impl secret_counter::Witnesses for NextSecret {
    type PrivateState = u64;

    fn next_secret(&self, ps: &mut u64) -> Result<u16, secret_counter::WitnessError> {
        *ps += 1;
        Ok(u16::try_from(*ps)?)
    }
}

fn env_or(name: &str, default: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| default.to_string())
}

/// Genesis-funded dev wallet (NIGHT + Dust + shielded test tokens).
const SEED_A: &str = "0000000000000000000000000000000000000000000000000000000000000001";
/// Second wallet. It holds no Dust, so it fills only fee-less transactions.
const SEED_B: &str = "0000000000000000000000000000000000000000000000000000000000000002";

/// Shielded units A seeds B with, so B has a coin to transfer.
const SHIELDED_TO_B: u128 = 3;

/// The pause between two passes of B's background sync. A short pause ends
/// the wait soon after the indexer serves the transaction.
const SYNC_PAUSE: Duration = Duration::from_secs(1);

/// How long a wallet waits to see the effect of a finalized transaction.
const EFFECT_TIMEOUT: Duration = Duration::from_secs(60);

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    println!("=== Midnight Combine-and-Sponsor Example (B acts, A pays) ===\n");

    let node_url = env_or("MIDNIGHT_NODE_URL", "ws://127.0.0.1:9944");
    let indexer_url = env_or("MIDNIGHT_INDEXER_URL", "http://127.0.0.1:8088");

    println!("0. Syncing both wallets...");
    let provider_a = MidnightProvider::new(&node_url);
    let wallet_a = Wallet::from_seed(Seed::from_hex(SEED_A)?)
        .sync(&provider_a, &indexer_url)
        .await?;
    let recipient_a = wallet_a.shielded_recipient();
    let provider_a = provider_a.with_wallet(&wallet_a);
    let provider_b = MidnightProvider::new(&node_url);
    let wallet = Wallet::from_seed(Seed::from_hex(SEED_B)?)
        .sync(&provider_b, &indexer_url)
        .await?;
    let recipient_b = wallet.shielded_recipient();
    // B's private-state store. A temp dir keeps the example repeatable.
    let store_dir = std::env::temp_dir().join("midnight-combine-and-sponsor-example");
    let _ = std::fs::remove_dir_all(&store_dir);
    let store_b: Arc<dyn PrivateStateProvider> = Arc::new(FsPrivateStateProvider::for_wallet(
        &store_dir,
        wallet.unshielded_address(),
    ));
    let wallet_b = Arc::new(wallet);
    let provider_b = Arc::new(
        provider_b
            .with_wallet(Arc::clone(&wallet_b))
            .with_private_state(Arc::clone(&store_b)),
    );
    println!("   A and B synced.\n");

    // --- A deploys the two contracts (A is genesis-funded with Dust) ---
    println!("1. A deploys a counter and a secret counter...");
    // Each contract's count is read before B's call lands, so the final
    // checks prove that each sponsored call applied (the count moved by
    // exactly one), not just that some transaction finalized.
    let counter = counter::Contract::deploy(&provider_a)
        .with_zk_config(counter::ZK_CONFIG_DIR)
        .send()
        .await?
        .into_contract()
        .await?;
    let initial_round = counter.ledger().await?.round()?;
    println!("   counter {} (round {initial_round})", counter.address());
    let secret = secret_counter::Contract::deploy(&provider_a)
        .with_zk_config(secret_counter::ZK_CONFIG_DIR)
        .send()
        .await?
        .into_contract()
        .await?;
    let initial_total = secret.ledger().await?.total()?;
    println!(
        "   secret counter {} (total {initial_total})\n",
        secret.address()
    );

    // --- A seeds B with a shielded coin (B needs no Dust, only something to
    //     spend) ---
    let coin = wallet_a
        .balance()
        .await
        .shielded
        .coins
        .first()
        .cloned()
        .context("wallet A has no shielded coins. Is this a fresh local devnet?")?;
    println!("2. A sends B a shielded coin...");
    // B can hold this token from an earlier run, so B waits for its total to
    // grow, not for any coin of the token.
    let b_before = wallet_b.balance().await.shielded_value(coin.token_type);
    provider_a
        .send_transaction(TransactionRequest::transfer([Payment::Shielded {
            token: coin.token_type,
            amount: SHIELDED_TO_B,
            to: recipient_b,
        }]))
        .await?
        .get_receipt()
        .await?;
    let sync_b = wallet_b.sync_in_background(provider_b.clone(), SYNC_PAUSE);
    tokio::time::timeout(
        EFFECT_TIMEOUT,
        sync_b.wait_until(|b| b.shielded_value(coin.token_type) >= b_before + SHIELDED_TO_B),
    )
    .await
    .map_err(|elapsed| {
        sync_b
            .last_error()
            .map_or_else(|| elapsed.into(), anyhow::Error::from)
    })
    .context("B did not see the coin from A")??;
    println!("   B holds a coin (and no Dust).\n");

    // --- B fills its three fee-less transactions (it pays nothing) ---
    println!("3. B fills a fee-less call on each contract...");
    // B's inputs stay reserved until a sync sees them spent or their TTL ends.
    let counter_b = counter::Contract::at(&provider_b, counter.address())
        .with_zk_config(counter::ZK_CONFIG_DIR)
        .build();
    let increment_tx = counter_b
        .circuits()
        .increment()
        .without_fee()
        .await?
        .tx
        .into_bytes();
    println!(
        "   proven, fee-less increment: {} bytes",
        increment_tx.len()
    );

    let secret_b = secret_counter::Contract::at(&provider_b, secret.address())
        .with_zk_config(secret_counter::ZK_CONFIG_DIR)
        .build();
    let mut circuits = secret_b.circuits().with_witnesses(&NextSecret);
    let contribute = circuits.contribute().without_fee().await?;
    // The SDK records nothing for a fee-less call. B keeps the state until
    // A's transaction applies.
    let next_state = contribute
        .next_private_state
        .context("the witness of contribute() must change B's private state")?;
    let contribute_tx = contribute.tx.into_bytes();
    println!(
        "   proven, fee-less contribute: {} bytes",
        contribute_tx.len()
    );
    let mut parts = vec![increment_tx, contribute_tx];

    println!("   B fills a fee-less shielded transfer to A...");
    let transfer_tx = provider_b
        .fill(
            TransactionRequest::transfer([Payment::Shielded {
                token: coin.token_type,
                amount: 1,
                to: recipient_a,
            }])
            .without_fee(),
        )
        .await?
        .into_bytes();
    println!(
        "   proven, fee-less transfer: {} bytes\n",
        transfer_tx.len()
    );
    parts.push(transfer_tx);

    // --- A combines B's transactions and pays all the fees ---
    println!("4. A merges B's three transactions and sponsors the fees...");
    let merged = merge_transactions(&parts)?;
    let pending = provider_a
        .send_transaction(TransactionRequest::sponsor(merged))
        .await?;
    println!("   ext hash:  {:x}", pending.extrinsic_hash());
    let receipt = pending.get_receipt().await?;
    println!("   finalized in {}\n", hex::encode(receipt.block_hash));

    // The whole point of the flow: each of B's fee-less calls, carried by A's
    // sponsored transaction, must have applied exactly once.
    let round = counter.ledger().await?.round()?;
    if round != initial_round + 1 {
        bail!(
            "counter {} did not advance by one: expected {}, got {round}",
            counter.address(),
            initial_round + 1
        );
    }
    println!("   counter round = {round} (was {initial_round})");
    let total = secret.ledger().await?.total()?;
    if total != initial_total + 1 {
        bail!(
            "secret counter {} did not advance by one: expected {}, got {total}",
            secret.address(),
            initial_total + 1
        );
    }
    println!("   secret counter total = {total} (was {initial_total})\n");

    // --- B records the private state of its call, after A's receipt ---
    println!("5. B records the private state of its secret-counter call...");
    let address = secret_b.address();
    let parent = store_b.head_extrinsic(address).await?;
    store_b
        .append_pending(
            address,
            receipt.extrinsic_hash.0,
            parent,
            next_state.as_bytes(),
        )
        .await?;
    store_b
        .confirm(
            address,
            receipt.extrinsic_hash.0,
            None,
            receipt.block_hash.0,
        )
        .await?;
    // B's next call reads the recorded state, so its witness discloses 2.
    let next = circuits.contribute().simulate().await?.value;
    if next != 2 {
        bail!("B's next contribute() discloses {next}, expected 2 from the recorded state");
    }
    println!("   B's next contribute() discloses {next}: it starts from the recorded state");
    println!("\n=== Done ===");
    Ok(())
}
