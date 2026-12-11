//! The Compact structs that bind to one generic Rust struct each.
//!
//! The analyzed IR gives each use of a struct its field types but no type
//! arguments. A struct whose uses all give the same Rust fields binds to one
//! Rust struct with those fields. A struct whose uses give different Rust
//! fields binds to one generic Rust struct, as compactc's TypeScript does.
//! The declaration that the contract exports gives that struct, and each use
//! finds its type arguments by matching its field types against it.

use std::collections::{BTreeMap, HashMap};

use proc_macro2::Ident;

use crate::ir::{AdtArg, Type};
use crate::types::{ContractInfo, StructDeclaration};

use super::data_types::{named_types, rust_fields};
use super::helpers::make_ident;
use super::types::{is_merkle_tree_digest, library_struct};

/// The Compact structs whose uses give different Rust fields: each binds to
/// one generic Rust struct, or the bindings refuse it.
///
/// Any other struct binds to one Rust struct with the fields of its uses.
#[derive(Debug, Default)]
pub(crate) struct GenericStructs<'a> {
    /// The structs that bind to one generic Rust struct, with the declaration
    /// that gives its fields.
    bound: HashMap<&'a str, &'a StructDeclaration>,
    /// The structs that the bindings refuse, with the reason.
    refused: HashMap<&'a str, String>,
}

impl<'a> GenericStructs<'a> {
    /// Decide how each struct that the generated code names binds.
    ///
    /// A struct binds generically only when its uses give different Rust
    /// fields. A use names a generic struct with its type arguments, so a
    /// struct that holds one can then give different Rust fields in turn. The
    /// decision repeats until it adds no struct.
    ///
    /// A struct with no exported declaration, or with a use that does not
    /// match its declaration, is refused.
    pub(crate) fn resolve(info: &'a ContractInfo) -> Self {
        let mut uses = BTreeMap::new();
        for ty in named_types(info) {
            collect_uses(ty, &mut uses);
        }
        let mut generics = GenericStructs::default();
        loop {
            let split: Vec<&'a str> = uses
                .iter()
                .filter(|(name, _)| !generics.decided(name))
                .filter(|(_, fields)| differ(fields, &generics))
                .map(|(name, _)| *name)
                .collect();
            if split.is_empty() {
                return generics;
            }
            for name in split {
                let declaration = info.struct_declarations.get(name);
                match declaration {
                    Some(declaration)
                        if uses[name].iter().all(|fields| matches(declaration, fields)) =>
                    {
                        generics.bound.insert(name, declaration);
                    }
                    Some(_) => {
                        generics.refused.insert(name, unmatched_declaration(name));
                    }
                    None => {
                        generics.refused.insert(name, no_declaration(name));
                    }
                }
            }
        }
    }

    /// The declaration of `name`, when it binds to one generic Rust struct.
    pub(crate) fn declaration(&self, name: &str) -> Option<&'a StructDeclaration> {
        self.bound.get(name).copied()
    }

    /// Why the bindings refuse `name`, when they do.
    pub(crate) fn refusal(&self, name: &str) -> Option<&str> {
        self.refused.get(name).map(String::as_str)
    }

    fn decided(&self, name: &str) -> bool {
        self.bound.contains_key(name) || self.refused.contains_key(name)
    }
}

fn no_declaration(name: &str) -> String {
    format!(
        "the Compact struct `{name}` has two instantiations with different fields, and the \
         contract does not export it. Export `{name}`, so that the bindings give it one generic \
         Rust struct"
    )
}

fn unmatched_declaration(name: &str) -> String {
    format!(
        "the Compact struct `{name}` has an instantiation whose fields do not match its \
         declaration. The analyzed IR prints each size parameter of a declaration as a fixed \
         size, so the bindings cannot bind a struct that takes a size parameter at another size"
    )
}

/// The fields of each use of a struct in `ty`, by struct name, each set of
/// fields once. A standard-library struct binds to its own generic type.
fn collect_uses<'a>(ty: &'a Type, uses: &mut BTreeMap<&'a str, Vec<&'a [(String, Type)]>>) {
    match ty {
        Type::Struct { name, fields } if is_merkle_tree_digest(name, fields) => {}
        Type::Struct { name, fields } => {
            if library_struct(name, fields).is_none() {
                let seen = uses.entry(name).or_default();
                if !seen.contains(&fields.as_slice()) {
                    seen.push(fields);
                }
            }
            for (_, field_ty) in fields {
                collect_uses(field_ty, uses);
            }
        }
        Type::Alias { ty: inner, .. } | Type::Vector { ty: inner, .. } => collect_uses(inner, uses),
        Type::Tuple(types) => types.iter().for_each(|t| collect_uses(t, uses)),
        Type::Adt { args, .. } => {
            for arg in args {
                if let AdtArg::Type(t) = arg {
                    collect_uses(t, uses);
                }
            }
        }
        Type::Boolean
        | Type::Field(_)
        | Type::Unsigned(_)
        | Type::Point(_)
        | Type::Bytes(_)
        | Type::Opaque(_)
        | Type::Enum { .. }
        | Type::Contract { .. }
        | Type::TypeVar(_)
        | Type::Unknown => {}
    }
}

/// Whether two of the uses `fields` give different Rust fields.
fn differ(fields: &[&[(String, Type)]], generics: &GenericStructs) -> bool {
    let mut rendered = fields.iter().map(|fields| rust_fields(fields, generics));
    let first = rendered.next();
    rendered.any(|other| Some(other) != first)
}

