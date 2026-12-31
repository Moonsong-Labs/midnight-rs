use std::collections::HashMap;

use proc_macro2::{Ident, Literal, TokenStream};
use quote::quote;

use crate::ir::{AdtArg, Type};
use crate::types::{ContractInfo, StorageKind};

use super::generics::{GenericStructs, type_params};
use super::helpers::{make_ident, refuse_shared_names, to_pascal_case};
use super::types::{
    MAX_TUPLE_LEN, alignment_expr, declared_type, is_merkle_tree_digest, library_struct,
    type_to_tokens,
};

/// The items that the bindings declare for the contract's structs and enums.
#[derive(Default)]
struct Items {
    /// The definitions, which go in the `compact_types` module.
    definitions: Vec<TokenStream>,
    /// The trait impls and the compile errors. They stay next to the runtime
    /// imports that they use, where no Compact name can shadow an import.
    impls: Vec<TokenStream>,
}

pub(crate) fn emit_data_types(
    info: &ContractInfo,
    generics: &GenericStructs,
    emitted: &mut HashMap<String, Type>,
) -> TokenStream {
    let mut items = Items::default();
    for type_node in named_types(info) {
        collect_types(type_node, generics, emitted, &mut items, true);
    }

    // Generated code never names a tree's element type, so it comes last and
    // only adds a struct that no other position declared.
    let tree_elements = info.ledger.iter().filter(|field| is_tree(field.storage));
    for type_node in tree_elements.filter_map(|field| field.element_type.as_ref()) {
        collect_types(type_node, generics, emitted, &mut items, false);
    }

    let Items { definitions, impls } = items;
    let module = (!definitions.is_empty()).then(|| {
        quote! {
            #[doc(hidden)]
            pub mod compact_types {
                #[allow(unused_imports)]
                use super::*;

                #(#definitions)*
            }
            #[doc(inline)]
            #[allow(unused_imports)]
            pub use compact_types::*;
        }
    });
    quote! {
        #module
        #(#impls)*
    }
}

/// The types that generated code names, in the order that the bindings
/// declare them: the types of the ledger fields other than trees, the
/// arguments and the result of each circuit, the arguments of the
/// constructor, and the arguments and the result of each witness.
pub(super) fn named_types(info: &ContractInfo) -> Vec<&Type> {
    let ledger = info
        .ledger
        .iter()
        .filter(|field| !is_tree(field.storage))
        .flat_map(|field| [&field.element_type, &field.key, &field.value])
        .flatten();
    let circuits = info.circuits.iter().flat_map(|circuit| {
        let arguments = circuit.arguments().iter().map(|arg| &arg.ty);
        arguments.chain([circuit.result_type()])
    });
    // The generated `with_constructor_args` takes these types.
    let constructor = info
        .runnable_constructor()
        .into_iter()
        .flat_map(|c| &c.arguments)
        .map(|arg| &arg.ty);
    let witnesses = info.witnesses.iter().flat_map(|witness| {
        let arguments = witness.arguments.iter().map(|arg| &arg.ty);
        arguments.chain([&witness.result_type])
    });
    ledger
        .chain(circuits)
        .chain(constructor)
        .chain(witnesses)
        .collect()
}

fn is_tree(storage: StorageKind) -> bool {
    matches!(
        storage,
        StorageKind::MerkleTree | StorageKind::HistoricMerkleTree
    )
}

