compact_bindgen::contract!(
    Gateway,
    "../fixtures/compiled/gateway/compiler/analyzed-ir.sexp"
);
compact_bindgen::contract!(
    Counter,
    "../../crates/midnight-contract/tests/fixtures/counter/compiler/analyzed-ir.sexp"
);
compact_bindgen::contract!(
    Election,
    "../../crates/midnight-contract/tests/fixtures/election/compiler/analyzed-ir.sexp"
);
compact_bindgen::contract!(
    Tiny,
    "../../crates/midnight-contract/tests/fixtures/tiny/compiler/analyzed-ir.sexp"
);
compact_bindgen::contract!(
    ManyFields,
    "../fixtures/compiled/many-fields/compiler/analyzed-ir.sexp"
);
// A Zerocash witness returns a `MerkleTreePath` whose leaf is a struct of the
// contract.
compact_bindgen::contract!(
    Zerocash,
    "../fixtures/compiled/zerocash/compiler/analyzed-ir.sexp"
);
// A fixture with witnesses, so it exercises the witness trait and the
// private-state plumbing at compile time.
compact_bindgen::contract!(
    Bboard,
    "../../crates/midnight-contract/tests/fixtures/bboard/compiler/analyzed-ir.sexp"
);
// Constructor shapes of the generated deploy: one that takes an argument and
// calls no witness, and one that the interpreter cannot run.
compact_bindgen::contract!(
    PlainConstructor,
    "../fixtures/compiled/plain-constructor/compiler/analyzed-ir.sexp"
);
compact_bindgen::contract!(
    CoinVault,
    "../fixtures/compiled/coin-vault/compiler/analyzed-ir.sexp"
);
compact_bindgen::contract!(
    Containers,
    "../conformance/fixtures/containers/compiler/analyzed-ir.sexp"
);
compact_bindgen::contract!(
    Defaults,
    "../conformance/fixtures/defaults/compiler/analyzed-ir.sexp"
);
compact_bindgen::contract!(
    Indexing,
    "../conformance/fixtures/indexing/compiler/analyzed-ir.sexp"
);
compact_bindgen::contract!(
    Structs,
    "../conformance/fixtures/structs/compiler/analyzed-ir.sexp"
);
compact_bindgen::contract!(
    Trees,
    "../conformance/fixtures/trees/compiler/analyzed-ir.sexp"
);
compact_bindgen::contract!(
    Paths,
    "../conformance/fixtures/paths/compiler/analyzed-ir.sexp"
);
compact_bindgen::contract!(
    Generics,
    "../conformance/fixtures/generics/compiler/analyzed-ir.sexp"
);
compact_bindgen::contract!(
    Kernel,
    "../conformance/fixtures/kernel/compiler/analyzed-ir.sexp"
);
compact_bindgen::contract!(
    Loops,
    "../conformance/fixtures/loops/compiler/analyzed-ir.sexp"
);
compact_bindgen::contract!(
    Nested,
    "../conformance/fixtures/nested/compiler/analyzed-ir.sexp"
);
compact_bindgen::contract!(
    Inner,
    "../conformance/fixtures/inner/compiler/analyzed-ir.sexp"
);
compact_bindgen::contract!(
    NumberedSets,
    "../conformance/fixtures/numbered_sets/compiler/analyzed-ir.sexp"
);
compact_bindgen::contract!(Ops, "../conformance/fixtures/ops/compiler/analyzed-ir.sexp");
compact_bindgen::contract!(
    Peers,
    "../conformance/fixtures/peers/compiler/analyzed-ir.sexp"
);
compact_bindgen::contract!(
    WideUint,
    "../conformance/fixtures/wide_uint/compiler/analyzed-ir.sexp"
);
compact_bindgen::contract!(
    Scopes,
    "../conformance/fixtures/scopes/compiler/analyzed-ir.sexp"
);
compact_bindgen::contract!(
    Shadowing,
    "../conformance/fixtures/shadowing/compiler/analyzed-ir.sexp"
);
compact_bindgen::contract!(
    Slices,
    "../conformance/fixtures/slices/compiler/analyzed-ir.sexp"
);
compact_bindgen::contract!(
    Vectors,
    "../conformance/fixtures/vectors/compiler/analyzed-ir.sexp"
);
compact_bindgen::contract!(
    SecretCounter,
    "../../devnet/contracts/secret-counter/compiled/compiler/analyzed-ir.sexp"
);
compact_bindgen::contract!(
    CallContext,
    "../../devnet/contracts/call-context/compiled/compiler/analyzed-ir.sexp"
);

#[cfg(test)]
mod synthetic_tests {
    use compact_bindgen::{
        AlignedValue, ContractMaintenanceAuthority, ContractState, InMemoryDB, MerkleTree,
        StateValue, StorageHashMap, TransientFr,
    };

    /// Helper: build a `ContractState` from a root `StateValue`.
    fn make_state(root: StateValue<InMemoryDB>) -> ContractState<InMemoryDB> {
        ContractState::new(
            root,
            StorageHashMap::new(),
            ContractMaintenanceAuthority::default(),
        )
    }

    /// Build a compound `StateValue::Array` for a merkle-tree field.
    ///
    /// Layout: `[BoundedMerkleTree(blank), Cell(first_free), Map(empty)]`
    fn merkle_tree_state(depth: u8, first_free: u64) -> StateValue<InMemoryDB> {
        StateValue::Array(
            vec![
                StateValue::BoundedMerkleTree(MerkleTree::blank(depth)),
                StateValue::from(first_free),
                StateValue::Map(StorageHashMap::new()),
            ]
            .into(),
        )
    }

    // ---------------------------------------------------------------
    // Election contract: 9 fields
    //   0: authority  (cell, Bytes<32>)
    //   1: state      (cell, Enum PublicState)
    //   2: topic      (cell, Struct Maybe{is_some: bool, value: Opaque})
    //   3: tally_yes  (counter, Uint<64>)
    //   4: tally_no   (counter, Uint<64>)
    //   5: committed_votes (merkle-tree)
    //   6: eligible_voters (merkle-tree)
    //   7: committed  (set, Bytes<32>)
    //   8: revealed   (set, Bytes<32>)
    // ---------------------------------------------------------------
    /// Build a 9-element election state array.
    fn election_state(state_variant: u8) -> StateValue<InMemoryDB> {
        StateValue::Array(
            vec![
                // 0: authority (cell, Bytes<32>)
                StateValue::from(AlignedValue::from([0u8; 32])),
                // 1: state (cell, Enum PublicState as u8)
                StateValue::from(AlignedValue::from(state_variant)),
                // 2: topic (cell, Maybe): a placeholder that no test reads
                StateValue::from(AlignedValue::from(false)),
                // 3: tally_yes (counter)
                StateValue::from(0u64),
                // 4: tally_no (counter)
                StateValue::from(0u64),
                // 5: committed_votes (merkle-tree, depth=10)
                merkle_tree_state(10, 0),
                // 6: eligible_voters (merkle-tree, depth=10)
                merkle_tree_state(10, 0),
                // 7: committed (set, empty)
                StateValue::Map(StorageHashMap::new()),
                // 8: revealed (set, empty)
                StateValue::Map(StorageHashMap::new()),
            ]
            .into(),
        )
    }

