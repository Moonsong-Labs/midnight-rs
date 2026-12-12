use std::collections::HashMap;

use proc_macro2::{Ident, Literal, TokenStream};
use quote::{format_ident, quote};

use crate::ir::{AdtArg, Type};
use crate::types::{ContractInfo, StorageKind};

use super::generics::{GenericStructs, type_params};
use super::helpers::{make_ident, to_pascal_case};
use super::types::{
    MAX_TUPLE_LEN, alignment_expr, encode_to_aligned_value, is_merkle_tree_digest, library_struct,
    type_to_tokens,
};

pub(crate) fn emit_data_types(
    info: &ContractInfo,
    generics: &GenericStructs,
    emitted: &mut HashMap<String, Type>,
) -> TokenStream {
    let mut tokens = Vec::new();
    for type_node in named_types(info) {
        collect_types(type_node, generics, emitted, &mut tokens, true);
    }

    // Generated code never names a tree's element type, so it comes last and
    // only adds a struct that no other position declared.
    let tree_elements = info.ledger.iter().filter(|field| is_tree(field.storage));
    for type_node in tree_elements.filter_map(|field| field.element_type.as_ref()) {
        collect_types(type_node, generics, emitted, &mut tokens, false);
    }

    quote! { #(#tokens)* }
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
/// Any other struct name serves one Rust struct. With `refuse_collisions`, a
/// second instantiation that renders other Rust fields is a compile error.
fn collect_types(
    node: &Type,
    generics: &GenericStructs,
    emitted: &mut HashMap<String, Type>,
    tokens: &mut Vec<TokenStream>,
    refuse_collisions: bool,
) {
    match node {
        Type::Struct { name, fields } if is_merkle_tree_digest(name, fields) => {}
        Type::Struct { name, fields } => {
            if library_struct(name, fields).is_some() {
                for (_, field_ty) in fields {
                    collect_types(field_ty, generics, emitted, tokens, refuse_collisions);
                }
                return;
            }
            if let Some(declaration) = generics.declaration(name) {
                // Each instantiation can hold other types.
                let first = emitted.insert(name.clone(), node.clone()).is_none();
                for (_, field_ty) in fields {
                    collect_types(field_ty, generics, emitted, tokens, refuse_collisions);
                }
                if first {
                    let ident = make_ident(name);
                    let params = type_params(declaration, generics);
                    emit_struct_items(&ident, &params, &declaration.fields, generics, tokens);
                }
                return;
            }
            match emitted.get(name) {
                Some(Type::Struct {
                    fields: first_fields,
                    ..
                }) => {
                    if rust_fields(first_fields, generics) == rust_fields(fields, generics) {
                        // The same Rust fields can still hold structs that differ.
                        for (_, field_ty) in fields {
                            collect_types(field_ty, generics, emitted, tokens, refuse_collisions);
                        }
                    } else if refuse_collisions {
                        let msg = generics.refusal(name).map_or_else(
                            || {
                                format!(
                                    "the Compact struct `{name}` has two instantiations with \
                                     different fields, and the bindings give one Rust struct per \
                                     name"
                                )
                            },
                            str::to_string,
                        );
                        tokens.push(quote! { compile_error!(#msg); });
                    }
                }
                Some(_) => {}
                None => {
                    emitted.insert(name.clone(), node.clone());
                    for (_, field_ty) in fields {
                        collect_types(field_ty, generics, emitted, tokens, refuse_collisions);
                    }
                    let ident = make_ident(name);
                    emit_struct_items(&ident, &[], fields, generics, tokens);
                    if is_zswap_coin_public_key(name, fields) {
                        tokens.push(emit_coin_public_key_from(&ident));
                    }
                }
            }
        }
        Type::Enum { name, variants } => {
            if emitted.insert(name.clone(), node.clone()).is_none() {
                let ident = make_ident(name);
                tokens.push(emit_enum(&ident, variants));
                tokens.push(emit_enum_aligned(&ident));
                tokens.push(emit_enum_try_from_value_slice(&ident, name, variants));
                tokens.push(emit_enum_into_aligned_value(&ident));
            }
        }
        Type::Alias { ty: inner, .. } | Type::Vector { ty: inner, .. } => {
            collect_types(inner, generics, emitted, tokens, refuse_collisions);
        }
        Type::Tuple(types) => {
            for t in types {
                collect_types(t, generics, emitted, tokens, refuse_collisions);
            }
        }
        Type::Contract { .. } => collect_types(
            &Type::contract_address(),
            generics,
            emitted,
            tokens,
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
        // The accessor of a map of maps names the inner map's key and value
        // types.
        Type::Adt { args, .. } => {
            for arg in args {
                if let AdtArg::Type(t) = arg {
                    collect_types(t, generics, emitted, tokens, refuse_collisions);
                }
            }
        }
        // Rejected at load by `artifact::check_type`; unreachable here.
        Type::TypeVar(_) | Type::Unknown => {}
    }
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
    ident: &Ident,
    params: &[Ident],
    fields: &[(String, Type)],
    generics: &GenericStructs,
    tokens: &mut Vec<TokenStream>,
) {
    tokens.push(emit_struct(ident, params, fields, generics));
    tokens.push(emit_struct_aligned(ident, params, fields, generics));
    tokens.push(emit_struct_try_from_value_slice(
        ident, params, fields, generics,
    ));
    tokens.push(emit_struct_into_aligned_value(
        ident, params, fields, generics,
    ));
}

/// Returns true if this struct is the standard library's `ZswapCoinPublicKey`:
/// a single field `bytes: Bytes<32>`.
fn is_zswap_coin_public_key(name: &str, fields: &[(String, Type)]) -> bool {
    name == "ZswapCoinPublicKey" && matches!(fields, [(field, Type::Bytes(32))] if field == "bytes")
}

fn emit_coin_public_key_from(ident: &Ident) -> TokenStream {
    quote! {
        impl From<midnight_contract::CoinPublicKey> for #ident {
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
    ident: &Ident,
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
        impl #params Aligned for #ident #params #where_clause {
            fn alignment() -> Alignment {
                Alignment::concat([#(#alignments),*])
            }
        }
    }
}

fn emit_struct_try_from_value_slice(
    ident: &Ident,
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
        &quote! { Aligned + for<'b> TryFrom<&'b ValueSlice, Error = InvalidBuiltinDecode> },
    );
    let param_list = param_list(params);

    quote! {
        impl<'a #(, #params)*> TryFrom<&'a ValueSlice> for #ident #param_list #where_clause {
            type Error = InvalidBuiltinDecode;

            fn try_from(vs: &'a ValueSlice) -> Result<Self, Self::Error> {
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
/// and the `as u8` of [`emit_enum_into_aligned_value`] all depend on it.
fn enum_variants(elements: &[String]) -> (Vec<Ident>, Vec<Literal>) {
    elements
        .iter()
        .enumerate()
        .map(|(i, v)| {
            #[allow(clippy::cast_possible_truncation)]
            let idx = Literal::u8_unsuffixed(i as u8);
            (format_ident!("{}", to_pascal_case(v)), idx)
        })
        .unzip()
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

fn emit_enum_aligned(ident: &Ident) -> TokenStream {
    quote! {
        impl Aligned for #ident {
            fn alignment() -> Alignment {
                <u8 as Aligned>::alignment()
            }
        }
    }
}

/// Emit `impl From<Struct> for AlignedValue` by concatenating per-field
/// `AlignedValue`s in declaration order. Field order MUST match
/// `emit_struct_aligned` above, because the resulting alignment is the
/// concat of each field's alignment in declaration order.
fn emit_struct_into_aligned_value(
    ident: &Ident,
    params: &[Ident],
    elements: &[(String, Type)],
    generics: &GenericStructs,
) -> TokenStream {
    let per_field: Vec<_> = elements
        .iter()
        .map(|(elem_name, elem_ty)| {
            let field_name = make_ident(elem_name);
            let expr = quote! { __val.#field_name };
            encode_to_aligned_value(&expr, elem_ty, generics)
        })
        .collect();
    // Not `AlignedValue: From<T>`: rustc then reads each `AlignedValue::from`
    // of the body as a conversion from `T`.
    let where_clause = where_each(params, &quote! { Into<AlignedValue> });
    let params = param_list(params);

    quote! {
        impl #params From<#ident #params> for AlignedValue #where_clause {
            fn from(__val: #ident #params) -> AlignedValue {
                let __parts: ::std::vec::Vec<AlignedValue> = vec![#(#per_field),*];
                AlignedValue::concat(__parts.iter())
            }
        }
    }
}

/// Emit `impl From<Enum> for AlignedValue` via the `#[repr(u8)]` discriminant.
fn emit_enum_into_aligned_value(ident: &Ident) -> TokenStream {
    quote! {
        impl From<#ident> for AlignedValue {
            fn from(__val: #ident) -> AlignedValue {
                AlignedValue::from(__val as u8)
            }
        }
    }
}

fn emit_enum_try_from_value_slice(
    ident: &Ident,
    name_str: &str,
    elements: &[String],
) -> TokenStream {
    let (variants, idxs) = enum_variants(elements);
    let err_msg = format!("invalid {name_str} variant");

    quote! {
        impl<'a> TryFrom<&'a ValueSlice> for #ident {
            type Error = InvalidBuiltinDecode;

            fn try_from(vs: &'a ValueSlice) -> Result<Self, Self::Error> {
                let v: u8 = vs.try_into()?;
                match v {
                    #(#idxs => Ok(#ident::#variants),)*
                    _ => Err(InvalidBuiltinDecode(#err_msg)),
                }
            }
        }
    }
}
