//! Conversions at the types of a contract's analyzed IR, for the bindings that
//! `contract!` generates.

use compact_analyzed_ir::{AdtArg, AnalyzedIr, Circuit, Type, Witness};
use midnight_typed_state::{AlignedValue, InvalidBuiltinDecode, ValueSlice};

use crate::compact_types::{default_aligned, encode_typed};
use crate::error::InterpreterError;
use crate::value::Value;

/// Decode `value`, a result of `circuit`, into the Rust type `T` of the
/// circuit's result.
///
/// # Errors
///
/// [`InterpreterError::TypeError`], which names the circuit, when `value` is no
/// value of the result type, or when `T` does not decode it.
pub fn circuit_result<T>(circuit: &Circuit, value: &Value) -> Result<T, InterpreterError>
where
    T: for<'a> TryFrom<&'a ValueSlice, Error = InvalidBuiltinDecode>,
{
    decode(value, &circuit.result_type).map_err(|e| {
        let name = circuit.name.name();
        InterpreterError::TypeError(format!("circuit `{name}` return value: {e}"))
    })
}

/// Decode argument `index` of a call to `witness` into the Rust type `T` of
/// that argument. `args` are all the arguments of the call.
///
/// # Errors
///
/// [`InterpreterError::Witness`] when the call has no such argument.
/// [`InterpreterError::TypeError`], which names the witness and the argument,
/// when the argument is no value of its declared type, or when `T` does not
/// decode it.
pub fn witness_argument<T>(
    witness: &Witness,
    args: &[Value],
    index: usize,
) -> Result<T, InterpreterError>
where
    T: for<'a> TryFrom<&'a ValueSlice, Error = InvalidBuiltinDecode>,
{
    let name = witness.name.name();
    let (Some(argument), Some(value)) = (witness.arguments.get(index), args.get(index)) else {
        return Err(InterpreterError::Witness(format!(
            "{name}: missing argument {index}"
        )));
    };
    decode(value, &argument.ty).map_err(|e| {
        let argument = argument.name.name();
        InterpreterError::TypeError(format!("witness `{name}` argument `{argument}`: {e}"))
    })
}

/// The value that the ledger cell at the state index path `path` holds before
/// anything writes it.
///
/// # Panics
///
/// When the ledger of `ir` declares no cell at `path`, and as
/// [`default_aligned`] does.
pub fn default_cell(ir: &AnalyzedIr, path: &[usize]) -> AlignedValue {
    let fields = ir.ledger().map_or(&[][..], |ledger| &ledger.fields);
    let ty = fields
        .iter()
        .find(|binding| {
            binding
                .path
                .iter()
                .copied()
                .eq(path.iter().map(|&i| i as u64))
        })
        .and_then(|binding| match binding.ty.resolved() {
            Type::Adt { name, args } if name == "__compact_Cell" => args.first(),
            _ => None,
        });
    match ty {
        Some(AdtArg::Type(ty)) => default_aligned(ty),
        _ => panic!("the ledger declares no cell at {path:?}"),
    }
}

/// Decode `value`, a value of the type `ty`, into the Rust type `T` of `ty`.
fn decode<T>(value: &Value, ty: &Type) -> Result<T, InterpreterError>
where
    T: for<'a> TryFrom<&'a ValueSlice, Error = InvalidBuiltinDecode>,
{
    // The interpreter holds a value in more than one form. A literal is an
    // `Integer`, a `BigInteger` or a `Bool`, a ledger read or a struct field is
    // an `AlignedValue`, and a vector or a tuple is a `Tuple`. So encode the
    // value at its type first.
    let encoded = encode_typed(value, ty)?;
    T::try_from(&encoded.value).map_err(|e| {
        let target = std::any::type_name::<T>();
        InterpreterError::TypeError(format!("failed to convert value to {target}: {e}"))
    })
}
