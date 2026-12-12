//! A deploy refuses an initial private state that does not read back from
//! its `serde_json` encoding.

mod common;

mod secret_counter {
    compact_bindgen::contract!(
        "../../devnet/contracts/secret-counter/compiled/compiler/analyzed-ir.sexp"
    );
}

use midnight_contract::ContractError;
use midnight_provider::MidnightProvider;

/// Holds an `f64` private state, and leaves it alone.
struct FloatState;

impl secret_counter::Witnesses for FloatState {
    type PrivateState = f64;

    fn next_secret(&self, _ps: &mut f64) -> Result<u16, secret_counter::WitnessError> {
        Ok(7)
    }
}

/// `serde_json` encodes a NaN as `null`, which does not decode as an `f64`.
/// A deploy that runs no witness records the initial state as it is, and
/// every call after it then fails to decode the state. The setter refuses
/// it, so `send` fails before the zk config check that it reaches otherwise.
#[tokio::test]
async fn a_deploy_refuses_an_initial_private_state_that_does_not_read_back() {
    let provider = MidnightProvider::new("ws://127.0.0.1:1").with_wallet(common::UnreachedWallet);
    let sent = secret_counter::Contract::deploy(&provider)
        .with_witnesses(&FloatState)
        .with_initial_private_state(f64::NAN)
        .send()
        .await;
    let Err(err) = sent else {
        panic!("a NaN initial private state deployed");
    };
    assert!(matches!(err, ContractError::Serialization(_)), "{err:?}");
}
