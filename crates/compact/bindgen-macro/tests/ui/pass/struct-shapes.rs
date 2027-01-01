//! Struct instantiations that the bindings accept. Two instantiations that
//! give the same Rust struct share it, and a caller can build the leaf of a
//! tree. A `Maybe` of a vector of enum members encodes as the interpreter
//! reads it by the Compact layout, and the typed accessor reads back one that
//! the interpreter built.

compact_bindgen::contract!("../../../../tests/fixtures/compiled/struct-shapes/compiler/analyzed-ir.sexp");

use compact_bindgen::{Bytes, TransientFr, Vector};
use compact_bindgen::midnight_contract::runtime::Maybe;

fn main() {
    let mut simulator = Simulator::new(LedgerInitialState::default(), std::time::UNIX_EPOCH);

    let colors = Maybe {
        is_some: true,
        value: Vector([Color::Red, Color::Green]),
    };
    assert_eq!(simulator.second_color(colors).unwrap(), Color::Green);

    // `Pair<Amount>` and `Pair<Uint<64>>` share one struct that takes no type
    // argument.
    let amounts: Pair = simulator.ledger().amounts().unwrap();
    assert_eq!(amounts, Pair { first: 0, second: 0 });

    // No accessor names the leaf of `notes`.
    let _leaf = Note { owner: Bytes([7; 32]), value: 1 };
    let _last: Note<TransientFr> = simulator.ledger().last().unwrap();

    simulator.paint().unwrap();
    assert_eq!(
        simulator.ledger().colors().unwrap(),
        Maybe {
            is_some: true,
            value: Vector([Color::Green, Color::Red]),
        }
    );
}
