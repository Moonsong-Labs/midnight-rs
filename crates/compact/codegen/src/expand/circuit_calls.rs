//! Generate the embedded circuit metadata for on-chain circuit calls.
//!
//! We generate:
//! - `__helpers()`, `__natives()`, `__witnesses()`: the declarations a call
//!   resolves against
//! - `__constructor()`: the constructor that a deploy runs, for a contract
//!   whose constructor the interpreter can run

use proc_macro2::TokenStream;
use quote::{format_ident, quote};

use crate::ir::{Argument, Type};
use crate::types::ContractInfo;

use super::generics::GenericStructs;
use super::helpers::make_ident;
use super::types::{encode_to_aligned_value, type_to_tokens};

/// Emit the contract's declarations as typed constructor functions:
/// `__helpers()`, `__natives()` and `__witnesses()`. The compiler checks the
/// embedding, so the generated call path never parses at run time, and a
/// circuit's body is carried once rather than per call site.
pub(crate) fn emit_circuit_ir_constants(info: &ContractInfo) -> TokenStream {
    let model_imports = model_imports();
    // Every circuit the contract defines, so the async `Circuits` wrappers in
    // `ledger.rs` can hand them to `execute` and the interpreter can
    // resolve a `call` at run time instead of the generator inlining it.
    // Always emitted (empty when none) so callers can unconditionally call
    // `Self::__helpers()`.
    let helpers_ctor = super::emit_ir::circuits(&info.helpers);

    // Native and witness declarations: the interpreter routes a `call` by
    // declaration, and a witness-class native also appends to the private
    // transcript, so both must travel with the contract.
    let natives_ctor = super::emit_ir::natives(&info.natives);
    let witnesses_ctor = super::emit_ir::witnesses(&info.witnesses);
    let constructor_fn = info.runnable_constructor().map(|c| {
        let constructor_ctor = super::emit_ir::circuit(c);
        quote! {
            #[doc(hidden)]
            pub fn __constructor() -> midnight_contract::ir::Circuit {
                #model_imports
                #constructor_ctor
            }
        }
    });

    quote! {
        #[doc(hidden)]
        pub fn __helpers() -> ::std::vec::Vec<midnight_contract::ir::Circuit> {
            #model_imports
            #helpers_ctor
        }
        #[doc(hidden)]
        pub fn __natives() -> ::std::vec::Vec<midnight_contract::ir::Native> {
            #model_imports
            #natives_ctor
        }
        #[doc(hidden)]
        pub fn __witnesses() -> ::std::vec::Vec<midnight_contract::ir::Witness> {
            #model_imports
            #witnesses_ctor
        }
        #constructor_fn
    }
}

/// The alias every embedded constructor is spliced against. A contract with
/// no circuits needs it nowhere, so the import carries its own allow.
pub(crate) fn model_imports() -> TokenStream {
    quote! {
        #[allow(unused_imports)]
        use midnight_contract::ir as __ir;
    }
}

