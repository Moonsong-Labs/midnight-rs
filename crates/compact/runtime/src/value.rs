//! The runtime value domain used while interpreting a circuit IR body.

use std::collections::HashMap;

use midnight_typed_state::{AlignedValue, Uint};
use num_bigint::BigUint;

use crate::error::InterpreterError;

/// Runtime value during IR interpretation.
#[derive(Debug, Clone)]
pub enum Value {
    Bool(bool),
    Integer(u128),
    /// An integer above `u128::MAX`: a value of a Compact `Uint` wider than
    /// 128 bits, or an integer literal, which a consumer encodes as a `Field`
    /// or a `Uint`.
    /// `Value::from` a [`BigUint`] gives an [`Integer`](Value::Integer) for a
    /// smaller one.
    BigInteger(BigUint),
    AlignedValue(AlignedValue),
    /// A struct/record with named fields.
    Struct(HashMap<String, Value>),
    /// A tuple/array with indexed elements.
    Tuple(Vec<Value>),
    Void,
}

impl Value {
    /// Convert to an AlignedValue for use as circuit input.
    ///
    /// The type-free encoding: what a value flattens to when no declared
    /// type is in scope.
    ///
    /// `Value::Tuple` is flattened recursively into a concatenated
    /// `AlignedValue` so the prover sees one input value per leaf atom
    /// (matching the FAB encoding the circuit expects for `Vector<N, T>`
    /// arguments).
    ///
    /// A `Value::Struct` has no type-free encoding, so it is an error rather
    /// than a guess. It encodes field-by-field at each field's *declared*
    /// width, which only the type carries: alignment participates in
    /// `AlignedValue` equality and `persistentHash` zero-pads each atom to its
    /// declared width, so inventing a width is a wrong digest. Encode it
    /// through [`crate::compact_types::encode_typed`], which takes the type. A
    /// `Value::BigInteger` above `u128::MAX` is an error for the same reason:
    /// its declared type, a `Field` or a `Uint`, gives its encoding.
    ///
    /// This returns a `Result` so that a struct cannot collapse to the empty
    /// value and make a commitment bind to nothing.
    pub fn try_to_aligned_value(&self) -> Result<AlignedValue, InterpreterError> {
        match self {
            Value::AlignedValue(av) => Ok(av.clone()),
            Value::Integer(n) => Ok(integer_fallback_aligned(*n)),
            Value::BigInteger(n) => u128::try_from(n)
                .map(integer_fallback_aligned)
                .map_err(|_| {
                    InterpreterError::TypeError(format!(
                        "cannot encode the integer {n} without its declared type: the width of a \
                     Uint above 2^128 - 1 comes from its bound"
                    ))
                }),
            Value::Bool(b) => Ok(AlignedValue::from(*b)),
            Value::Void => Ok(AlignedValue::from(())),
            // Recurses, so a struct nested in a tuple is caught rather than
            // silently contributing nothing to the concatenation.
            Value::Tuple(elements) => {
                let parts = elements
                    .iter()
                    .map(Self::try_to_aligned_value)
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(AlignedValue::concat(parts.iter()))
            }
            Value::Struct(_) => Err(InterpreterError::TypeError(
                "cannot encode a struct without its declared type: field widths come from the \
                 struct's declaration"
                    .to_string(),
            )),
        }
    }
}

impl From<BigUint> for Value {
    fn from(n: BigUint) -> Value {
        match u128::try_from(&n) {
            Ok(small) => Value::Integer(small),
            Err(_) => Value::BigInteger(n),
        }
    }
}

impl<const BITS: u32> From<Uint<BITS>> for Value {
    fn from(n: Uint<BITS>) -> Value {
        Value::from(BigUint::from_bytes_be(&n.to_be_bytes()))
    }
}

/// Width-preserving FAB encoding for an integer with no type information.
///
/// FAB atoms are zero-trimmed little-endian bytes (`ValueAtom::normalize` in
/// midnight-base-crypto, and `From<u64>` forwards through `From<u128>`), so
/// the atom bytes are identical for every integer width — only the declared
/// `AlignmentAtom::Bytes { length }` differs. That width is *not* cosmetic:
/// `AlignedValue`'s `Eq`/`Hash` include the alignment (so on-chain `Map` keys
/// of different widths are different keys) and `persistentHash` zero-pads
/// each atom to the declared width (`ValueAtom::binary_repr_unchecked` in
/// midnight-transient-crypto), so `Bytes{8}` and `Bytes{16}` encodings of the
/// same number hash differently.
///
/// Therefore: values that fit `u64` keep the 8-byte alignment, so every
/// existing encoding (witness transcript outputs, circuit-argument
/// flattening, type-less ledger pushes) stays byte-for-byte identical.
/// Values above `u64::MAX` are encoded at the 16-byte width.
fn integer_fallback_aligned(n: u128) -> AlignedValue {
    match u64::try_from(n) {
        Ok(small) => AlignedValue::from(small),
        Err(_) => AlignedValue::from(n),
    }
}