/// Collect the struct and enum definitions that `node` needs.
///
/// A struct that `generics` binds generically gets one generic Rust struct.
/// Any other Rust name serves one Rust type, and `emitted` holds the first
/// Compact type of each. With `refuse_collisions`, another type of the same
/// name is a compile error.
fn collect_types(
    node: &Type,
    generics: &GenericStructs,
    emitted: &mut HashMap<String, Type>,
    items: &mut Items,
    refuse_collisions: bool,
) {
    match node {
        Type::Struct { name, fields } if is_merkle_tree_digest(name, fields) => {}
        Type::Struct { name, fields } => {
            if library_struct(name, fields).is_some() {
                for (_, field_ty) in fields {
                    collect_types(field_ty, generics, emitted, items, refuse_collisions);
                }
                return;
            }
            let rust_name = generics.rust_name(name, node);
            if let Some(declaration) = generics.declaration(rust_name) {
                // Each instantiation can hold other types.
                let first = emitted
                    .insert(rust_name.to_string(), node.clone())
                    .is_none();
                for (_, field_ty) in fields {
                    collect_types(field_ty, generics, emitted, items, refuse_collisions);
                }
                if first {
                    let params = type_params(&declaration, generics);
                    emit_struct_items(rust_name, &params, declaration.fields(), generics, items);
                }
                return;
            }
            match emitted.get(rust_name) {
                Some(Type::Struct {
                    fields: first_fields,
                    ..
                }) if rust_fields(first_fields, generics) == rust_fields(fields, generics) => {
                    // The same Rust fields can still hold structs that differ.
                    for (_, field_ty) in fields {
                        collect_types(field_ty, generics, emitted, items, refuse_collisions);
                    }
                }
                Some(_) if refuse_collisions => items.impls.push(refuse_shared_type(rust_name)),
                Some(_) => {}
                None => {
                    emitted.insert(rust_name.to_string(), node.clone());
                    for (_, field_ty) in fields {
                        collect_types(field_ty, generics, emitted, items, refuse_collisions);
                    }
                    emit_struct_items(rust_name, &[], fields, generics, items);
                    if is_zswap_coin_public_key(name, fields) {
                        items
                            .impls
                            .push(emit_coin_public_key_from(&declared_type(rust_name)));
                    }
                }
            }
        }
        Type::Enum { name, variants } => {
            let rust_name = generics.rust_name(name, node);
            match emitted.get(rust_name) {
                Some(first) if first == node => {}
                Some(_) if refuse_collisions => items.impls.push(refuse_shared_type(rust_name)),
                Some(_) => {}
                None => {
                    emitted.insert(rust_name.to_string(), node.clone());
                    let path = declared_type(rust_name);
                    items
                        .definitions
                        .push(emit_enum(&make_ident(rust_name), variants));
                    items.impls.extend([
                        refuse_shared_names(
                            &format!("variants of the enum `{rust_name}`"),
                            variants.iter().map(String::as_str),
                            |variant| variant_ident(variant).to_string(),
                        ),
                        emit_enum_aligned(&path),
                        emit_enum_try_from_value_slice(&path, rust_name, variants),
                        emit_enum_into_value(&path),
                    ]);
                }
            }
        }
        Type::Alias { ty: inner, .. } | Type::Vector { ty: inner, .. } => {
            collect_types(inner, generics, emitted, items, refuse_collisions);
        }
        Type::Tuple(types) => {
            for t in types {
                collect_types(t, generics, emitted, items, refuse_collisions);
            }
        }
        Type::Contract { .. } => collect_types(
            &Type::contract_address(),
            generics,
            emitted,
            items,
            refuse_collisions,
        ),
        // Leaf types that map directly to built-in or runtime Rust types --
        // no user-defined type definitions need to be emitted for these.
        Type::Boolean
        | Type::Field(_)
        | Type::Unsigned(_)
        | Type::Point(_)
        | Type::Bytes(_)
        | Type::Opaque(_) => {}
        // The accessor of a map of ADTs names the type arguments of the inner
        // ADT.
        Type::Adt { args, .. } => {
            for arg in args {
                if let AdtArg::Type(t) = arg {
                    collect_types(t, generics, emitted, items, refuse_collisions);
                }
            }
        }
        // Rejected at load by `artifact::check_type`; unreachable here.
        Type::TypeVar(_) | Type::Unknown => {}
    }
}

