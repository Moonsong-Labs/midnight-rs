//! The raw serialized form of a Compact value: the bytes that the standard
//! library's `serialize` puts after its version, and that an event carries as
//! its payload.
//!
//! The form has no tags and no lengths. An integer takes the fewest bytes that
//! hold its bound, a field element takes 32 bytes, both little-endian, and
//! `Bytes<n>` takes its `n` bytes. The parts of a vector, a tuple or a struct
//! follow each other.
//!
//! It matches the `serializeRaw` and `deserializeRaw` of the type descriptors
//! in the TS runtime's `compact-types.ts`.

use compact_analyzed_ir::{Curve, FieldType, Type, uint_byte_width};
use midnight_base_crypto::fab::{self, ValueAtom};
use midnight_transient_crypto::curve::{EmbeddedFr, Fr};
use midnight_typed_state::AlignedValue;
use num_bigint::BigUint;

use crate::compact_types::{bytes_aligned_value, encode_typed, ir_length};
use crate::error::InterpreterError;
use crate::foreign::ForeignField;
use crate::value::Value;

/// The size of a serialized field element, native or foreign.
const FIELD_LEN: usize = 32;

/// The size of a serialized integer whose largest value is `maxval`.
///
/// A zero bound takes no byte, where the ledger encoding takes one (see
/// `uint_byte_width`).
fn uint_len(maxval: &BigUint) -> usize {
    (maxval.bits() as usize).div_ceil(8)
}

/// The largest index of an enum with these variants.
fn enum_maxval(variants: &[String]) -> BigUint {
    BigUint::from(variants.len().saturating_sub(1))
}

fn not_serializable(ty: &Type) -> InterpreterError {
    InterpreterError::TypeError(format!("{ty:?} is not a serializable type"))
}

/// The raw bytes of `value`, a value of type `ty`.
///
/// # Errors
///
/// [`InterpreterError::TypeError`] if `value` does not encode at `ty`, or if
/// `ty` holds a type with no serialized form, such as a curve point or an
/// opaque type.
pub fn serialize_raw(value: &Value, ty: &Type) -> Result<Vec<u8>, InterpreterError> {
    let encoded = encode_typed(value, ty)?;
    let mut bytes = Vec::new();
    write(ty, &mut encoded.value.0.as_slice(), &mut bytes)?;
    Ok(bytes)
}

/// Append the bytes of a `ty`, which the first of the `atoms` hold, to `out`.
/// `atoms` keeps the atoms after them.
fn write(ty: &Type, atoms: &mut &[ValueAtom], out: &mut Vec<u8>) -> Result<(), InterpreterError> {
    let mut take = |count: usize| {
        let (taken, rest) = atoms.split_at_checked(count).ok_or_else(|| {
            InterpreterError::TypeError(format!("a value has too few atoms for the type {ty:?}"))
        })?;
        *atoms = rest;
        Ok::<_, InterpreterError>(taken)
    };
    let len = match ty {
        Type::Boolean => 1,
        Type::Unsigned(maxval) => uint_len(maxval),
        Type::Enum { variants, .. } => uint_len(&enum_maxval(variants)),
        Type::Bytes(len) => ir_length(*len)?,
        Type::Field(field) => {
            if let Some(foreign) = ForeignField::of(field) {
                let alignment = foreign.alignment();
                let element = AlignedValue {
                    value: fab::Value(take(alignment.0.len())?.to_vec()),
                    alignment,
                };
                out.extend(foreign.to_le_bytes(&Value::AlignedValue(element))?);
                return Ok(());
            }
            FIELD_LEN
        }
        Type::Alias { ty, .. } => return write(ty, atoms, out),
        Type::Vector { len, ty } => return (0..*len).try_for_each(|_| write(ty, atoms, out)),
        Type::Tuple(types) => return types.iter().try_for_each(|t| write(t, atoms, out)),
        Type::Struct { fields, .. } => {
            return fields.iter().try_for_each(|(_, t)| write(t, atoms, out));
        }
        Type::Point(_)
        | Type::Opaque(_)
        | Type::Contract { .. }
        | Type::Adt { .. }
        | Type::TypeVar(_)
        | Type::Unknown => return Err(not_serializable(ty)),
    };
    // An atom holds its bytes without the zeros at the end.
    let end = out.len() + len;
    out.extend(&take(1)?[0].0);
    out.resize(end, 0);
    Ok(())
}

