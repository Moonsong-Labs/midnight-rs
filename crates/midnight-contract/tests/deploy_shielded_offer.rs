//! A deploy that carries a shielded offer applies on chain.
//!
//! The deploy proves with no fee, and the wallet then merges a part of its
//! own that spends the offer's coin, returns the change and pays the fee. Only
//! the node can say that it accepts a transaction of that shape.
//!
//! Gated on a running devnet (`MIDNIGHT_NODE_URL`, `MIDNIGHT_INDEXER_URL`).
//! Under `make test-e2e`, which sets `MIDNIGHT_E2E`, a missing URL panics. The
//! test submits from the dev seed, so it has a binary of its own. Two tests
//! that submit from one seed in one binary can select the same Dust.

mod common;

use std::collections::HashSet;
use std::time::Duration;

use compact_bindgen::{AlignedValue, StateValue};
use midnight_contract::{Contract, ShieldedOffer, ShieldedPayment, ShieldedTokenType};
use midnight_provider::MidnightProvider;

/// A sent deploy keeps the offer's coin and the fee Dust reserved, so no
/// later build of the wallet selects them. The chain must then apply the
/// deploy. The wallet must then get the payment, and the change when the coin
/// holds more than the payment. These are its only new coins of the token.
///
/// The offer pays 1 unit of shielded token id `[0; 32]` from one of the dev
/// wallet's coins back to the wallet's own keys. It is unrelated to the
/// contract being deployed (no effects-check interaction). The initial state
/// is bboard-shaped, and the deploy path does not interpret it. A ZK config
/// with an empty `keys/` gives the deploy no operations.
#[tokio::test]
async fn a_deploy_with_a_shielded_offer_applies() {
    let Some((node_url, indexer_url)) = common::devnet_urls() else {
        return;
    };

    let state = common::contract_state(vec![
        StateValue::from(0u64),
        StateValue::Null,
        StateValue::from(1u64),
        StateValue::from(AlignedValue::from([0u8; 32])),
    ]);
    let no_circuits = tempfile::tempdir().expect("create the ZK config directory");
    std::fs::create_dir(no_circuits.path().join("keys")).expect("create an empty keys/");

    let provider = MidnightProvider::new(&node_url);
    let wallet = common::synced_wallet(&provider, &indexer_url, common::DEV_WALLET_SEED).await;
    let recipient = wallet.shielded_recipient();
    let provider = provider.with_wallet(wallet);

    // The dev wallet holds the dev devnet's default shielded token id
    // ([0; 32]) from genesis.
    let token_type = ShieldedTokenType(midnight_types::HashOutput([0u8; 32]));
    let held = provider.wallet().spendable_shielded_coins().await;
    let coin = held
        .iter()
        .find(|coin| coin.token_type == token_type)
        .cloned()
        .expect("the dev wallet must hold a coin of the default shielded token");
    let held: HashSet<_> = held.into_iter().map(|c| c.nullifier).collect();
    let nullifier = coin.nullifier;
    let payment = ShieldedPayment {
        recipient,
        token_type,
        value: 1,
    };
    let mut expected_coins = vec![payment.value];
    if coin.value > payment.value {
        expected_coins.push(coin.value - payment.value);
    }
    expected_coins.sort_unstable();
    let offer = ShieldedOffer {
        coins: vec![coin],
        outputs: vec![payment],
    };

    let pending = Contract::deploy(&provider)
        .with_initial_state(state)
        .with_zk_config(no_circuits.path())
        .with_shielded_offer(offer)
        .send()
        .await
        .expect("submit the deploy");
    let address = pending.address().to_owned();

    let spendable = provider.wallet().spendable_shielded_coins().await;
    assert!(
        !spendable.iter().any(|c| c.nullifier == nullifier),
        "a sent deploy keeps its offer's coins reserved"
    );
    let dust = provider.wallet().balance().await.dust;
    assert!(
        dust.spendable_speck < dust.balance_speck,
        "a sent deploy keeps its fee Dust reserved"
    );

    let (receipt, _) = pending
        .get_receipt()
        .await
        .expect("the chain must apply a deploy that carries a shielded offer");
    eprintln!(
        "deploy with shielded offer: addr={address} block={}",
        hex::encode(receipt.block_hash),
    );

    // The indexer serves the offer's outputs some time after the receipt.
    let mut new_coins = Vec::new();
    for _ in 0..30 {
        provider.wallet().sync(&provider).await.expect("resync");
        new_coins = provider
            .wallet()
            .spendable_shielded_coins()
            .await
            .into_iter()
            .filter(|c| c.token_type == token_type && !held.contains(&c.nullifier))
            .map(|c| c.value)
            .collect();
        new_coins.sort_unstable();
        if new_coins == expected_coins {
            return;
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
    panic!(
        "the wallet must get the offer's payment and change {expected_coins:?} as its new coins \
         of the token, got {new_coins:?}"
    );
}
