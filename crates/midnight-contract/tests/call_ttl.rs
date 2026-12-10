//! A deploy and a circuit call built with a TTL shorter than the chain's
//! `global_ttl` land, and the call's intent carries the TTL it asked for.
//!
//! Gated on a running devnet (`MIDNIGHT_NODE_URL`, `MIDNIGHT_INDEXER_URL`).

mod common;

mod counter {
    compact_bindgen::contract!("../../devnet/contracts/counter/compiled/compiler/analyzed-ir.sexp");
}

use std::time::Duration;

use midnight_helpers::midnight_serialize::tagged_deserialize;
use midnight_helpers::{DefaultDB, FinalizedTransaction};
use midnight_provider::{MidnightProvider, NodeApi, TransactionRequest};

/// Long enough for a build, its proof and its inclusion, and well short of
/// the devnet's `global_ttl`.
const TTL: Duration = Duration::from_secs(15 * 60);

/// The time of the node's best block, in seconds.
async fn chain_now(provider: &impl NodeApi) -> u64 {
    let best = provider.best_block_hash().await.expect("best block");
    provider
        .get_block_timestamp(best)
        .await
        .expect("best block time")
        .as_secs()
}

#[tokio::test]
async fn a_call_with_a_short_ttl_lands() {
    let Some((node_url, indexer_url)) = common::devnet_urls() else {
        return;
    };

    let provider = MidnightProvider::new(&node_url);
    let wallet = common::synced_wallet(&provider, &indexer_url, common::DEV_WALLET_SEED).await;
    let provider = provider.with_wallet(wallet);

    let contract = counter::Contract::deploy(&provider)
        .with_initial_state(counter::LedgerInitialState::default())
        .with_zk_config(counter::ZK_CONFIG_DIR)
        .with_ttl(TTL)
        .send()
        .await
        .expect("submit the deploy")
        .into_contract()
        .await
        .expect("the chain applies a deploy with a short TTL");

    // The fill counts the TTL from the best block that it reads, which is
    // between these two.
    let before = chain_now(&provider).await;
    let call = contract
        .circuits()
        .increment()
        .with_ttl(TTL)
        .without_fee()
        .await
        .expect("build the call")
        .tx
        .into_bytes();
    let after = chain_now(&provider).await;

    let tx: FinalizedTransaction<DefaultDB> =
        tagged_deserialize(&mut &call[..]).expect("a proven call");
    let ttls: Vec<u64> = tx
        .intents()
        .map(|(_, intent)| intent.ttl.to_secs())
        .collect();
    let requested = before + TTL.as_secs()..=after + TTL.as_secs();
    assert!(
        !ttls.is_empty() && ttls.iter().all(|ttl| requested.contains(ttl)),
        "the call's intent TTLs {ttls:?} are not all in {requested:?}"
    );

    provider
        .send_transaction(TransactionRequest::sponsor(call))
        .await
        .expect("submit the call")
        .get_receipt()
        .await
        .expect("the chain applies a call with a short TTL");
}
