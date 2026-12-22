//! A state read refuses a contract address that does not parse, before it
//! queries the node.
//!
//! The provider's node URL has no scheme, so the connect fails at once. A read
//! that queries the node then fails with `ContractError::Provider` instead.

mod counter {
    compact_bindgen::contract!("../../devnet/contracts/counter/compiled/compiler/analyzed-ir.sexp");
}

use midnight_contract::ContractError;
use midnight_provider::MidnightProvider;

const MALFORMED: &str = "not-an-address";

#[tokio::test]
async fn the_ledger_read_refuses_a_malformed_address_before_the_node_query() {
    let provider = MidnightProvider::new("no-scheme");
    let contract = counter::Contract::at(&provider, MALFORMED).build();

    let Err(err) = contract.ledger().await else {
        panic!("a malformed address read the ledger");
    };
    assert!(
        matches!(err, ContractError::InvalidContractAddress(_)),
        "{err:?}"
    );
}

#[tokio::test]
async fn the_authority_read_refuses_a_malformed_address_before_the_node_query() {
    let provider = MidnightProvider::new("no-scheme");
    let contract = counter::Contract::at(&provider, MALFORMED).build();

    let Err(err) = contract.maintenance_authority().await else {
        panic!("a malformed address read the maintenance authority");
    };
    assert!(
        matches!(err, ContractError::InvalidContractAddress(_)),
        "{err:?}"
    );
}