/// Generate a token stream expression that converts `midnight_contract::runtime::Value`
/// (in variable `__val`) to the target Rust type. Used for circuit return
/// values and typed witness arguments.
///
/// `context` is a codegen-time label naming what is being converted (e.g.
/// ``circuit `increment` return value`` or ``witness `secret_key` argument
/// `idx` ``); it is baked into the generated `TypeError` messages so a
/// mismatch names its source instead of just the expected shape.
///
/// The generated expression evaluates to
/// `Result<T, midnight_contract::runtime::InterpreterError>` — the
/// interpreter's output is contract-data dependent, so a mismatch must flow
/// into the caller's error path instead of panicking. Callers `?` it: the
/// witness adapter already returns `InterpreterError`, and the async circuit
/// methods convert via `From<InterpreterError> for ContractError`.
pub(crate) fn value_to_type_conversion(
    ty: &Type,
    context: &str,
    generics: &GenericStructs,
) -> TokenStream {
    match ty {
        Type::Alias { ty: inner, .. } => value_to_type_conversion(inner, context, generics),
        // The interpreter holds a value in more than one form. A literal is an
        // `Integer`, a `BigInteger` or a `Bool`, a ledger read or a struct
        // field is an `AlignedValue`, and a vector or a tuple is a `Tuple`. So
        // encode the value at its type first.
        _ => {
            let model_imports = model_imports();
            let rust_ty = type_to_tokens(ty, generics);
            let ir_ty = super::emit_ir::type_ref(ty);
            let encode_msg = format!("{context}: {{}}");
            let convert_msg = format!("{context}: failed to convert value to {{}}: {{}}");
            quote! {
                {
                    #model_imports
                    midnight_contract::runtime::encode_typed(&__val, &#ir_ty)
                        .map_err(|__e| {
                            midnight_contract::runtime::InterpreterError::TypeError(
                                ::std::format!(#encode_msg, __e)
                            )
                        })
                        .and_then(|__av| {
                            <#rust_ty>::try_from(&*__av.value).map_err(|__e| {
                                midnight_contract::runtime::InterpreterError::TypeError(
                                    ::std::format!(
                                        #convert_msg,
                                        ::core::stringify!(#rust_ty),
                                        __e
                                    )
                                )
                            })
                        })
                }
            }
        }
    }
}

/// The parameter list for `arguments`, one `name: Type` per argument.
pub(super) fn typed_params(arguments: &[Argument], generics: &GenericStructs) -> Vec<TokenStream> {
    arguments
        .iter()
        .map(|arg| {
            let name = make_ident(arg.name.name());
            let ty = type_to_tokens(&arg.ty, generics);
            quote! { #name: #ty }
        })
        .collect()
}

/// Generate the expression to convert a typed Rust argument to
/// `runtime::Value`. Scalars stay as native variants; compound types
/// are encoded via `From<T> for AlignedValue` and wrapped in
/// `Value::AlignedValue(_)`.
pub(crate) fn type_to_value_conversion(
    arg_ident: &proc_macro2::Ident,
    ty: &Type,
    generics: &GenericStructs,
) -> TokenStream {
    match ty {
        Type::Boolean => {
            quote! { midnight_contract::runtime::Value::Bool(#arg_ident) }
        }
        // A `Uint<BITS>` above 128 bits does not convert to a `u128`.
        Type::Unsigned(maxval) if u128::try_from(maxval).is_err() => {
            quote! { midnight_contract::runtime::Value::from(#arg_ident) }
        }
        Type::Unsigned(_) => {
            quote! { midnight_contract::runtime::Value::Integer(u128::from(#arg_ident)) }
        }
        // Vector arguments must be passed as `Value::Tuple` so the
        // interpreter's `index` op can walk into individual elements
        // (used by the unrolled `map`/`fold` lowering). Pre-flattening
        // a `Vector<N, T>` into a single `AlignedValue` would prevent
        // structural indexing — the interpreter would only see opaque
        // atoms with no element boundary.
        //
        // The flatten-to-`AlignedValue` step still happens at the prover
        // boundary via `Value::try_to_aligned_value`, which walks
        // `Value::Tuple` recursively. So the on-chain encoding stays the same,
        // and the off-chain interpreter can index each element.
        Type::Vector { ty: inner, .. } => {
            let elem_ident = format_ident!("__vec_elem");
            let elem_conv = type_to_value_conversion(&elem_ident, inner, generics);
            quote! {
                midnight_contract::runtime::Value::Tuple(
                    ::std::iter::IntoIterator::into_iter(#arg_ident)
                        .map(|#elem_ident| #elem_conv)
                        .collect::<::std::vec::Vec<_>>()
                )
            }
        }
        Type::Alias { ty: inner, .. } => type_to_value_conversion(arg_ident, inner, generics),
        _ => {
            let av = encode_to_aligned_value(&quote! { #arg_ident }, ty, generics);
            quote! { midnight_contract::runtime::Value::AlignedValue(#av) }
        }
    }
}