/// The type parameters of the generic Rust struct of `declaration`: the
/// declared parameters that the Rust type of a field names, in declaration
/// order. Rust refuses a type parameter that no field uses.
pub(crate) fn type_params(
    declaration: &StructDeclaration,
    generics: &GenericStructs,
) -> Vec<Ident> {
    used_params(declaration, generics)
        .into_iter()
        .map(make_ident)
        .collect()
}

fn used_params<'d>(declaration: &'d StructDeclaration, generics: &GenericStructs) -> Vec<&'d str> {
    declaration
        .type_params
        .iter()
        .map(String::as_str)
        .filter(|param| {
            let mut types = declaration.fields.iter().map(|(_, ty)| ty);
            types.any(|ty| mentions(ty, param, generics))
        })
        .collect()
}

/// Whether the Rust type of `ty` names `param`. A user struct that does not
/// bind generically takes no type argument, so its fields do not count.
fn mentions(ty: &Type, param: &str, generics: &GenericStructs) -> bool {
    match ty {
        Type::TypeVar(name) => name == param,
        Type::Alias { ty: inner, .. } | Type::Vector { ty: inner, .. } => {
            mentions(inner, param, generics)
        }
        Type::Tuple(types) => types.iter().any(|t| mentions(t, param, generics)),
        Type::Struct { name, fields } => {
            let generic =
                library_struct(name, fields).is_some() || generics.declaration(name).is_some();
            generic && fields.iter().any(|(_, t)| mentions(t, param, generics))
        }
        _ => false,
    }
}

/// Whether some type arguments make `declaration` give the fields `fields`.
fn matches(declaration: &StructDeclaration, fields: &[(String, Type)]) -> bool {
    unify_fields(&declaration.fields, fields, &mut HashMap::new())
}

/// The type arguments that make `declaration` give the fields `fields`, one
/// for each of [`type_params`], or `None` when no type arguments do.
pub(crate) fn type_args<'t>(
    declaration: &StructDeclaration,
    fields: &'t [(String, Type)],
    generics: &GenericStructs,
) -> Option<Vec<&'t Type>> {
    let mut args = HashMap::new();
    if !unify_fields(&declaration.fields, fields, &mut args) {
        return None;
    }
    used_params(declaration, generics)
        .into_iter()
        .map(|param| args.get(param).copied())
        .collect()
}

fn unify_fields<'d, 't>(
    declared: &'d [(String, Type)],
    fields: &'t [(String, Type)],
    args: &mut HashMap<&'d str, &'t Type>,
) -> bool {
    declared.len() == fields.len()
        && declared
            .iter()
            .zip(fields)
            .all(|((name, pattern), (field, ty))| name == field && unify(pattern, ty, args))
}

/// Whether `ty` is `pattern` with each type variable of `pattern` replaced by
/// one type, which `args` collects.
fn unify<'d, 't>(pattern: &'d Type, ty: &'t Type, args: &mut HashMap<&'d str, &'t Type>) -> bool {
    match (pattern, ty) {
        (Type::TypeVar(param), _) => *args.entry(param.as_str()).or_insert(ty) == ty,
        (
            Type::Vector { len, ty: pattern },
            Type::Vector {
                len: other_len,
                ty: other,
            },
        ) => len == other_len && unify(pattern, other, args),
        (Type::Tuple(patterns), Type::Tuple(types)) => {
            patterns.len() == types.len()
                && patterns.iter().zip(types).all(|(p, t)| unify(p, t, args))
        }
        (
            Type::Struct { name, fields },
            Type::Struct {
                name: other_name,
                fields: other_fields,
            },
        ) => name == other_name && unify_fields(fields, other_fields, args),
        (
            Type::Alias {
                nominal,
                name,
                ty: pattern,
            },
            Type::Alias {
                nominal: other_nominal,
                name: other_name,
                ty: other,
            },
        ) => nominal == other_nominal && name == other_name && unify(pattern, other, args),
        _ => pattern == ty,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Rust refuses a type parameter that no field uses. `Wrap` binds to one
    /// plain struct here, so the Rust struct of
    /// `struct Keyed<K, T> { key: Wrap<K>, value: T }` takes `T` alone, and a
    /// use gives the type argument of `T`.
    #[test]
    fn a_type_parameter_that_no_rust_field_names_is_left_out() {
        let wrap = |inner| Type::Struct {
            name: "Wrap".to_string(),
            fields: vec![("inner".to_string(), inner)],
        };
        let declaration = StructDeclaration {
            type_params: vec!["K".to_string(), "T".to_string()],
            fields: vec![
                ("key".to_string(), wrap(Type::TypeVar("K".to_string()))),
                ("value".to_string(), Type::TypeVar("T".to_string())),
            ],
        };
        let fields = [
            ("key".to_string(), wrap(Type::Bytes(4))),
            ("value".to_string(), Type::Bytes(32)),
        ];
        let generics = GenericStructs::default();

        let params: Vec<String> = type_params(&declaration, &generics)
            .iter()
            .map(ToString::to_string)
            .collect();
        assert_eq!(params, ["T"]);
        assert_eq!(
            type_args(&declaration, &fields, &generics),
            Some(vec![&Type::Bytes(32)])
        );
    }
}