    // ---------------------------------------------------------------
    // Tiny contract: 3 fields
    //   0: authority (cell, Bytes<32>)
    //   1: value     (cell, Field) -- exported
    //   2: state     (cell, Enum STATE: unset, set)
    // ---------------------------------------------------------------
    /// Build a 3-element tiny state array with a zero authority and value.
    fn tiny_state(state: u8) -> StateValue<InMemoryDB> {
        StateValue::Array(
            vec![
                StateValue::from(AlignedValue::from([0u8; 32])),
                StateValue::from(AlignedValue::from(TransientFr::from(0u64))),
                StateValue::from(AlignedValue::from(state)),
            ]
            .into(),
        )
    }

    // ---------------------------------------------------------------
    // Enum cells: every variant decodes by its declaration index
    // ---------------------------------------------------------------
    mod enum_cell_tests {
        use super::*;
        use crate::election::{Election, PublicState};
        use crate::tiny::{STATE, Tiny};

        #[test]
        fn enum_cells_decode_every_variant() {
            for (index, expected) in [
                (0, PublicState::Setup),
                (1, PublicState::Commit),
                (2, PublicState::Reveal),
                (3, PublicState::Final),
            ] {
                let root = election_state(index);
                let ledger = Election::new(make_state(root));
                assert_eq!(
                    ledger.state().expect("state"),
                    expected,
                    "PublicState {index}"
                );
            }

            for (index, expected) in [(0u8, STATE::Unset), (1, STATE::Set)] {
                let root = tiny_state(index);
                let ledger = Tiny::new(make_state(root));
                assert_eq!(ledger.state().expect("state"), expected, "STATE {index}");
            }
        }
    }

    // ---------------------------------------------------------------
    // ManyFields contract: 16 fields (all Cell<Uint<64>>)
    // Exercises B-tree path indices (>15 fields).
    // Layout: root Array has 2 segments:
    //   segment 0: Array([f01])           — path [0, 0]
    //   segment 1: Array([f02..f16])      — paths [1, 0]..[1, 14]
    // ---------------------------------------------------------------
    mod many_fields_tests {
        use super::*;
        use crate::many_fields::{ManyFields, ManyFieldsInitialState};

        fn build_many_fields_state(values: [u64; 16]) -> ContractState<InMemoryDB> {
            // Segment 0: 1 field (f01)
            let seg0 = StateValue::Array(vec![StateValue::from(values[0])].into());
            // Segment 1: 15 fields (f02-f16)
            let seg1_fields: Vec<StateValue<InMemoryDB>> =
                values[1..].iter().map(|&v| StateValue::from(v)).collect();
            let seg1 = StateValue::Array(seg1_fields.into());
            // Root array with 2 segments
            let root = StateValue::Array(vec![seg0, seg1].into());
            make_state(root)
        }

        #[test]
        fn many_fields_all_distinct() {
            let values: [u64; 16] = core::array::from_fn(|i| (i + 1) as u64 * 10);
            let state = build_many_fields_state(values);
            let ledger = ManyFields::new(state);
            assert_eq!(ledger.f01().expect("f01"), 10);
            assert_eq!(ledger.f02().expect("f02"), 20);
            assert_eq!(ledger.f08().expect("f08"), 80);
            assert_eq!(ledger.f15().expect("f15"), 150);
            assert_eq!(ledger.f16().expect("f16"), 160);
        }

        /// The state a deploy ships has to nest the way the artifact does.
        /// `build()` used to flatten every cell into one array, which the
        /// path accessors above (and the compiled circuits) do not address —
        /// and which, past sixteen cells, the runtime refuses outright.
        #[test]
        fn many_fields_initial_state_is_addressed_by_path() {
            let values: [u64; 16] = core::array::from_fn(|i| (i + 1) as u64 * 10);
            let initial = ManyFieldsInitialState {
                f01: values[0],
                f02: values[1],
                f03: values[2],
                f04: values[3],
                f05: values[4],
                f06: values[5],
                f07: values[6],
                f08: values[7],
                f09: values[8],
                f10: values[9],
                f11: values[10],
                f12: values[11],
                f13: values[12],
                f14: values[13],
                f15: values[14],
                f16: values[15],
            };

            let ledger = ManyFields::new(initial.build());

            // f01 sits alone in the first segment, f02..f16 in the second.
            assert_eq!(ledger.f01().expect("f01"), 10);
            assert_eq!(ledger.f02().expect("f02"), 20);
            assert_eq!(ledger.f08().expect("f08"), 80);
            assert_eq!(ledger.f15().expect("f15"), 150);
            assert_eq!(ledger.f16().expect("f16"), 160);
        }
    }

    // ---------------------------------------------------------------
    // MerkleTreeAccessor tests — synthetic compound state
    // ---------------------------------------------------------------
    mod merkle_tree_accessor_tests {
        use super::*;
        use compact_bindgen::MerkleTreeAccessor;

        #[test]
        fn merkle_tree_from_wrong_element_fails() {
            // Array with wrong first element (Cell instead of BoundedMerkleTree)
            let sv = StateValue::Array(
                vec![
                    StateValue::from(0u64),
                    StateValue::from(0u64),
                    StateValue::Map(StorageHashMap::new()),
                ]
                .into(),
            );
            let err = MerkleTreeAccessor::from_state(&sv).unwrap_err();
            let msg = err.to_string();
            assert!(
                msg.contains("BoundedMerkleTree") && msg.contains("Cell"),
                "unexpected error: {msg}"
            );
        }
    }

    // ---------------------------------------------------------------
    // Election contract: verify MerkleTreeAccessor integration
    // ---------------------------------------------------------------
    mod election_merkle_tree_tests {
        use super::*;
        use crate::election::Election;