/// The value of type `ty` that the start of `bytes` holds in the raw form. It
/// ignores the bytes after that value.
///
/// # Errors
///
/// [`InterpreterError::TypeError`] if a part of the bytes is outside its type,
/// if `bytes` is too short, or if `ty` holds a type with no serialized form.
/// An element of a field other than `Field` is never outside its type, because
/// it reads modulo the order of its field.
pub fn deserialize_raw(mut bytes: &[u8], ty: &Type) -> Result<Value, InterpreterError> {
    read(ty, &mut bytes).map(Value::AlignedValue)
}

/// Read a `ty` from the start of `bytes`, which keeps the bytes after it.
fn read(ty: &Type, bytes: &mut &[u8]) -> Result<AlignedValue, InterpreterError> {
    let mut take = |len: usize| {
        let (taken, rest) = bytes.split_at_checked(len).ok_or_else(|| {
            InterpreterError::TypeError(format!("too few bytes for a value of type {ty:?}"))
        })?;
        *bytes = rest;
        Ok::<_, InterpreterError>(taken)
    };
    let out_of_range = |expected: String, n: BigUint| {
        InterpreterError::TypeError(format!("expected {expected}, got {n}"))
    };
    let mut uint = |expected: String, maxval: &BigUint| {
        let n = BigUint::from_bytes_le(take(uint_len(maxval))?);
        if n > *maxval {
            return Err(out_of_range(expected, n));
        }
        bytes_aligned_value(n.to_bytes_le(), uint_byte_width(maxval))
    };
    match ty {
        Type::Boolean => uint("Boolean".to_string(), &BigUint::from(1u8)),
        Type::Unsigned(maxval) => uint(format!("UnsignedInteger[<={maxval}]"), maxval),
        Type::Enum { variants, .. } => {
            let maxval = enum_maxval(variants);
            uint(format!("Enum[<={maxval}]"), &maxval)
        }
        Type::Bytes(len) => {
            let len = ir_length(*len)?;
            bytes_aligned_value(take(len)?.to_vec(), len)
        }
        Type::Field(field) => {
            let bytes = take(FIELD_LEN)?;
            if let Some(foreign) = ForeignField::of(field) {
                return encode_typed(&foreign.from_le_bytes(bytes), ty);
            }
            let element = match field {
                FieldType::Scalar(Curve::Jubjub) => EmbeddedFr::from_le_bytes_wide(bytes)
                    .and_then(|scalar| Fr::try_from(scalar).ok()),
                _ => Fr::from_le_bytes(bytes),
            };
            element
                .map(AlignedValue::from)
                .ok_or_else(|| out_of_range("Field".to_string(), BigUint::from_bytes_le(bytes)))
        }
        Type::Alias { ty, .. } => read(ty, bytes),
        Type::Vector { len, ty } => concat((0..*len).map(|_| read(ty, bytes))),
        Type::Tuple(types) => concat(types.iter().map(|t| read(t, bytes))),
        Type::Struct { fields, .. } => concat(fields.iter().map(|(_, t)| read(t, bytes))),
        Type::Point(_)
        | Type::Opaque(_)
        | Type::Contract { .. }
        | Type::Adt { .. }
        | Type::TypeVar(_)
        | Type::Unknown => Err(not_serializable(ty)),
    }
}

fn concat(
    parts: impl Iterator<Item = Result<AlignedValue, InterpreterError>>,
) -> Result<AlignedValue, InterpreterError> {
    let parts = parts.collect::<Result<Vec<_>, _>>()?;
    Ok(AlignedValue::concat(&parts))
}
