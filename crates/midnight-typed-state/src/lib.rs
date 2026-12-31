//! Runtime support library for compact-bindgen generated code.
//!
//! Provides state navigation helpers, typed accessors and error types used
//! by the generated contract bindings.
//! Not intended for direct use --
//! depend on the `compact-bindgen` crate instead.

mod accessors;
mod error;
mod nav;
mod reexports;

mod conversions;

pub use accessors::{
    ListAccessor, MapAccessor, MerkleTreeAccessor, NumberedSetAccessor, SetAccessor,
};
pub use conversions::{Bytes, Uint, UintOutOfRange, Vector};
pub use error::StateError;
pub use nav::{cell_as, cell_value, get_field, get_field_path, variant_name};
pub use reexports::*;

use midnight_storage::merkle_patricia_trie::ALLOW_SHORT_EXTENSION_CHAINS;

/// Decode a contract state that a node served.
///
/// A write to a contract can leave a trie of the state's charged keys in a
/// shape that the strict decoder refuses, so the contract becomes unreadable
/// (midnight-ledger #856). This decode accepts that shape and keeps the
/// state's hash, as the ledger's WASM bindings do.
///
/// # Errors
///
/// Returns the decoder's error when `bytes` is not a tagged contract state.
pub fn deserialize_contract_state(bytes: &[u8]) -> std::io::Result<ContractState<InMemoryDB>> {
    ALLOW_SHORT_EXTENSION_CHAINS.set(&(), || tagged_deserialize(bytes))
}

/// Re-export `hex` so generated code can use it without adding a direct dependency.
/// Internal — applications wanting hex utilities should depend on the `hex` crate directly.
#[doc(hidden)]
pub use hex;

/// Re-export `serde_json` so generated code can use it without adding a direct dependency.
/// Internal — applications wanting JSON utilities should depend on `serde_json` directly.
#[doc(hidden)]
pub use serde_json;

/// Re-export `serde` so generated witness adapters can name `serde::Serialize` /
/// `serde::de::DeserializeOwned` (the bounds on a witness's `PrivateState`) without the
/// consuming crate adding a direct dependency. Internal.
#[doc(hidden)]
pub use serde;

#[cfg(test)]
mod tests {
    use super::*;
    use midnight_base_crypto::cost_model::RunningCost;
    use midnight_storage::arena::Sp;

    /// Held in-line, so its key in the charged-key trie is longer than 255
    /// nibbles.
    fn long_cell(fill: u8) -> StateValue<InMemoryDB> {
        StateValue::Cell(Sp::new(AlignedValue::from(vec![fill; 200])))
    }

    #[test]
    fn a_state_that_a_write_left_with_a_short_extension_chain_decodes() {
        let mut state = ContractState::<InMemoryDB>::new(
            long_cell(1),
            Default::default(),
            ContractMaintenanceAuthority::new(),
        );
        // A gc limit of 0 keeps the released key in the trie.
        (state.data, _) = state
            .data
            .update(long_cell(2), |_, _| RunningCost::ZERO, |_| 0);
        let mut bytes = Vec::new();
        tagged_serialize(&state, &mut bytes).unwrap();

        assert!(
            tagged_deserialize::<ContractState<InMemoryDB>>(bytes.as_slice()).is_err(),
            "the strict decoder must refuse the fixture"
        );
        deserialize_contract_state(&bytes).expect("the decode of a node-served state");
    }
}