        #[test]
        fn election_merkle_tree_accessor() {
            let state = election_state(0);
            let StateValue::Array(fields) = &state else {
                panic!("an election state is an array");
            };
            let fields = fields
                .insert(5, merkle_tree_state(10, 42))
                .expect("committed_votes is a field");
            let ledger = Election::new(make_state(StateValue::Array(fields)));

            let committed_votes = ledger.committed_votes().expect("committed_votes");
            assert_eq!(committed_votes.height(), 10);
            assert_eq!(committed_votes.first_free(), 42);

            let eligible_voters = ledger.eligible_voters().expect("eligible_voters");
            assert_eq!(eligible_voters.height(), 10);
            assert_eq!(eligible_voters.first_free(), 0);
        }
    }
}

// ===================================================================
// Encodings: the generated types against the canonical runtime's
// ===================================================================

/// Each test builds a value of a generated type, and compares its encoding
/// with a circuit input that the canonical TS runtime recorded.
#[cfg(test)]
mod golden_encodings {
    use compact_bindgen::{AlignedValue, Uint};
    use conformance::state_json::aligned_value_from_json;
    use serde_json::Value as Json;

    use conformance::corpus::{corpus_dir, golden, read_json};

    /// The value that the canonical runtime recorded at the JSON `pointer` of
    /// the golden of a case.
    fn golden_value(fixture: &str, case: &str, pointer: &str) -> AlignedValue {
        let golden = golden(fixture, case);
        let json = golden.pointer(pointer).expect("the golden has the value");
        aligned_value_from_json(json).expect("the golden value decodes")
    }

    /// The tagged fields of the struct argument of the first step of a case.
    fn first_struct_argument(fixture: &str, case: &str) -> Vec<Json> {
        let case_json = read_json(&corpus_dir().join(format!("cases/{fixture}/{case}.json")));
        case_json["steps"][0]["args"][0]["struct"]
            .as_array()
            .expect("the argument is a struct")
            .clone()
    }

    /// The tagged value of the struct field `name`.
    fn field<'a>(fields: &'a [Json], name: &str) -> &'a Json {
        fields
            .iter()
            .find_map(|entry| entry.get(name))
            .unwrap_or_else(|| panic!("the struct has no field {name}"))
    }

    #[test]
    fn odd_width_uint_fields_encode_at_the_compiler_width() {
        let fields = first_struct_argument("structs", "hash-odd-widths");
        let uint = |name| -> u128 {
            field(&fields, name)["uint"]
                .as_str()
                .expect("a decimal string")
                .parse()
                .expect("a u128")
        };
        let odd = crate::structs::Odd {
            small: Uint::try_from(uint("small")).expect("small fits"),
            medium: Uint::try_from(uint("medium")).expect("medium fits"),
            ranged: Uint::try_from(uint("ranged")).expect("ranged fits"),
        };

        assert_eq!(
            AlignedValue::from(odd),
            golden_value("structs", "hash-odd-widths", "/steps/0/input")
        );
    }

    #[test]
    fn a_contract_value_decodes_and_encodes_at_the_compiler_layout() {
        // Step 1 returns the address that step 0 sends.
        let sent = golden_value("peers", "swap-peer", "/steps/0/input");
        let returned = golden_value("peers", "swap-peer", "/steps/1/output");
        let address = crate::peers::SwapPeerReturn::try_from(&*returned.value)
            .expect("the returned address decodes");

        assert_eq!(AlignedValue::from(address), sent);
    }
}

// ===================================================================
// Merkle paths: witness paths at two depths against the canonical runtime
// ===================================================================

/// The `paths/prove-membership` conformance case: one witness returns a path
/// of depth 2 to a `Field` leaf, another a path of depth 3 to a `Bytes<32>`
/// leaf, and each circuit checks its path against a tree.
#[cfg(test)]
mod merkle_paths {
    use std::time::UNIX_EPOCH;

    use compact_bindgen::midnight_contract::runtime::{MerkleTreePath, MerkleTreePathEntry, Value};
    use compact_bindgen::{
        Aligned, AlignedValue, Bytes, InvalidBuiltinDecode, MerkleTreeDigest, TransientFr,
        ValueSlice, Vector,
    };
    use conformance::corpus::{corpus_dir, golden, read_json};
    use conformance::state_json::aligned_value_from_json;
    use conformance::tagged::to_interpreter_value;
    use serde_json::Value as Json;

    use crate::paths;

    /// The step of the case that proves a `Field` leaf.
    const PROVE_FIELD: usize = 5;
    /// The step of the case that proves a `Bytes<32>` leaf.
    const PROVE_TAG: usize = 6;

    fn case() -> Json {
        read_json(&corpus_dir().join("cases/paths/prove-membership.json"))
    }

    /// The value that a tagged case value spells, through the decoder of `T`.
    fn tagged_value<T>(tagged: &Json) -> T
    where
        T: for<'a> TryFrom<&'a ValueSlice, Error = InvalidBuiltinDecode>,
    {
        match to_interpreter_value(tagged) {
            Ok(Value::AlignedValue(av)) => T::try_from(&*av.value).expect("the value decodes"),
            other => panic!("not an encoded value: {other:?}"),
        }
    }

