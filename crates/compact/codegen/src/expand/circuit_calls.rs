//! Generate the embedded analyzed IR, and the arguments of a circuit call.

use proc_macro2::TokenStream;
use quote::{format_ident, quote};

use crate::ir::{Argument, Type};

use super::generics::GenericStructs;
use super::helpers::make_ident;
use super::types::type_to_tokens;

/// Emit `__ir()`, the contract's analyzed IR. The bindings embed `text`, the
/// artifact as the compiler wrote it, and parse it on the first use.
pub(crate) fn emit_embedded_ir(text: &str) -> TokenStream {
    quote! {
        #[doc(hidden)]
        pub fn __ir() -> &'static midnight_contract::ir::AnalyzedIr {
            static IR: ::std::sync::LazyLock<midnight_contract::ir::AnalyzedIr> =
                ::std::sync::LazyLock::new(|| midnight_contract::ir::parse_embedded(#text));
            &IR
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
pub(crate) fn type_to_value_conversion(arg_ident: &proc_macro2::Ident, ty: &Type) -> TokenStream {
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
            let elem_conv = type_to_value_conversion(&elem_ident, inner);
            quote! {
                midnight_contract::runtime::Value::Tuple(
                    ::std::iter::IntoIterator::into_iter(#arg_ident)
                        .map(|#elem_ident| #elem_conv)
                        .collect::<::std::vec::Vec<_>>()
                )
            }
        }
        Type::Alias { ty: inner, .. } => type_to_value_conversion(arg_ident, inner),
        _ => {
            quote! {
                midnight_contract::runtime::Value::AlignedValue(AlignedValue::from(#arg_ident))
            }
        }
    }
}
