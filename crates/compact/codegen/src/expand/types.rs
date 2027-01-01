use proc_macro2::{Literal, TokenStream};
use quote::quote;

use crate::ir::{Curve, FieldType, Type, uint_byte_width};

use super::data_types::refuse_shared_type;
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
        Type::Struct { name, fields } => {
            if let Some(library) = library_struct(name, fields) {
                return library_struct_tokens(library, generics);
            }
            let path = declared_type(name);
            let Some(declaration) = generics.declaration(name) else {
                return path;
            };
            match type_args(declaration, fields, generics) {
                Some(args) => {
                    let args = args.into_iter().map(|t| type_to_tokens(t, generics));
                    quote! { #path<#(#args),*> }
                }
                None => refuse_shared_type(name),
            }
        }
        Type::Enum { name, .. } => declared_type(name),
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
        // accessor of a map of ADTs names the inner ADT's accessor instead.
        Type::Adt { .. } | Type::Unknown => {
            quote! { ::std::vec::Vec<u8> }
        }
    }
}

/// The path of the Rust type that the bindings declare for the Compact struct
/// or enum `name`.
///
/// `compact_types` holds the contract's types and nothing else, so a Compact
/// name such as `Contract` or `P` cannot clash with a generated item or a
/// type parameter.
pub(crate) fn declared_type(name: &str) -> TokenStream {
    let ident = make_ident(name);
    quote! { compact_types::#ident }
}

/// The Rust type of a `Uint` whose largest value is `maxval`, at the byte
/// width that the compiler gives it: the primitive of that width, or
/// `Uint<BITS>` for a width that no primitive has, which includes each width
/// above 16 bytes.
pub(crate) fn uint_tokens(maxval: &num_bigint::BigUint) -> TokenStream {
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

/// Goes before the name of each standard-library struct that binds to a
/// runtime type. No Compact name holds a `.`.
pub(crate) const LIBRARY: &str = "CompactStandardLibrary.";

/// A standard-library struct that binds to a runtime type, with the types of
/// its parameters.
pub(crate) enum LibraryStruct<'t> {
    Maybe(&'t Type),
    Either(&'t Type, &'t Type),
    /// Binds to the ledger's `MerkleTreeDigest`.
    MerkleTreeDigest,
    MerkleTreePathEntry,
    MerkleTreePath {
        depth: u64,
        leaf: &'t Type,
    },
}

/// The standard-library struct that a struct of the loaded contract is, or
/// `None` for a struct of the contract.
///
/// Only the name decides. A struct of the contract can take the shape of a
/// library struct from its type arguments, such as `Maybe<Boolean, Field>` of
/// `struct Maybe<A, B> { is_some: A, value: B }`.
pub(crate) fn library_struct<'t>(
    name: &str,
    fields: &'t [(String, Type)],
) -> Option<LibraryStruct<'t>> {
    library_shape(name.strip_prefix(LIBRARY)?, fields)
}

/// The standard-library struct that has the name `name` and the shape of
/// `fields`.
///
/// The shape decides, because the analyzed IR names a struct but gives no
/// type arguments for it.
pub(crate) fn library_shape<'t>(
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
        ("MerkleTreeDigest", [(field, Type::Field(FieldType::Native))]) if field == "field" => {
            Some(LibraryStruct::MerkleTreeDigest)
        }
        ("MerkleTreePathEntry", [(sibling, digest), (goes_left, Type::Boolean)])
            if sibling == "sibling"
                && goes_left == "goes_left"
                && matches!(shape_of(digest), Some(LibraryStruct::MerkleTreeDigest)) =>
        {
            Some(LibraryStruct::MerkleTreePathEntry)
        }
        ("MerkleTreePath", [(leaf, t), (path, Type::Vector { len, ty: entry })])
            if leaf == "leaf"
                && path == "path"
                && matches!(shape_of(entry), Some(LibraryStruct::MerkleTreePathEntry)) =>
        {
            Some(LibraryStruct::MerkleTreePath {
                depth: *len,
                leaf: t,
            })
        }
        _ => None,
    }
}

/// The [`library_shape`] of a type inside a library struct, before and after
/// the load puts [`LIBRARY`] before its name.
fn shape_of(ty: &Type) -> Option<LibraryStruct<'_>> {
    let Type::Struct { name, fields } = ty else {
        return None;
    };
    library_shape(name.strip_prefix(LIBRARY).unwrap_or(name), fields)
}

/// The runtime type that `library` binds to.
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
        LibraryStruct::MerkleTreeDigest => quote! { MerkleTreeDigest },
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

// --- Opaque type mapping ---

pub(crate) fn opaque_tokens(ts_type: &str) -> TokenStream {
    match ts_type {
        "JubjubPoint" => quote! { EmbeddedGroupAffine },
        "Scalar<BLS12-381>" => quote! { TransientFr },
        _ => quote! { ::std::vec::Vec<u8> },
    }
}

// --- Alignment helper ---

/// Generates a `TokenStream` for the `Alignment` expression of a given type.
/// Used by `Aligned` impls for structs.
pub(crate) fn alignment_expr(ty: &Type, generics: &GenericStructs) -> TokenStream {
    let rust_type = type_to_tokens(ty, generics);
    quote! { <#rust_type as Aligned>::alignment() }
}