    /// The field `name` of a tagged struct.
    fn struct_field<'a>(tagged: &'a Json, name: &str) -> &'a Json {
        tagged["struct"]
            .as_array()
            .expect("a struct")
            .iter()
            .find_map(|entry| entry.get(name))
            .unwrap_or_else(|| panic!("the struct has no field {name}"))
    }

    /// The path that the case scripts for `witness` at `step`.
    fn scripted_path<const N: usize, T>(step: usize, witness: &str) -> MerkleTreePath<N, T>
    where
        T: for<'a> TryFrom<&'a ValueSlice, Error = InvalidBuiltinDecode>,
    {
        let tagged = &case()["steps"][step]["witnesses"][witness][0];
        let entries: Vec<MerkleTreePathEntry> = struct_field(tagged, "path")["vector"]
            .as_array()
            .expect("a vector")
            .iter()
            .map(|entry| MerkleTreePathEntry {
                sibling: MerkleTreeDigest(tagged_value(struct_field(
                    struct_field(entry, "sibling"),
                    "field",
                ))),
                goes_left: struct_field(entry, "goes_left")["bool"]
                    .as_bool()
                    .expect("a bool"),
            })
            .collect();
        MerkleTreePath {
            leaf: tagged_value(struct_field(tagged, "leaf")),
            path: Vector(entries.try_into().expect("one entry per level")),
        }
    }

    fn field_path() -> MerkleTreePath<2, TransientFr> {
        scripted_path(PROVE_FIELD, "field_path")
    }

    fn tag_path() -> MerkleTreePath<3, Bytes<32>> {
        scripted_path(PROVE_TAG, "tag_path")
    }

    /// The witness result that the canonical runtime recorded at `step`.
    fn recorded_witness_result(step: usize) -> AlignedValue {
        let golden = golden("paths", "prove-membership");
        aligned_value_from_json(&golden["steps"][step]["privateTranscriptOutputs"][0])
            .expect("the golden value decodes")
    }

    #[test]
    fn a_path_at_each_depth_encodes_as_the_runtime() {
        let recorded = recorded_witness_result(PROVE_FIELD);
        assert_eq!(AlignedValue::from(field_path()), recorded);
        assert_eq!(
            MerkleTreePath::<2, TransientFr>::alignment(),
            recorded.alignment
        );

        let recorded = recorded_witness_result(PROVE_TAG);
        assert_eq!(AlignedValue::from(tag_path()), recorded);
        assert_eq!(
            MerkleTreePath::<3, Bytes<32>>::alignment(),
            recorded.alignment
        );
    }

    struct CasePaths;

    impl paths::Witnesses for CasePaths {
        type PrivateState = ();

        fn field_path(
            &self,
            _: &mut (),
        ) -> Result<MerkleTreePath<2, TransientFr>, paths::WitnessError> {
            Ok(field_path())
        }

        fn tag_path(
            &self,
            _: &mut (),
        ) -> Result<MerkleTreePath<3, Bytes<32>>, paths::WitnessError> {
            Ok(tag_path())
        }
    }

    /// The generated bindings encode each witness path, and the tree check of
    /// each circuit passes only when the interpreter reads the path the case
    /// spells.
    #[test]
    fn witness_paths_at_two_depths_pass_the_tree_checks() {
        let mut simulator = paths::Simulator::new(paths::PathsInitialState::default(), UNIX_EPOCH)
            .with_witnesses(&CasePaths);
        for step in &case()["steps"].as_array().expect("steps")[..PROVE_FIELD] {
            let leaf = &step["args"][0];
            match step["circuit"].as_str() {
                Some("add_field") => simulator.add_field(tagged_value(leaf)),
                Some("add_tag") => simulator.add_tag(tagged_value(leaf)),
                other => panic!("the case adds leaves first, not {other:?}"),
            }
            .expect("the leaf goes in");
        }

        assert_eq!(
            simulator
                .prove_field()
                .expect("the field path is in the tree"),
            field_path()
        );
        let root = simulator.prove_tag().expect("the tag path is in the tree");
        assert_eq!(simulator.ledger().tags().expect("tags").root(), Some(root));
    }
}

// ===================================================================
// Generic structs: one struct at two types against the canonical runtime
// ===================================================================

/// The `generics/round-trip` conformance case: `put_fields` and `put_tags`
/// store a `Pair` at two types and return it with its fields swapped,
/// `relabel` takes a `Labeled` at two types, and `rekey` a `Keyed` at two
/// types.
#[cfg(test)]
mod generic_structs {
    use std::time::UNIX_EPOCH;

    use compact_bindgen::{Aligned, AlignedValue, Alignment, Bytes, TransientFr};
    use conformance::corpus::golden;
    use conformance::state_json::aligned_value_from_json;

    use crate::generics::{self, Keyed, Labeled, Pair, Wrap};

    fn field_pair(first: u64, second: u64) -> Pair<TransientFr> {
        Pair {
            first: TransientFr::from(first),
            second: TransientFr::from(second),
        }
    }

    fn tag_pair(first: u8, second: u8) -> Pair<Bytes<32>> {
        Pair {
            first: Bytes([first; 32]),
            second: Bytes([second; 32]),
        }
    }

    fn labeled<T>(label: u8, pair: Pair<T>) -> Labeled<T> {
        Labeled {
            label: Bytes([label; 4]),
            pair,
        }
    }

    /// `Wrap` has one instantiation, so it takes no type argument, and
    /// `Keyed` takes the type arguments of `first` and `second` alone.
    fn key(byte: u8) -> Wrap {
        Wrap {
            inner: Bytes([byte; 4]),
        }
    }

    fn field_then_tag(key_byte: u8, first: u64, second: u8) -> Keyed<TransientFr, Bytes<32>> {
        Keyed {
            key: key(key_byte),
            first: TransientFr::from(first),
            second: Bytes([second; 32]),
        }
    }

    fn tag_then_field(key_byte: u8, first: u8, second: u64) -> Keyed<Bytes<32>, TransientFr> {
        Keyed {
            key: key(key_byte),
            first: Bytes([first; 32]),
            second: TransientFr::from(second),
        }
    }

    /// The input and the output of the circuit that the canonical runtime
    /// recorded at `step`.
    fn recorded(step: usize) -> (AlignedValue, AlignedValue) {
        let golden = golden("generics", "round-trip");
        let value = |key: &str| {
            aligned_value_from_json(&golden["steps"][step][key]).expect("the golden value decodes")
        };
        (value("input"), value("output"))
    }

    /// Each instantiation encodes, aligns and decodes as the canonical runtime
    /// does. The test writes out the values of the case, so a swap of two
    /// fields shows here even when the encode and the decode both swap.
    #[test]
    fn each_instantiation_has_the_runtime_layout() {
        let (input, output) = recorded(0);
        assert_eq!(AlignedValue::from(field_pair(1, 2)), input);
        assert_eq!(Pair::<TransientFr>::alignment(), input.alignment);
        let swapped = Pair::<TransientFr>::try_from(&*output.value).expect("the output decodes");
        assert_eq!(swapped, field_pair(2, 1));

        let (input, output) = recorded(1);
        assert_eq!(AlignedValue::from(tag_pair(0x11, 0x22)), input);
        assert_eq!(Pair::<Bytes<32>>::alignment(), input.alignment);
        let swapped = Pair::<Bytes<32>>::try_from(&*output.value).expect("the output decodes");
        assert_eq!(swapped, tag_pair(0x22, 0x11));

        let (input, output) = recorded(2);
        let args = [
            AlignedValue::from(labeled(b'a', field_pair(3, 4))),
            AlignedValue::from(labeled(b'b', tag_pair(0x33, 0x44))),
        ];
        assert_eq!(AlignedValue::concat(&args), input);
        assert_eq!(
            Alignment::concat([
                &Labeled::<TransientFr>::alignment(),
                &Labeled::<Bytes<32>>::alignment(),
            ]),
            input.alignment
        );
        let result = Labeled::<Bytes<32>>::try_from(&*output.value).expect("the output decodes");
        assert_eq!(result, labeled(b'a', tag_pair(0x33, 0x44)));

        let (input, output) = recorded(3);
        let args = [
            AlignedValue::from(field_then_tag(b'a', 5, 0x55)),
            AlignedValue::from(tag_then_field(b'b', 0x66, 6)),
        ];
        assert_eq!(AlignedValue::concat(&args), input);
        assert_eq!(
            Alignment::concat([
                &Keyed::<TransientFr, Bytes<32>>::alignment(),
                &Keyed::<Bytes<32>, TransientFr>::alignment(),
            ]),
            input.alignment
        );
        let result =
            Keyed::<Bytes<32>, TransientFr>::try_from(&*output.value).expect("the output decodes");
        assert_eq!(result, tag_then_field(b'a', 0x66, 6));
    }