/// The compile error for two Compact types with the Rust name `name`, as an item
/// or as a type.
pub(super) fn refuse_shared_type(name: &str) -> TokenStream {
    let msg = format!(
        "the contract uses different types with the name `{name}`, and the bindings cannot tell \
         them apart. Export each of them, with an import prefix when two modules declare the \
         name. For a struct with a size parameter an export does not help, because the analyzed \
         IR declares it at one fixed size"
    );
    quote! { compile_error! { #msg } }
}

/// The fields of the Rust struct that a struct type generates: each name with
/// its Rust type.
pub(super) fn rust_fields<'f>(
    fields: &'f [(String, Type)],
    generics: &GenericStructs,
) -> Vec<(&'f str, String)> {
    fields
        .iter()
        .map(|(name, ty)| (name.as_str(), type_to_tokens(ty, generics).to_string()))
        .collect()
}

/// The definition of a struct with the type parameters `params`, and its
/// conversions.
fn emit_struct_items(
    name: &str,
    params: &[Ident],
    fields: &[(String, Type)],
    generics: &GenericStructs,
    items: &mut Items,
) {
    let path = declared_type(name);
    items
        .definitions
        .push(emit_struct(&make_ident(name), params, fields, generics));
    items.impls.extend([
        emit_struct_aligned(&path, params, fields, generics),
        emit_struct_try_from_value_slice(&path, params, fields, generics),
        emit_struct_into_value(&path, params, fields, generics),
    ]);
}

/// Returns true if this struct is the standard library's `ZswapCoinPublicKey`:
/// a single field `bytes: Bytes<32>`.
fn is_zswap_coin_public_key(name: &str, fields: &[(String, Type)]) -> bool {
    name == "ZswapCoinPublicKey" && matches!(fields, [(field, Type::Bytes(32))] if field == "bytes")
}

fn emit_coin_public_key_from(path: &TokenStream) -> TokenStream {
    quote! {
        impl ::core::convert::From<midnight_contract::CoinPublicKey> for #path {
            fn from(key: midnight_contract::CoinPublicKey) -> Self {
                Self { bytes: Bytes(key.0.0) }
            }
        }
    }
}

