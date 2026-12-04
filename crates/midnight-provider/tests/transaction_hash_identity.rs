//! The transaction hash the SDK reports is the ledger's own identity for the
//! transaction.
//!
//! Substrate identifies the submitted extrinsic; the Midnight ledger
//! identifies the transaction inside it. The SDK computes the second one
//! locally, by hashing the bytes it submits, and every handle carries it. This
//! submits one transaction and checks that value against a live chain: the
//! `Midnight::TxApplied` event of its inclusion block names exactly it. The
//! provider drops before the wait, so the test also checks that a sent
//! transaction keeps the node connection that its wait reads.
//!
//! Gated on a running devnet (`MIDNIGHT_NODE_URL`, `MIDNIGHT_INDEXER_URL`).

#[expect(dead_code, reason = "this test needs no synced_provider")]
mod common;

use std::time::Duration;

use midnight_provider::{MidnightProvider, TransactionRequest};
use midnight_types::NIGHT;

#[tokio::test]
async fn the_hash_the_sdk_computes_is_the_one_the_chain_uses() {
    let Some((node_url, indexer_url)) = common::devnet_urls() else {
        return;
    };

    let provider = MidnightProvider::new(&node_url);
    let wallet = common::synced_wallet(&provider, &indexer_url, common::DEV_WALLET_SEED).await;
    let recipient = wallet.unshielded_recipient();
    let provider = provider.with_wallet(wallet);

    // A self-transfer is the cheapest transaction that reaches a block.
    let pending = provider
        .send_transaction(TransactionRequest::unshielded(NIGHT, 1, recipient))
        .await
        .expect("submit self-transfer");
    let transaction_hash = pending.transaction_hash();
    // The wait reads the chainHead follow of the node connection, which the
    // handle keeps after its provider drops.
    drop(provider);
    let receipt = tokio::time::timeout(Duration::from_secs(120), pending.get_receipt())
        .await
        .expect("a sent transaction gets its receipt after its provider drops")
        .expect("finalized and applied");

    // The chain names the same value in the event it emits for the
    // transaction, which is what an explorer or an indexer keys on.
    let events = subxt::OnlineClient::<subxt::SubstrateConfig>::from_url(&node_url)
        .await
        .expect("connect to the node")
        .at_block(receipt.block_hash)
        .await
        .expect("the inclusion block")
        .events()
        .fetch()
        .await
        .expect("the events of the inclusion block");
    let applied: Vec<[u8; 32]> = events
        .iter()
        .map(|event| event.expect("decode an event"))
        .filter(|event| event.pallet_name() == "Midnight" && event.event_name() == "TxApplied")
        .map(|event| {
            <[u8; 32]>::try_from(event.field_bytes()).expect("TxApplied holds one 32-byte hash")
        })
        .collect();
    assert!(
        applied.contains(transaction_hash.as_bytes()),
        "the chain's TxApplied must name the hash the SDK computed, got {applied:x?}"
    );
}