    /// The generated circuit methods encode each argument and decode each
    /// result and ledger cell at its own instantiation.
    #[test]
    fn each_instantiation_round_trips_through_the_generated_calls() {
        let mut simulator =
            generics::Simulator::new(generics::GenericsInitialState::default(), UNIX_EPOCH);

        let swapped = simulator
            .put_fields(field_pair(1, 2))
            .expect("put_fields runs");
        assert_eq!(swapped, field_pair(2, 1));
        let swapped = simulator
            .put_tags(tag_pair(0x11, 0x22))
            .expect("put_tags runs");
        assert_eq!(swapped, tag_pair(0x22, 0x11));
        let result = simulator
            .relabel(
                labeled(b'a', field_pair(3, 4)),
                labeled(b'b', tag_pair(0x33, 0x44)),
            )
            .expect("relabel runs");
        assert_eq!(result, labeled(b'a', tag_pair(0x33, 0x44)));
        let result = simulator
            .rekey(field_then_tag(b'a', 5, 0x55), tag_then_field(b'b', 0x66, 6))
            .expect("rekey runs");
        assert_eq!(result, tag_then_field(b'a', 0x66, 6));

        let ledger = simulator.ledger();
        assert_eq!(ledger.fields().expect("fields"), field_pair(1, 2));
        assert_eq!(ledger.tags().expect("tags"), tag_pair(0x11, 0x22));
        assert_eq!(
            ledger.labeled().expect("labeled"),
            labeled(b'b', field_pair(3, 4))
        );
        assert_eq!(
            ledger.keyed().expect("keyed"),
            field_then_tag(b'a', 5, 0x55)
        );
    }
}

// ===================================================================
// List: the states the canonical runtime leaves
// ===================================================================

/// The `containers/queue-grows` conformance case, as the canonical TS runtime
/// ran it: each step pushes one value to the front of `queue`.
#[cfg(test)]
mod queue_grows {
    use compact_bindgen::{InMemoryDB, StateValue, StorageHashMap};
    use conformance::runner::state_from_value;

    use crate::containers::Containers;
    use conformance::corpus::golden;

    /// The value that step 0 pushes.
    const FIRST_PUSH: u64 = 11;
    /// The value that step 1 pushes.
    const SECOND_PUSH: u64 = 22;

    /// The contract state at the JSON `pointer` of the case's golden.
    fn golden_state(pointer: &str) -> StateValue<InMemoryDB> {
        let golden = golden("containers", "queue-grows");
        let json = golden.pointer(pointer).expect("golden has the state");
        conformance::state_json::state_value_from_json(json).expect("golden state decodes")
    }

    /// The contract state that the case's constructor leaves: `queue` is empty.
    fn initial_state() -> StateValue<InMemoryDB> {
        golden_state("/constructor/state/data")
    }

    /// The contract state that `step` of the case leaves.
    fn state_after(step: usize) -> StateValue<InMemoryDB> {
        golden_state(&format!("/steps/{step}/state/data"))
    }

    #[test]
    fn list_reads_front_first() {
        let ledger = Containers::new(state_from_value(state_after(1), StorageHashMap::new()));
        let queue = ledger.queue().expect("queue");

        assert_eq!(queue.len(), 2);
        let values: Vec<u64> = queue.iter().map(|v| v.expect("element")).collect();
        assert_eq!(values, [SECOND_PUSH, FIRST_PUSH]);
        assert_eq!(queue.get(1).expect("index 1").expect("element"), FIRST_PUSH);
        assert!(queue.get(2).is_none());
    }

    #[test]
    fn list_reads_the_empty_node_as_empty() {
        let ledger = Containers::new(state_from_value(initial_state(), StorageHashMap::new()));
        let queue = ledger.queue().expect("queue");

        assert!(queue.is_empty());
        assert_eq!(queue.iter().count(), 0);
        assert!(queue.get(0).is_none());
    }
}

/// The `containers/set-and-map` conformance case, as the canonical TS runtime
/// ran it.
#[cfg(test)]
mod set_and_map {
    use compact_bindgen::{Bytes, StorageHashMap};
    use conformance::corpus::golden;
    use conformance::runner::state_from_value;
    use conformance::state_json::state_value_from_json;

    use crate::containers::Containers;

    /// The ledger at the JSON `pointer` of the case's golden.
    fn ledger_at(pointer: &str) -> Containers {
        let golden = golden("containers", "set-and-map");
        let json = golden.pointer(pointer).expect("golden has the state");
        let state = state_value_from_json(json).expect("golden state decodes");
        Containers::new(state_from_value(state, StorageHashMap::new()))
    }

    /// Step 0 of the case is `add_entries(0x11..11, 3, 42)`.
    #[test]
    fn map_and_set_read_what_the_runtime_inserted() {
        let ledger = ledger_at("/steps/0/state/data");

        let score = ledger
            .scores()
            .expect("scores")
            .get(3)
            .expect("key 3 is set");
        assert_eq!(score.expect("the score decodes"), 42);

        let tags = ledger.tags().expect("tags");
        assert!(tags.contains(Bytes([0x11; 32])));
        assert_eq!(tags.size(), 1);
        assert!(!tags.is_empty());
        let elements: Vec<Bytes<32>> = tags.iter().map(|e| e.expect("set element")).collect();
        assert_eq!(elements, [Bytes([0x11; 32])]);

        let initial = ledger_at("/constructor/state/data");
        assert!(initial.tags().expect("tags").is_empty());
    }
}

/// A ledger `Map` whose values are `Map`s, run through the IR that the
/// bindings embed and read through the generated accessor.
#[cfg(test)]
mod map_of_maps {
    use std::time::UNIX_EPOCH;

    use compact_bindgen::Bytes;

    use crate::nested;

    #[test]
    fn the_bindings_build_and_read_inner_maps() {
        let mut simulator =
            nested::Simulator::new(nested::NestedInitialState::default(), UNIX_EPOCH);
        simulator.approve(7, Bytes([0x11; 32])).unwrap();
        simulator.approve(7, Bytes([0x22; 32])).unwrap();
        simulator.open(9).unwrap();

        let ledger = simulator.ledger();
        let approvals = ledger.approvals().unwrap();
        let seven = approvals.get(7).expect("proposal 7").unwrap();
        assert_eq!(seven.size(), 2);
        assert!(seven.get(Bytes([0x22; 32])).expect("an approval").unwrap());
        assert!(approvals.get(9).expect("proposal 9").unwrap().is_empty());
        assert!(approvals.get(8).is_none());
    }
}