/// `<T, U>` for the type parameters `params`, and nothing for none.
fn param_list(params: &[Ident]) -> TokenStream {
    if params.is_empty() {
        TokenStream::new()
    } else {
        quote! { <#(#params),*> }
    }
}

/// A `where` clause that bounds each of `params` by `bound`, and nothing for
/// no parameter.
fn where_each(params: &[Ident], bound: &TokenStream) -> TokenStream {
    if params.is_empty() {
        return TokenStream::new();
    }
    let predicates = params.iter().map(|param| quote! { #param: #bound });
    quote! { where #(#predicates,)* }
}

fn emit_struct(
    name: &Ident,
    params: &[Ident],
    elements: &[(String, Type)],
    generics: &GenericStructs,
) -> TokenStream {
    let fields: Vec<_> = elements
        .iter()
        .map(|(elem_name, elem_ty)| {
            let field_name = make_ident(elem_name);
            let field_type = type_to_tokens(elem_ty, generics);
            quote! { pub #field_name: #field_type }
        })
        .collect();
    let params = param_list(params);

    quote! {
        #[derive(Debug, Clone, PartialEq)]
        pub struct #name #params {
            #(#fields),*
        }
    }
}

fn emit_struct_aligned(
    path: &TokenStream,
    params: &[Ident],
    elements: &[(String, Type)],
    generics: &GenericStructs,
) -> TokenStream {
    let alignments: Vec<_> = elements
        .iter()
        .map(|(_, elem_ty)| {
            let expr = alignment_expr(elem_ty, generics);
            quote! { &#expr }
        })
        .collect();
    let where_clause = where_each(params, &quote! { Aligned });
    let params = param_list(params);

    quote! {
        impl #params Aligned for #path #params #where_clause {
            fn alignment() -> Alignment {
                Alignment::concat([#(#alignments),*])
            }
        }
    }
}

fn emit_struct_try_from_value_slice(
    path: &TokenStream,
    params: &[Ident],
    elements: &[(String, Type)],
    generics: &GenericStructs,
) -> TokenStream {
    let field_names: Vec<_> = elements.iter().map(|(n, _)| make_ident(n)).collect();
    let fields: Vec<_> = field_names
        .iter()
        .zip(elements)
        .map(|(name, (_, ty))| (quote! { #name }, type_to_tokens(ty, generics)))
        .collect();
    let (pattern, tuple_type) = nested_tuple(&fields);
    // The tuple decoder requires these bounds on each element.
    let where_clause = where_each(
        params,
        &quote! { Aligned + for<'b> ::core::convert::TryFrom<&'b ValueSlice, Error = InvalidBuiltinDecode> },
    );
    let param_list = param_list(params);

    quote! {
        impl<'a #(, #params)*> ::core::convert::TryFrom<&'a ValueSlice> for #path #param_list #where_clause {
            type Error = InvalidBuiltinDecode;

            fn try_from(vs: &'a ValueSlice) -> ::core::result::Result<Self, Self::Error> {
                let #pattern: #tuple_type = vs.try_into()?;
                Ok(Self { #(#field_names),* })
            }
        }
    }
}

/// The tuple pattern and the tuple type that decode `items`, a list of
/// patterns with their types. More than [`MAX_TUPLE_LEN`] items nest in
/// chunks, so that each tuple has a `TryFrom<&ValueSlice>` impl.
fn nested_tuple(items: &[(TokenStream, TokenStream)]) -> (TokenStream, TokenStream) {
    if items.len() <= MAX_TUPLE_LEN {
        let patterns = items.iter().map(|(pattern, _)| pattern);
        let types = items.iter().map(|(_, ty)| ty);
        return (quote! { (#(#patterns,)*) }, quote! { (#(#types,)*) });
    }
    let chunks: Vec<_> = items.chunks(MAX_TUPLE_LEN).map(nested_tuple).collect();
    nested_tuple(&chunks)
}

/// The variant idents of an enum and their `u8` discriminants. The
/// discriminant is the declaration index: the enum definition, its decoder
/// and the `as u8` of [`emit_enum_into_value`] all depend on it.
fn enum_variants(elements: &[String]) -> (Vec<Ident>, Vec<Literal>) {
    elements
        .iter()
        .enumerate()
        .map(|(i, v)| {
            #[allow(clippy::cast_possible_truncation)]
            let idx = Literal::u8_unsuffixed(i as u8);
            (variant_ident(v), idx)
        })
        .unzip()
}

fn variant_ident(name: &str) -> Ident {
    make_ident(&to_pascal_case(name))
}

fn emit_enum(ident: &Ident, elements: &[String]) -> TokenStream {
    let (variants, idxs) = enum_variants(elements);
    quote! {
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        #[repr(u8)]
        pub enum #ident {
            #(#variants = #idxs),*
        }
    }
}

fn emit_enum_aligned(path: &TokenStream) -> TokenStream {
    quote! {
        impl Aligned for #path {
            fn alignment() -> Alignment {
                <u8 as Aligned>::alignment()
            }
        }
    }
}

/// Emit `impl From<Struct> for Value`, base-crypto's untyped value.
///
/// base-crypto derives the conversions into `AlignedValue` from it and from
/// `Aligned`, for the struct and for each tuple or vector that holds it. The
/// field order must match [`emit_struct_aligned`].
fn emit_struct_into_value(
    path: &TokenStream,
    params: &[Ident],
    elements: &[(String, Type)],
    generics: &GenericStructs,
) -> TokenStream {
    let count = Literal::usize_unsuffixed(elements.len());
    // Each conversion names its source type. The bound of a type parameter
    // otherwise makes rustc read each conversion as one from that parameter.
    let per_field = elements.iter().map(|(elem_name, elem_ty)| {
        let field = make_ident(elem_name);
        let ty = type_to_tokens(elem_ty, generics);
        quote! { <__Value as ::core::convert::From<#ty>>::from(__val.#field) }
    });
    let predicates = params
        .iter()
        .map(|param| quote! { __Value: ::core::convert::From<#param> });
    let where_clause = (!params.is_empty()).then(|| quote! { where #(#predicates,)* });
    let params = param_list(params);

    quote! {
        impl #params ::core::convert::From<#path #params> for __Value #where_clause {
            fn from(__val: #path #params) -> Self {
                let __parts: [__Value; #count] = [#(#per_field),*];
                __Value::concat(&__parts)
            }
        }
    }
}

/// Emit `impl From<Enum> for Value` via the `#[repr(u8)]` discriminant.
fn emit_enum_into_value(path: &TokenStream) -> TokenStream {
    quote! {
        impl ::core::convert::From<#path> for __Value {
            fn from(__val: #path) -> Self {
                __Value::from(__val as u8)
            }
        }
    }
}

fn emit_enum_try_from_value_slice(
    path: &TokenStream,
    name_str: &str,
    elements: &[String],
) -> TokenStream {
    let (variants, idxs) = enum_variants(elements);
    let err_msg = format!("invalid {name_str} variant");

    quote! {
        impl<'a> ::core::convert::TryFrom<&'a ValueSlice> for #path {
            type Error = InvalidBuiltinDecode;

            fn try_from(vs: &'a ValueSlice) -> ::core::result::Result<Self, Self::Error> {
                let v: u8 = vs.try_into()?;
                match v {
                    #(#idxs => Ok(#path::#variants),)*
                    _ => Err(InvalidBuiltinDecode(#err_msg)),
                }
            }
        }
    }
}
