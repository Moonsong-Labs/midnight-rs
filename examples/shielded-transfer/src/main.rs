//! Shielded transfer example: one transfer that pays two recipients, 1 unit
//! of a shielded token back to this wallet and 1 unit to a new wallet,
//! against a local devnet. See README.md for setup.
//!
//! Why local-only: the public preprod faucet only funds *unshielded* addresses,
//! and the SDK has no `unshielded → shielded` "shield" operation. The
//! local dev preset of the midnight-node image mints several shielded test
//! tokens to the hardcoded dev seed at genesis, which is what this example
//! spends. See `docs/tokens.md` for the asset model.

use std::env;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, bail};
use midnight_core::provider::{Payment, TransactionRequest};
use midnight_core::{MidnightProvider, Network, Seed, Wallet};
use tracing_subscriber::EnvFilter;

/// Hardcoded dev seed, funded with shielded test tokens at genesis on the
/// local devnet. Do NOT use in production.
const DEV_SEED: &str = "0000000000000000000000000000000000000000000000000000000000000001";

/// The pause between two passes of the background sync. A short pause ends a
/// wait soon after the indexer serves the transaction.
const SYNC_PAUSE: Duration = Duration::from_secs(1);

/// How long the wallet waits to see the effect of a finalized transaction.
const EFFECT_TIMEOUT: Duration = Duration::from_secs(60);

fn env_or(name: &str, default: &str) -> String {
    env::var(name).unwrap_or_else(|_| default.to_string())
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::from_default_env()
                .add_directive("midnight_wallet=info".parse()?)
                .add_directive("midnight_indexer_client=info".parse()?),
        )
        .with_target(true)
        .init();

    let node_url = env_or("MIDNIGHT_NODE_URL", "ws://127.0.0.1:9944");
    let indexer_url = env_or("MIDNIGHT_INDEXER_URL", "http://127.0.0.1:8088");
    let network: Network = env_or("MIDNIGHT_NETWORK", "undeployed").parse()?;

    println!("=== Midnight Shielded Transfer ===\n");
    println!("Network:           {network}");
    println!("Node:              {node_url}");
    println!("Indexer:           {indexer_url}");
    println!();

    println!("Syncing wallet from indexer (zswap and unshielded, then dust)...");
    let provider = MidnightProvider::new(&node_url);
    let wallet = Arc::new(
        Wallet::from_seed(Seed::from_hex(DEV_SEED)?)
            .with_network(&network)
            .sync(&provider, &indexer_url)
            .await?,
    );
    let own = wallet.shielded_recipient();
    let other = Seed::generate().shielded_recipient();
    let provider = Arc::new(provider.with_wallet(Arc::clone(&wallet)));
    println!("Sync complete.");
    println!("Shielded address:  {}\n", wallet.shielded_address());

    // Pick a coin worth more than the 2 units that the transfer pays, so the
    // transfer has a change output: the default coin selection spends the
    // largest coin of the token. The local dev preset funds the dev seed with
    // several shielded test tokens.
    let balance = wallet.balance().await;
    let Some(coin) = balance.shielded.coins.iter().find(|c| c.value > 2).cloned() else {
        bail!("wallet has no shielded coin worth more than 2 units. Is this a fresh local devnet?");
    };
    println!("--- Pre-transfer shielded balance ---");
    for c in &balance.shielded.coins {
        println!("  {c}");
    }
    println!();

    println!(
        "Building one shielded transfer of token {}: 1 unit back to own address, 1 unit to a new wallet",
        coin.token_type_hex()
    );

    println!("Building + submitting...");
    let pay = |to| Payment::Shielded {
        token: coin.token_type,
        amount: 1,
        to,
    };
    let pending = provider
        .send_transaction(TransactionRequest::transfer([pay(own), pay(other)]))
        .await?;
    println!("Submitted: ext hash {:x}", pending.extrinsic_hash());
    let receipt = pending.get_receipt().await?;
    println!("Finalized: {}\n", hex::encode(receipt.block_hash));

    // The transfer spends one coin of this wallet, and pays it 1 unit plus the
    // change, so the wallet holds one more coin once a pass sees it.
    println!("Waiting for the wallet to see the outputs...");
    let sync = wallet.sync_in_background(provider.clone(), SYNC_PAUSE);
    tokio::time::timeout(
        EFFECT_TIMEOUT,
        sync.wait_until(|b| b.shielded.total_count > balance.shielded.total_count),
    )
    .await
    .map_err(|elapsed| {
        sync.last_error()
            .map_or_else(|| elapsed.into(), anyhow::Error::from)
    })
    .context("the wallet did not see the outputs")??;
    let post = wallet.balance().await;
    println!("\n--- Post-transfer shielded balance ---");
    for c in &post.shielded.coins {
        println!("  {c}");
    }
    println!(
        "\n--- Dust (paid the fee) ---\nbalance: {} SPECK, spendable UTXOs: {}",
        post.dust.balance_speck, post.dust.spendable_utxos,
    );

    println!("\n=== Done ===");
    Ok(())
}