/// A ledger `Map` whose values are the other ADTs, run through the IR that the
/// bindings embed and read through the accessor of each inner ADT.
#[cfg(test)]
mod map_of_adts {
    use std::time::UNIX_EPOCH;

    use compact_bindgen::Bytes;

    use crate::inner;

    const A: Bytes<32> = Bytes([0x11; 32]);
    const B: Bytes<32> = Bytes([0x22; 32]);

    #[test]
    fn the_bindings_build_and_read_inner_adts() {
        let mut simulator = inner::Simulator::new(inner::InnerInitialState::default(), UNIX_EPOCH);
        simulator.vote(A, 3).unwrap();
        simulator.vote(A, 2).unwrap();
        simulator.join(1, A).unwrap();
        simulator.join(1, B).unwrap();
        simulator.enqueue(1, 10).unwrap();
        simulator.enqueue(1, 20).unwrap();
        simulator.note(1, A).unwrap();
        simulator.note(1, B).unwrap();
        simulator.record(1, A).unwrap();
        simulator.tally(1, B).unwrap();

        let ledger = simulator.ledger();
        let votes = ledger.votes().unwrap();
        assert_eq!(votes.get(A).expect("topic A").unwrap(), 5);
        assert!(votes.get(B).is_none());

        let group = ledger.members().unwrap().get(1).expect("group 1").unwrap();
        assert_eq!(group.size(), 2);
        assert!(group.contains(B));

        let queue = ledger.queues().unwrap().get(1).expect("queue 1").unwrap();
        let items: Vec<u64> = queue.iter().collect::<Result<_, _>>().unwrap();
        assert_eq!(items, [20, 10]);

        let notes = ledger.notes().unwrap().get(1).expect("tree 1").unwrap();
        assert_eq!((notes.height(), notes.first_free()), (4, 2));
        let history = ledger.history().unwrap().get(1).expect("tree 1").unwrap();
        assert_eq!((history.height(), history.first_free()), (4, 1));

        let round = ledger.rounds().unwrap().get(1).expect("round 1").unwrap();
        assert_eq!(round.get(B).expect("topic B").unwrap(), 1);
    }
}

/// A `NumberedSet` as a ledger field and as the value of a ledger `Map`, run
/// through the IR that the bindings embed and read through its accessor.
#[cfg(test)]
mod numbered_set_accessor {
    use std::time::UNIX_EPOCH;

    use compact_bindgen::Bytes;

    use crate::numbered_sets::{NumberedSetsInitialState, Simulator};

    const A: Bytes<32> = Bytes([0x11; 32]);
    const B: Bytes<32> = Bytes([0x22; 32]);

    #[test]
    fn the_bindings_build_and_read_numbered_sets() {
        let mut simulator = Simulator::new(NumberedSetsInitialState::default(), UNIX_EPOCH);
        simulator.arrive(A).unwrap();
        simulator.arrive(B).unwrap();
        simulator.arrive(B).unwrap();
        simulator.join(1, B).unwrap();

        let ledger = simulator.ledger();
        let arrivals = ledger.arrivals().unwrap();
        assert_eq!(arrivals.counter(), 2);
        assert_eq!(arrivals.elements().size(), 2);
        assert_eq!(arrivals.elements().get(B).expect("B arrived").unwrap(), 1);

        let group = ledger.groups().unwrap().get(1).expect("group 1").unwrap();
        assert_eq!(group.counter(), 1);
        assert_eq!(group.elements().get(B).expect("B joined").unwrap(), 0);
        assert!(!group.elements().contains_key(A));
    }
}

// ===================================================================
// InitialState: the generated defaults against the compiler's
// ===================================================================

/// The generated initial state against the canonical runtime's: the `Default`
/// of each conformance fixture with no constructor, which must hold the
/// compiler's initial value in every field, and the constructor run of tiny and
/// bboard.
#[cfg(test)]
mod initial_state_defaults {
    use std::time::UNIX_EPOCH;

    use compact_bindgen::{Bytes, ContractState, InMemoryDB, TransientFr};
    use conformance::report::state_report_json;

    use conformance::corpus::{corpus_dir, read_json};

    /// The golden constructor state of the first case of `fixture`. Every
    /// case of a fixture starts from the same state.
    fn golden_constructor_state(fixture: &str) -> serde_json::Value {
        let dir = corpus_dir().join("expected").join(fixture);
        let mut cases: Vec<_> = std::fs::read_dir(&dir)
            .unwrap_or_else(|e| panic!("read {}: {e}", dir.display()))
            .map(|entry| entry.expect("dir entry").path())
            .filter(|p| p.extension().is_some_and(|ext| ext == "json"))
            .collect();
        cases.sort();
        let case = cases.first().expect("the fixture has a golden");
        read_json(case)["constructor"]["state"].clone()
    }

    #[test]
    fn the_default_initial_state_is_the_compilers() {
        let table: Vec<(&str, ContractState<InMemoryDB>)> = vec![
            (
                "containers",
                crate::containers::ContainersInitialState::default().build(),
            ),
            (
                "defaults",
                crate::defaults::DefaultsInitialState::default().build(),
            ),
            (
                "indexing",
                crate::indexing::IndexingInitialState::default().build(),
            ),
            (
                "structs",
                crate::structs::StructsInitialState::default().build(),
            ),
            ("trees", crate::trees::TreesInitialState::default().build()),
            ("kernel", crate::kernel::KernelInitialState.build()),
            ("loops", crate::loops::LoopsInitialState::default().build()),
            (
                "numbered_sets",
                crate::numbered_sets::NumberedSetsInitialState::default().build(),
            ),
            ("ops", crate::ops::OpsInitialState::default().build()),
            ("peers", crate::peers::PeersInitialState::default().build()),
            (
                "scopes",
                crate::scopes::ScopesInitialState::default().build(),
            ),
            (
                "shadowing",
                crate::shadowing::ShadowingInitialState::default().build(),
            ),
            (
                "slices",
                crate::slices::SlicesInitialState::default().build(),
            ),
            (
                "vectors",
                crate::vectors::VectorsInitialState::default().build(),
            ),
            (
                "wide_uint",
                crate::wide_uint::WideUintInitialState::default().build(),
            ),
        ];

        for (fixture, state) in table {
            assert_eq!(
                state_report_json(&state.data.get()),
                golden_constructor_state(fixture),
                "{fixture}: the generated default is not the compiler's initial state"
            );
        }
    }

