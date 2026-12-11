use proc_macro2::{Literal, TokenStream};
use quote::quote;

use crate::ir::{Curve, FieldType, Type, uint_byte_width};

use super::generics::{GenericStructs, type_args};
use super::helpers::{Lit, make_ident};

// --- Type mapping ---

/// The most elements of a tuple that base-crypto implements `Aligned` and
/// `TryFrom<&ValueSlice>` for.
pub(crate) const MAX_TUPLE_LEN: usize = 11;

/// The Rust type of `ty`. A struct that `generics` binds generically takes
/// the type arguments of its instantiation.
pub(crate) fn type_to_tokens(ty: &Type, generics: &GenericStructs) -> TokenStream {
    match ty {
        Type::Boolean => quote! { bool },
        Type::Field(FieldType::Base(Curve::Secp256k1)) => {
            quote! { midnight_contract::runtime::Secp256k1Base }
        }
        Type::Field(FieldType::Scalar(Curve::Secp256k1)) => {
            quote! { midnight_contract::runtime::Secp256k1Scalar }
        }
        Type::Field(FieldType::Base(Curve::Secp256r1)) => {
            quote! { midnight_contract::runtime::Secp256r1Base }
        }
        Type::Field(FieldType::Scalar(Curve::Secp256r1)) => {
            quote! { midnight_contract::runtime::Secp256r1Scalar }
        }
        Type::Field(FieldType::Base(Curve::Curve25519)) => {
            quote! { midnight_contract::runtime::Curve25519Base }
        }
        Type::Field(FieldType::Scalar(Curve::Curve25519)) => {
            quote! { midnight_contract::runtime::Curve25519Scalar }
        }
        Type::Field(
            FieldType::Native | FieldType::Base(Curve::Jubjub) | FieldType::Scalar(Curve::Jubjub),
        ) => quote! { TransientFr },
        Type::Unsigned(maxval) => uint_tokens(maxval),
        Type::Bytes(length) => {
            let length = Lit(*length as usize);
            quote! { Bytes<#length> }
        }
        Type::Vector {
            len: length,
            ty: inner,
        } => {
            // `Vector<N, T>` maps to the `Vector` newtype rather than a bare
            // `[T; N]`, because a ledger struct field needs FAB trait impls the
            // orphan rule forbids on a raw array. See `midnight_typed_state::Vector`.
            let inner_ty = type_to_tokens(inner, generics);
            let length = Lit(*length as usize);
            quote! { Vector<#length, #inner_ty> }
        }
        Type::Tuple(types) if types.len() > MAX_TUPLE_LEN => {
            let msg = format!(
                "the bindings decode a Compact tuple of at most {MAX_TUPLE_LEN} elements, and a \
                 tuple in this contract has {}. Declare a struct instead",
                types.len()
            );
            quote! { compile_error!(#msg) }
        }
        Type::Tuple(types) if types.is_empty() => quote! { () },
        Type::Tuple(types) if types.len() == 1 => {
            let t = type_to_tokens(&types[0], generics);
            quote! { (#t,) }
        }
        Type::Tuple(types) => {
            let inner: Vec<_> = types.iter().map(|t| type_to_tokens(t, generics)).collect();
            quote! { (#(#inner),*) }
        }
        Type::Struct { name, fields } if is_merkle_tree_digest(name, fields) => {
            quote! { MerkleTreeDigest }
        }
        Type::Struct { name, fields } => {
            if let Some(library) = library_struct(name, fields) {
                return library_struct_tokens(library, generics);
            }
            let ident = make_ident(name);
            let Some(declaration) = generics.declaration(name) else {
                return quote! { #ident };
            };
            match type_args(declaration, fields, generics) {
                Some(args) => {
                    let args = args.into_iter().map(|t| type_to_tokens(t, generics));
                    quote! { #ident<#(#args),*> }
                }
                None => {
                    let msg = format!(
                        "the Compact struct `{name}` has an instantiation whose fields do not \
                         match its declaration"
                    );
                    quote! { compile_error!(#msg) }
                }
            }
        }
        Type::Enum { name, .. } => {
            let ident = make_ident(name);
            quote! { #ident }
        }
        Type::Alias { ty: inner, .. } => type_to_tokens(inner, generics),
        // The runtime's EC values carry the wire spelling the generated
        // bindings already used for a Jubjub point.
        Type::Point(Curve::Jubjub) => opaque_tokens("JubjubPoint"),
        Type::Point(Curve::Secp256k1) => quote! { midnight_contract::runtime::Secp256k1Point },
        Type::Point(Curve::Secp256r1) => quote! { midnight_contract::runtime::Secp256r1Point },
        Type::Point(Curve::Curve25519) => quote! { midnight_contract::runtime::Curve25519Point },
        Type::Opaque(name) => opaque_tokens(name),
        Type::Contract { .. } => type_to_tokens(&Type::contract_address(), generics),
        // Only the field of a struct declaration holds a type parameter.
        Type::TypeVar(name) => {
            let ident = make_ident(name);
            quote! { #ident }
        }
        // `artifact::check_type` refuses each in a value position, and the
        // accessor of a map of maps names the inner map's types instead.
        Type::Adt { .. } | Type::Unknown => {
            quote! { Vec<u8> }
        }
    }
}

/// The Rust type of a `Uint` whose largest value is `maxval`, at the byte
/// width that the compiler gives it: the primitive of that width, or
/// `Uint<BITS>` for a width that no primitive has.
///
/// A `maxval` above `u128::MAX` gives a compile error, because the
/// interpreter holds an integer in a `u128`.
pub(crate) fn uint_tokens(maxval: &num_bigint::BigUint) -> TokenStream {
    if u128::try_from(maxval).is_err() {
        let msg = format!(
            "the Compact type Uint<0..{}> is wider than 128 bits, and the SDK holds a Uint in a u128",
            maxval + 1u32
        );
        return quote! { compile_error!(#msg) };
    }
    match uint_byte_width(maxval) {
        1 => quote! { u8 },
        2 => quote! { u16 },
        4 => quote! { u32 },
        8 => quote! { u64 },
        16 => quote! { u128 },
        _ => {
            let bits = Literal::u64_unsuffixed(maxval.bits());
            quote! { Uint<#bits> }
        }
    }
}

/// A standard-library struct that binds to a generic `compact_runtime` type,
/// with the types of its parameters.
pub(crate) enum LibraryStruct<'t> {
    Maybe(&'t Type),
    Either(&'t Type, &'t Type),
    MerkleTreePathEntry,
    MerkleTreePath { depth: u64, leaf: &'t Type },
}

/// The standard-library struct that a struct is, or `None` for any other
/// struct.
///
/// The shape decides, because the analyzed IR names a struct but gives no
/// type arguments for it.
pub(crate) fn library_struct<'t>(
    name: &str,
    fields: &'t [(String, Type)],
) -> Option<LibraryStruct<'t>> {
    match (name, fields) {
        ("Maybe", [(is_some, Type::Boolean), (value, t)])
            if is_some == "is_some" && value == "value" =>
        {
            Some(LibraryStruct::Maybe(t))
        }
        ("Either", [(is_left, Type::Boolean), (left, a), (right, b)])
            if is_left == "is_left" && left == "left" && right == "right" =>
        {
            Some(LibraryStruct::Either(a, b))
        }
        (
            "MerkleTreePathEntry",
            [
                (sibling, Type::Struct { name, fields }),
                (goes_left, Type::Boolean),
            ],
        ) if sibling == "sibling"
            && goes_left == "goes_left"
            && is_merkle_tree_digest(name, fields) =>
        {
            Some(LibraryStruct::MerkleTreePathEntry)
        }
        ("MerkleTreePath", [(leaf, t), (path, Type::Vector { len, ty: entry })])
            if leaf == "leaf"
                && path == "path"
                && matches!(
                    entry.as_ref(),
                    Type::Struct { name, fields }
                        if name == "MerkleTreePathEntry" && library_struct(name, fields).is_some()
                ) =>
        {
            Some(LibraryStruct::MerkleTreePath {
                depth: *len,
                leaf: t,
            })
        }
        _ => None,
    }
}

/// The `compact_runtime` type that `library` binds to.
fn library_struct_tokens(library: LibraryStruct, generics: &GenericStructs) -> TokenStream {
    match library {
        LibraryStruct::Maybe(t) => {
            let t = type_to_tokens(t, generics);
            quote! { midnight_contract::runtime::Maybe<#t> }
        }
        LibraryStruct::Either(a, b) => {
            let (a, b) = (type_to_tokens(a, generics), type_to_tokens(b, generics));
            quote! { midnight_contract::runtime::Either<#a, #b> }
        }
        LibraryStruct::MerkleTreePathEntry => {
            quote! { midnight_contract::runtime::MerkleTreePathEntry }
        }
        LibraryStruct::MerkleTreePath { depth, leaf } => {
            let depth = Lit(depth as usize);
            let t = type_to_tokens(leaf, generics);
            quote! { midnight_contract::runtime::MerkleTreePath<#depth, #t> }
        }
    }
}

/// Whether a struct is the standard library's `MerkleTreeDigest`, which binds
/// to the ledger's `MerkleTreeDigest`.
pub(crate) fn is_merkle_tree_digest(name: &str, fields: &[(String, Type)]) -> bool {
    name == "MerkleTreeDigest"
        && matches!(fields, [(field, Type::Field(FieldType::Native))] if field == "field")
}

// --- Opaque type mapping ---

pub(crate) fn opaque_tokens(ts_type: &str) -> TokenStream {
    match ts_type {
        "JubjubPoint" => quote! { EmbeddedGroupAffine },
        "Scalar<BLS12-381>" => quote! { TransientFr },
        _ => quote! { Vec<u8> },
    }
}

// --- Encode helper ---

/// Generate a `TokenStream` that evaluates to an `AlignedValue` built from
/// an expression of the given [`Type`]. Used by the per-struct
/// `impl From<T> for AlignedValue` codegen and by the per-circuit method
/// codegen when threading typed arguments into the `Contract` call methods.
///
/// Field/element order MUST match `alignment_expr`, because
/// `Aligned::alignment()` for a compound type is `Alignment::concat` of the
/// per-field alignments in the same order. The encoded value must fit the
/// declared alignment for the prover to accept it.
pub(crate) fn encode_to_aligned_value(
    expr: &TokenStream,
    ty: &Type,
    generics: &GenericStructs,
) -> TokenStream {
    match ty {
        // Field by field, as a generated struct encodes. The generic type's
        // own conversion needs a conversion into `AlignedValue` for each
        // field, which a vector or a tuple of generated types lacks.
        Type::Struct { name, fields }
            if library_struct(name, fields).is_some() || generics.declaration(name).is_some() =>
        {
            let parts = fields.iter().map(|(field, field_ty)| {
                let field = make_ident(field);
                encode_to_aligned_value(&quote! { __lib.#field }, field_ty, generics)
            });
            quote! {
                {
                    let __lib = #expr;
                    AlignedValue::concat([#(&#parts),*])
                }
            }
        }
        Type::Boolean
        | Type::Unsigned(_)
        | Type::Field(_)
        | Type::Bytes(_)
        | Type::Struct { .. }
        | Type::Enum { .. } => {
            quote! { AlignedValue::from(#expr) }
        }
        // Every opaque type encodes as a single `Compress`-aligned atom holding
        // its bytes, matching the Compact runtime's `CompactTypeOpaqueString` /
        // `CompactTypeOpaqueUint8Array`. `JubjubPoint` and `Scalar<BLS12-381>`
        // map to their own Rust types; everything else maps to `Vec<u8>`, whose
        // `Aligned` impl is that same single `Compress` atom. So one conversion
        // covers all of them.
        Type::Opaque(_) | Type::Point(_) => quote! { AlignedValue::from(#expr) },
        // A generic struct bounds each type parameter by `Into<AlignedValue>`.
        Type::TypeVar(_) => quote! { ::core::convert::Into::<AlignedValue>::into(#expr) },
        Type::Alias { ty: inner, .. } => encode_to_aligned_value(expr, inner, generics),
        Type::Contract { .. } => encode_to_aligned_value(expr, &Type::contract_address(), generics),
        Type::Vector { ty: inner, .. } => {
            // Iterate the array/slice and concat per-element AlignedValues.
            let elem_enc = encode_to_aligned_value(&quote! { __elem }, inner, generics);
            quote! {
                {
                    let __elems: ::std::vec::Vec<AlignedValue> = (#expr)
                        .into_iter()
                        .map(|__elem| #elem_enc)
                        .collect();
                    AlignedValue::concat(__elems.iter())
                }
            }
        }
        Type::Tuple(types) => {
            if types.is_empty() {
                return quote! { AlignedValue::from(()) };
            }
            let idents: Vec<_> = (0..types.len())
                .map(|i| {
                    proc_macro2::Ident::new(&format!("__t{i}"), proc_macro2::Span::call_site())
                })
                .collect();
            let parts: Vec<_> = idents
                .iter()
                .zip(types.iter())
                .map(|(id, t)| encode_to_aligned_value(&quote! { #id }, t, generics))
                .collect();
            quote! {
                {
                    let (#(#idents,)*) = #expr;
                    let __parts: ::std::vec::Vec<AlignedValue> = vec![#(#parts),*];
                    AlignedValue::concat(__parts.iter())
                }
            }
        }
        // `artifact::check_type` rejects an ADT at load. `Unknown` has no
        // value to encode.
        Type::Adt { .. } | Type::Unknown => {
            quote! { AlignedValue::from(()) }
        }
    }
}

// --- Alignment helper ---

/// Generates a `TokenStream` for the `Alignment` expression of a given type.
/// Used by `Aligned` impls for structs.
pub(crate) fn alignment_expr(ty: &Type, generics: &GenericStructs) -> TokenStream {
    let rust_type = type_to_tokens(ty, generics);
    quote! { <#rust_type as Aligned>::alignment() }
}
