//! Compact names that Rust or the generated code uses for something else. A
//! generated item keeps its name, and the contract's own type of that name is
//! in `compact_types`. A map takes a key that holds an enum and a struct. The
//! contract's own `Maybe` stays apart from the one of the standard library.

compact_bindgen::contract!("../../../../tests/fixtures/compiled/names/compiler/analyzed-ir.sexp");

use compact_bindgen::midnight_contract::runtime;

struct Secret;

impl Witnesses for Secret {
    type PrivateState = ();

    fn secret(&self, _: &mut (), ps: u64) -> ::core::result::Result<u64, WitnessError> {
        Ok(ps)
    }
}

fn main() {
    let state = LedgerInitialState::default();
    let mut simulator =
        Simulator::new(state, ::std::time::UNIX_EPOCH).with_witnesses(&Secret);

    let circuits = compact_types::Circuits {
        inner: compact_types::Contract { id: 7 },
    };
    simulator.register(1, circuits.clone()).unwrap();
    simulator.add(1, 2, 3, 4).unwrap();
    simulator
        .score(Result::Lose, P { a: 1, b: 2 }, 30)
        .unwrap();

    let ledger = simulator.ledger();
    assert_eq!(ledger.contracts().unwrap().get(1).unwrap().unwrap(), circuits);
    assert_eq!(ledger.to_tal().unwrap(), 15);

    let passed: Graded<bool> = ledger.passed().unwrap();
    assert_eq!(passed, Graded { score: Maybe { is_some: false, value: 0 } });
    let _grade: Graded<u8> = ledger.grade().unwrap();
    let best: runtime::Maybe<u64> = ledger.best().unwrap();
    assert!(!best.is_some);

    let scores = ledger.scores().unwrap();
    let key = (Result::Lose, P { a: 1, b: 2 });
    assert_eq!(scores.get(key).unwrap().unwrap(), 30);
    assert!(!scores.contains_key((Result::Win, P { a: 1, b: 2 })));
}
