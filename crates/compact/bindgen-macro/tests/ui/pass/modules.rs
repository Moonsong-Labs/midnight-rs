//! Two modules that declare the same names. An exported item has the name that
//! the contract exports, so each module keeps its own types, ledger fields,
//! circuits and witnesses.

compact_bindgen::contract!("../../../../tests/fixtures/compiled/modules/compiler/analyzed-ir.sexp");

use compact_bindgen::{Bytes, TransientFr};

struct Stamp;

impl Witnesses for Stamp {
    type PrivateState = ();

    fn stamp(&self, _: &mut (), by: Order_Key) -> Result<Order_Key, WitnessError> {
        Ok(by)
    }
}

fn main() {
    let mut simulator = Simulator::new(LedgerInitialState::default(), std::time::UNIX_EPOCH)
        .with_witnesses(&Stamp);
    let first = Order_Key { tag: Bytes([9; 32]), urgent: false };
    simulator.run_constructor(first.clone()).unwrap();
    assert_eq!(simulator.ledger().Order_key().unwrap(), first);

    // The contract does not export the `_seal` of a module, so each name
    // carries its state index. Each cell starts at the default of its own type.
    let ledger = simulator.ledger();
    assert_eq!(ledger._seal_6().unwrap(), Bytes([0; 32]));
    assert_eq!(ledger._seal_12().unwrap(), Vec::<u8>::new());
    assert!(!ledger._seal().unwrap());

    // `Door_Status` has no third variant.
    let by = Order_Key { tag: Bytes([7; 32]), urgent: true };
    let last = simulator.Order_move(Order_Status::Dead, by.clone()).unwrap();
    assert_eq!(last, Order_Status::Draft);
    let last = simulator.Order_move(Order_Status::Live, by.clone()).unwrap();
    assert_eq!(last, Order_Status::Dead);

    let ledger = simulator.ledger();
    assert_eq!(ledger.Order_status().unwrap(), Order_Status::Live);
    assert_eq!(ledger.Order_key().unwrap(), by);
    let seen = ledger.Order_seen().unwrap().get(by).unwrap().unwrap();
    assert_eq!(seen, Order_Status::Live);
    assert_eq!(ledger.Door_status().unwrap(), Door_Status::Open);
    assert!(ledger._initialized_11().unwrap());
    assert!(!ledger._initialized_5().unwrap());

    // The checked circuit refuses an open door, and the unchecked one does not.
    simulator.Door_open(Door_Key { id: 3 }).unwrap_err();
    simulator.Door__open(Door_Key { id: 3 }).unwrap();
    assert_eq!(simulator.ledger().Door_key().unwrap(), Door_Key { id: 3 });

    // Each module's `Pair` is generic in its own way.
    let zero = TransientFr::from(0u64);
    let fields: Door_Boxed<TransientFr> = ledger.Door_fields().unwrap();
    assert_eq!(fields, Door_Boxed { pair: Door_Pair { first: zero, second: zero } });
    let fields: Order_Pair<TransientFr, bool> = ledger.Order_fields().unwrap();
    assert_eq!(fields, Order_Pair { left: zero, right: false });
}