    /// Answers tiny's witness with the key of the conformance case `tiny/set-get-clear`.
    struct CaseKey;

    impl crate::tiny::Witnesses for CaseKey {
        type PrivateState = ();

        fn private_secret_key(&self, _: &mut ()) -> Result<Bytes<32>, crate::tiny::WitnessError> {
            Ok(Bytes([7; 32]))
        }
    }

    /// The constructor on the generated default state gives the canonical
    /// runtime's state. tiny's constructor takes an argument and calls a
    /// witness and a circuit. The arguments and the key are those of the golden
    /// cases.
    #[test]
    fn the_constructor_state_is_the_compilers() {
        let mut tiny =
            crate::tiny::Simulator::new(crate::tiny::TinyInitialState::default(), UNIX_EPOCH)
                .with_witnesses(&CaseKey);
        tiny.run_constructor(TransientFr::from(42u64))
            .expect("tiny's constructor runs");
        let mut bboard =
            crate::bboard::Simulator::new(crate::bboard::BboardInitialState::default(), UNIX_EPOCH);
        bboard.run_constructor().expect("bboard's constructor runs");

        for (fixture, state) in [
            ("tiny", tiny.ledger().contract_state().clone()),
            ("bboard", bboard.ledger().into_contract_state()),
        ] {
            assert_eq!(
                state_report_json(&state.data.get()),
                golden_constructor_state(fixture),
                "{fixture}: the constructor state is not the canonical runtime's"
            );
        }
    }
}

#[cfg(test)]
mod constructor_shapes {
    use compact_bindgen::TransientFr;
    use compact_bindgen::midnight_contract::{AsMidnightProvider, ContractError, MidnightWallet};

    use crate::{coin_vault, plain_constructor};

    /// The generated deploy builds for each constructor shape.
    #[expect(
        dead_code,
        reason = "the build checks the generated types, and a deploy needs a devnet"
    )]
    async fn deploys<P>(plain: P, vault: P) -> Result<(), ContractError>
    where
        P: AsMidnightProvider + Send,
        P::Wallet: MidnightWallet,
    {
        plain_constructor::Contract::deploy(plain)
            .with_constructor_args(TransientFr::from(42u64))
            .send()
            .await?
            .into_contract()
            .await?;
        coin_vault::Contract::deploy(vault)
            .with_initial_state(coin_vault::CoinVaultInitialState::default())
            .send()
            .await?
            .into_contract()
            .await?;
        Ok(())
    }
}

// ===================================================================
// Simulator: circuits that run in process, call after call
// ===================================================================

#[cfg(test)]
mod simulator_tests {
    use std::time::{Duration, UNIX_EPOCH};

    use compact_bindgen::midnight_contract::runtime::InterpreterError;
    use compact_bindgen::midnight_contract::{CoinPublicKey, ContractAddress, ContractError};
    use compact_bindgen::{Bytes, TransientFr};
    use midnight_base_crypto::hash::HashOutput;

    use crate::{bboard, call_context, kernel, ops, secret_counter};

    fn expect_failed_assert<T: std::fmt::Debug>(result: Result<T, ContractError>, message: &str) {
        let err = result.unwrap_err();
        assert!(
            matches!(
                &err,
                ContractError::Interpreter(InterpreterError::AssertionFailed(failed))
                    if failed.contains(message)
            ),
            "{err:?}"
        );
    }

    /// Each call adds one to the private state and returns the sum.
    pub(super) struct NextSecret;

    impl secret_counter::Witnesses for NextSecret {
        type PrivateState = u64;

        fn next_secret(&self, ps: &mut u64) -> Result<u16, secret_counter::WitnessError> {
            *ps += 1;
            Ok(u16::try_from(*ps)?)
        }
    }

    #[test]
    fn each_call_starts_from_the_private_state_and_the_ledger_of_the_last() {
        let mut simulator = secret_counter::Simulator::new(
            secret_counter::SecretCounterInitialState::default(),
            UNIX_EPOCH,
        )
        .with_witnesses(&NextSecret);

        assert_eq!(simulator.contribute().unwrap(), 1);
        assert_eq!(simulator.contribute().unwrap(), 2);
        assert_eq!(simulator.ledger().total().unwrap(), 3);
    }

    /// Counts its calls in the private state. It returns key 0 on an odd call
    /// and key 1 on an even call.
    struct AlternatingKey;

    impl bboard::Witnesses for AlternatingKey {
        type PrivateState = u64;

        fn local_secret_key(&self, calls: &mut u64) -> Result<Bytes<32>, bboard::WitnessError> {
            *calls += 1;
            Ok(Bytes([u8::from(calls.is_multiple_of(2)); 32]))
        }
    }

    #[test]
    fn a_failed_call_keeps_the_private_state_from_before_it() {
        let mut simulator =
            bboard::Simulator::new(bboard::BboardInitialState::default(), UNIX_EPOCH)
                .with_witnesses(&AlternatingKey);
        simulator.post(b"hi".to_vec()).unwrap();

        // `post` is witness call 1 (key 0). A rolled-back `take_down` is call 2
        // again (key 1). A kept private state makes the retry call 3 (key 0).
        for _ in 0..2 {
            expect_failed_assert(simulator.take_down(), "not the current poster");
        }
    }

    #[test]
    fn the_block_time_reaches_the_clock_checks_in_seconds() {
        let mut simulator = call_context::Simulator::new(
            call_context::CallContextInitialState::default(),
            UNIX_EPOCH + Duration::from_secs(1_500),
        );
        simulator.unlock(1_000, 2_000).unwrap();
        assert_eq!(simulator.ledger().unlocked().unwrap(), 1);

        simulator.set_block_time(UNIX_EPOCH + Duration::from_secs(500));
        expect_failed_assert(simulator.unlock(1_000, 2_000), "too early");
        assert_eq!(simulator.ledger().unlocked().unwrap(), 1);
    }

    /// A simulator with a default address mints under a placeholder in place
    /// of the contract's address.
    #[test]
    fn the_address_reaches_kernel_self() {
        let address = ContractAddress(HashOutput([9; 32]));
        let mut simulator = call_context::Simulator::new(
            call_context::CallContextInitialState::default(),
            UNIX_EPOCH,
        );
        let unset = simulator.mint(Bytes([7; 32]), 1);
        assert!(
            matches!(
                unset,
                Err(ContractError::Interpreter(
                    InterpreterError::NoContractAddress
                ))
            ),
            "{unset:?}"
        );

        simulator.set_address(address);

        // `mint` returns the token type that the `kernel.self()` address mints
        // under `domainSep`.
        let color = simulator.mint(Bytes([7; 32]), 1).unwrap();
        let expected = address.custom_unshielded_token_type(HashOutput([7; 32]));
        assert_eq!(color.0, expected.0.0);
    }

