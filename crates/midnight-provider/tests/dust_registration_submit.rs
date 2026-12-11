//! A dust registration the node accepts, and the typed shortfalls a fresh
//! wallet meets before it registers.
//!
//! A registration can build cleanly and still be refused, so this test
//! submits and waits for the verdict. That is the only way the size and
//! dismissal-cost rule shows up: a registration spending two unshielded
//! inputs builds cleanly and is refused with
//! `FeeCalculation(OutsideTimeToDismiss)`, custom error 231.
//!
//! Needs a devnet, and a genesis wallet with tNIGHT and dust to fund the
//! fresh address this drives.

mod common;

use midnight_provider::{Payment, ProviderError, TransactionRequest};
use midnight_types::NIGHT;
use midnight_wallet::{HashOutput, Seed, ShieldedTokenType, UnshieldedTokenType, WalletError};

/// Enough tNIGHT that the coin carries real generationless dust.
const SEND: u128 = 5_000_000_000_000;

/// The hex of a seed no earlier run has used, because a registration is
/// permanent and the devnet keeps its chain between runs.
fn unused_seed() -> String {
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    format!("{nonce:064x}")
}

/// A fresh wallet with three unregistered tNIGHT UTXOs and no Dust gets a
/// typed shortfall for each build it cannot fund, and then registers one UTXO.
///
/// A wallet with several unregistered UTXOs is the case that fails when a
/// registration spends every one of them: it builds, and the node refuses it.
/// The shortfall steps stay in this fn, because a second fn would fund from the
/// same funder seed and race it.
#[tokio::test]
async fn a_fresh_wallet_reports_its_shortfalls_and_registers_one_of_three_utxos() {
    let Some((node_url, indexer_url)) = common::devnet_urls() else {
        return;
    };

    let seed = unused_seed();
    let keys = Seed::from_hex(&seed).expect("hex seed");
    let recipient = keys.unshielded_recipient();
    let shielded_recipient = keys.shielded_recipient();

    let funder = common::synced_provider(&node_url, &indexer_url, common::DEV_WALLET_SEED).await;

    for _ in 0..3 {
        funder
            .send_transaction(TransactionRequest::transfer([Payment::Unshielded {
                token: NIGHT,
                amount: SEND,
                to: recipient,
            }]))
            .await
            .expect("fund the fresh address")
            .get_receipt()
            .await
            .expect("funding finalized");
    }

    let fresh = common::synced_provider(&node_url, &indexer_url, &seed).await;

    // Finalized on chain is not yet visible through the indexer, which the
    // fresh wallet syncs from. Poll rather than assume, as below.
    let mut dust = fresh.wallet().balance().await.dust;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while dust.unregistered_night_utxos < 3 && std::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        fresh.wallet().sync(&fresh).await.expect("resync");
        dust = fresh.wallet().balance().await.dust;
    }
    assert_eq!(
        dust.unregistered_night_utxos, 3,
        "the fresh address must hold the three tNIGHT UTXOs this test funded"
    );
    assert!(
        !dust.night_generates_dust,
        "an address that has never registered must not report itself registered"
    );
    assert_eq!(
        dust.balance_speck, 0,
        "a freshly funded address holds no dust, so the registration has to \
         self-fund from generationless availability"
    );

    // Each shortfall fails before the build reserves anything, so the
    // registration below still sees all three UTXOs.
    let result = fresh
        .fill(TransactionRequest::transfer([Payment::Unshielded {
            token: NIGHT,
            amount: 4 * SEND,
            to: recipient,
        }]))
        .await;
    let Err(ProviderError::Wallet(WalletError::InsufficientUnshielded {
        token_type,
        required,
        available,
    })) = result
    else {
        panic!("expected InsufficientUnshielded, got {result:?}");
    };
    assert_eq!(token_type, NIGHT);
    assert_eq!(required, 4 * SEND);
    assert_eq!(
        available,
        3 * SEND,
        "the wallet can spend the three tNIGHT UTXOs it holds"
    );

    let unheld = UnshieldedTokenType(HashOutput([1; 32]));
    let result = fresh
        .fill(TransactionRequest::transfer([Payment::Unshielded {
            token: unheld,
            amount: 1,
            to: recipient,
        }]))
        .await;
    let Err(ProviderError::Wallet(WalletError::InsufficientUnshielded {
        token_type,
        required,
        available,
    })) = result
    else {
        panic!("expected InsufficientUnshielded, got {result:?}");
    };
    assert_eq!(token_type, unheld);
    assert_eq!(required, 1);
    assert_eq!(
        available, 0,
        "the tNIGHT UTXOs the wallet holds are not of this token"
    );

    let result = fresh
        .fill(TransactionRequest::transfer([Payment::Shielded {
            token: ShieldedTokenType(HashOutput([0; 32])),
            amount: 1,
            to: shielded_recipient,
        }]))
        .await;
    let Err(ProviderError::Wallet(WalletError::InsufficientShielded {
        required,
        available,
        ..
    })) = result
    else {
        panic!("expected InsufficientShielded, got {result:?}");
    };
    assert_eq!(required, 1);
    assert_eq!(available, 0, "a fresh wallet holds no shielded coins");

    let result = fresh
        .fill(TransactionRequest::transfer([Payment::Unshielded {
            token: NIGHT,
            amount: 1,
            to: recipient,
        }]))
        .await;
    let Err(ProviderError::Wallet(WalletError::InsufficientDust {
        required,
        available,
    })) = result
    else {
        panic!("expected InsufficientDust, got {result:?}");
    };
    assert!(required > 0, "a priced fee needs Dust");
    assert_eq!(available, 0, "an unregistered wallet holds no Dust");

    fresh
        .send_transaction(TransactionRequest::register_dust())
        .await
        .expect("build and submit the registration")
        .get_receipt()
        .await
        .expect("the node must accept a registration that spends one tNIGHT input");

    // Finalized on chain is not yet visible through the indexer, and the
    // wallet only learns UTXO state by replaying what the indexer serves. Poll
    // rather than assume, so a slow indexer reads as slow and not as broken.
    let mut after = fresh.wallet().balance().await.dust;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while !(after.night_generates_dust && after.spendable_utxos > 0)
        && std::time::Instant::now() < deadline
    {
        tokio::time::sleep(std::time::Duration::from_secs(5)).await;
        fresh.wallet().sync(&fresh).await.expect("resync");
        after = fresh.wallet().balance().await.dust;
    }

    assert!(
        after.night_generates_dust,
        "the address must generate dust once the registration is on chain"
    );
    // The indexer marks the UTXO registered whatever Dust key the registration
    // names. The wallet's Dust state keeps only outputs owned by its own key.
    assert!(
        after.spendable_utxos > 0,
        "the registration must name the Dust key the wallet tracks"
    );
    assert_eq!(
        after.unregistered_night_utxos, 2,
        "a registration covers the UTXO it spends, not the ones already held"
    );
}
