//! A generic struct that the contract exports binds to one generic Rust
//! struct, so each instantiation is a type argument of it.

compact_bindgen::contract!("../../../../tests/fixtures/compiled/pairs/compiler/analyzed-ir.sexp");

use compact_bindgen::{Bytes, TransientFr};

fn main() {
    let simulator = Simulator::new(LedgerInitialState::default(), std::time::UNIX_EPOCH);
    let ledger = simulator.ledger();

    let fields: Pair<TransientFr> = ledger.fields().unwrap();
    let zero = TransientFr::from(0u64);
    assert_eq!(fields, Pair { first: zero, second: zero });

    let tags: Pair<Bytes<32>> = ledger.tags().unwrap();
    assert_eq!(tags, Pair { first: Bytes([0; 32]), second: Bytes([0; 32]) });
}