    /// A Field result reaches the binding as a Field element, the only form
    /// that the binding decodes as a Field.
    #[test]
    fn a_field_result_decodes_as_a_field() {
        let mut simulator = ops::Simulator::new(ops::OpsInitialState::default(), UNIX_EPOCH);

        // (3 * 5 + 3) - 5
        let result = simulator
            .field_arith(TransientFr::from(3u64), TransientFr::from(5u64))
            .unwrap();
        assert_eq!(result, TransientFr::from(13u64));
    }

    #[test]
    fn the_coin_public_key_reaches_own_public_key() {
        let mut simulator = kernel::Simulator::new(kernel::KernelInitialState, UNIX_EPOCH);
        simulator.set_coin_public_key(CoinPublicKey(HashOutput([5; 32])));

        let key = simulator.caller_coin_public_key().unwrap();
        assert_eq!(key.bytes, Bytes([5; 32]));
    }
}

#[cfg(test)]
mod witness_adapter_tests {
    use compact_bindgen::midnight_contract::runtime::{
        InterpreterError, WitnessContext, WitnessOutcome, WitnessProvider,
    };

    use crate::secret_counter;
    use crate::simulator_tests::NextSecret;

    /// Returns a fixed secret and leaves the private state alone.
    struct FixedSecret;

    impl secret_counter::Witnesses for FixedSecret {
        type PrivateState = u64;

        fn next_secret(&self, _ps: &mut u64) -> Result<u16, secret_counter::WitnessError> {
            Ok(7)
        }
    }

    /// The private-state buffer after one `next_secret` call that starts from
    /// an empty buffer.
    fn buffer_after_one_call<W: secret_counter::Witnesses>(witnesses: &W) -> Vec<u8> {
        let mut buffer = Vec::new();
        let outcome = secret_counter::WitnessesAdapter(witnesses)
            .call_witness(&mut WitnessContext::new(&mut buffer), "next_secret", &[])
            .expect("next_secret runs");
        assert!(matches!(outcome, WitnessOutcome::Value(_)), "{outcome:?}");
        buffer
    }

    /// An empty buffer holds the `Default` state. A buffer that holds the
    /// encoding of `Default` (`0`) after a witness that left the state alone
    /// reads as a change, so a call that changed nothing records a snapshot.
    #[test]
    fn the_adapter_writes_the_private_state_only_when_a_witness_changes_it() {
        assert_eq!(buffer_after_one_call(&FixedSecret), b"");
        assert_eq!(buffer_after_one_call(&NextSecret), b"1");
    }

    /// Leaves a NaN in the private state. `serde_json` encodes it as `null`,
    /// which does not decode as an `f64`.
    struct NanState;

    impl secret_counter::Witnesses for NanState {
        type PrivateState = f64;

        fn next_secret(&self, ps: &mut f64) -> Result<u16, secret_counter::WitnessError> {
            *ps = f64::NAN;
            Ok(7)
        }
    }

    /// The SDK records the buffer as the snapshot of the call, and every later
    /// call decodes it. A state that does not read back fails the witness and
    /// keeps the buffer from before it.
    #[test]
    fn the_adapter_refuses_a_private_state_that_does_not_read_back() {
        let mut buffer = b"0.5".to_vec();
        let result = secret_counter::WitnessesAdapter(&NanState).call_witness(
            &mut WitnessContext::new(&mut buffer),
            "next_secret",
            &[],
        );
        assert!(
            matches!(result, Err(InterpreterError::Witness(_))),
            "{result:?}"
        );
        assert_eq!(buffer, b"0.5");
    }
}

// ===================================================================
// Wide Uint: values above 128 bits through the generated bindings
// ===================================================================

/// The `wide_uint` conformance fixture run through the bindings: each wide
/// value crosses the generated argument, result, witness and accessor code at
/// the encoding that the canonical runtime gives it.
#[cfg(test)]
mod wide_uint_bindings {
    use std::time::UNIX_EPOCH;

    use compact_bindgen::{AlignedValue, Uint};
    use conformance::corpus::golden;
    use conformance::state_json::aligned_value_from_json;

    use crate::wide_uint;

    /// `2^BITS - 1`, for a `BITS` that is a whole number of bytes.
    fn max<const BITS: u32>() -> Uint<BITS> {
        let mut bytes = [0; 32];
        let width = usize::try_from(BITS / 8).expect("a byte count");
        bytes[32 - width..].fill(0xff);
        Uint::from_be_bytes(bytes).expect("2^BITS - 1 fits")
    }

    fn golden_output(case: &str, step: usize) -> AlignedValue {
        let golden = golden("wide_uint", case);
        let json = golden
            .pointer(&format!("/steps/{step}/output"))
            .expect("the golden has the output");
        aligned_value_from_json(json).expect("the golden output decodes")
    }

    /// Returns `2^199 + 12345`, the value of the `cells` case.
    struct SecretAmount;

    impl wide_uint::Witnesses for SecretAmount {
        type PrivateState = ();

        fn secret_amount(&self, _: &mut ()) -> Result<Uint<200>, wide_uint::WitnessError> {
            let mut bytes = [0; 32];
            bytes[7] = 0x80;
            bytes[30..].copy_from_slice(&12345_u16.to_be_bytes());
            Ok(Uint::from_be_bytes(bytes).expect("2^199 + 12345 fits"))
        }
    }

    #[test]
    fn wide_values_cross_the_bindings_at_the_runtime_encoding() {
        let mut simulator =
            wide_uint::Simulator::new(wide_uint::WideUintInitialState::default(), UNIX_EPOCH)
                .with_witnesses(&SecretAmount);

        let account = simulator.deposit(max(), max()).unwrap();
        assert_eq!(AlignedValue::from(account), golden_output("cells", 1));
        let ledger = simulator.ledger();
        assert_eq!(ledger.owner().unwrap(), max::<160>());
        let balance = ledger.balances().unwrap().get(max::<160>());
        assert_eq!(
            balance.expect("the owner has a balance").unwrap(),
            max::<248>()
        );

        let sums = simulator.arith(max(), max()).unwrap();
        assert_eq!(AlignedValue::from(sums), golden_output("arith", 0));

        let secret = simulator.from_witness().unwrap();
        assert_eq!(AlignedValue::from(secret), golden_output("cells", 6));
    }
}
