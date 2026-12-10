//! A fee-less call whose witnesses change the private state returns the new
//! state, and writes no private-state snapshot.
//!
//! Gated on a running devnet (`MIDNIGHT_NODE_URL`, `MIDNIGHT_INDEXER_URL`).
//! Under `make test-e2e`, which sets `MIDNIGHT_E2E`, a missing URL panics.

mod common;

mod secret_counter {
    compact_bindgen::contract!(
        "../../devnet/contracts/secret-counter/compiled/compiler/analyzed-ir.sexp"
    );
}

use std::sync::Arc;

use midnight_provider::{FsPrivateStateProvider, MidnightProvider, PrivateStateProvider};

/// Each call adds one to the private state and returns the sum.
struct NextSecret;

impl secret_counter::Witnesses for NextSecret {
    type PrivateState = u64;

    fn next_secret(&self, ps: &mut u64) -> Result<u16, secret_counter::WitnessError> {
        *ps += 1;
        Ok(u16::try_from(*ps)?)
    }
}

/// The SDK does not see the verdict of a transaction that another party
/// submits. A fee-less call that writes the store leaves a snapshot that no
/// verdict settles, because the payer submits the call under another
/// extrinsic hash. A call that returns no state, or the state from before the
/// witnesses, loses the state that the witnesses computed. A `Debug` that
/// prints the state writes a value that can be secret to the logs.
#[tokio::test]
async fn a_fee_less_call_returns_the_changed_private_state_and_records_no_snapshot() {
    let Some((node_url, indexer_url)) = common::devnet_urls() else {
        return;
    };

    let provider = MidnightProvider::new(&node_url);
    let wallet = common::synced_wallet(&provider, &indexer_url, common::DEV_WALLET_SEED).await;
    let dir = tempfile::tempdir().expect("temp dir");
    let store: Arc<dyn PrivateStateProvider> = Arc::new(FsPrivateStateProvider::new(dir.path()));
    let provider = provider
        .with_wallet(&wallet)
        .with_private_state(Arc::clone(&store));

    // The wallet reads finalized state, so this deploy stays invisible to
    // any other wallet on this seed until it finalizes. The next test in the
    // suite is another process on the same seed, so the test waits for it.
    let (_, deployed) = secret_counter::Contract::deploy(&provider)
        .with_initial_state(secret_counter::LedgerInitialState::default())
        .with_zk_config(secret_counter::ZK_CONFIG_DIR)
        .send()
        .await
        .expect("submit deploy")
        .get_receipt()
        .await
        .expect("deploy finalized");
    let contract = deployed.into_contract().await.expect("deploy");

    let mut circuits = contract.circuits().with_witnesses(&NextSecret);
    let call = circuits
        .contribute()
        .without_fee()
        .await
        .expect("build the fee-less call");

    // The witness adds one to the default state, and the generated adapter
    // encodes the state with serde_json.
    assert_eq!(
        call.next_private_state.as_deref(),
        Some(&b"1"[..]),
        "the call must return the state that its witness computed"
    );
    let debug = format!("{call:?}");
    assert!(
        debug.contains("next_private_state: Some(1 bytes)"),
        "the Debug of a fee-less call must print the size of the state, not its bytes: {debug}"
    );
    assert!(
        store
            .snapshots(contract.address())
            .await
            .expect("snapshots")
            .is_empty(),
        "a fee-less call must write no snapshot"
    );
}
