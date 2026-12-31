//! The Rust names of the Compact structs and enums, and the structs that bind
//! to one generic Rust struct each.
//!
//! Two modules of a contract can each declare a type of one name. The analyzed
//! IR names each use by the name in its module, so a use takes the name of the
//! exported declaration that gives it, such as `ElGamal_Ciphertext`.
//!
//! The analyzed IR gives each use of a struct its field types but no type
//! arguments. A struct whose uses all give the same Rust fields binds to one
//! Rust struct with those fields. A struct whose uses give different Rust
//! fields binds to one generic Rust struct, as compactc's TypeScript does.
//! The declaration that the contract exports gives that struct, and each use
//! finds its type arguments by matching its field types against it.

use std::collections::{BTreeMap, HashMap, HashSet};

use proc_macro2::Ident;

use crate::ir::{AdtArg, ProgramElement, Type};
use crate::types::ContractInfo;

use super::data_types::{named_types, rust_fields};
use super::helpers::make_ident;
use super::types::{is_merkle_tree_digest, library_struct};

/// A struct or an enum that the contract exports.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Declaration<'a> {
    /// The name that the contract exports the type under.
    name: &'a str,
    /// The type parameters in declaration order, without the size parameters,
    /// which the analyzed IR leaves out.
    type_params: &'a [String],
    /// The type under the name in its module. A type parameter is a
    /// [`Type::TypeVar`], and each use of a size parameter is a fixed size.
    ty: &'a Type,
}

impl<'a> Declaration<'a> {
    /// The fields of a struct, and none for an enum.
    pub(crate) fn fields(&self) -> &'a [(String, Type)] {
        match self.ty {
            Type::Struct { fields, .. } => fields,
            _ => &[],
        }
    }
}

/// The Rust names of the contract's structs and enums, and the structs whose
/// uses give different Rust fields: each binds to one generic Rust struct, or
/// the bindings refuse it.
///
/// Any other struct binds to one Rust struct with the fields of its uses. The
/// Rust name of a type identifies it in each lookup.
#[derive(Debug, Default)]
pub(crate) struct GenericStructs<'a> {
    /// The structs and the enums that the contract exports.
    declarations: Vec<Declaration<'a>>,
    /// The structs that bind to one generic Rust struct, with the declaration
    /// that gives its fields.
    bound: HashMap<&'a str, Declaration<'a>>,
    /// The structs that the bindings refuse.
    refused: HashSet<&'a str>,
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
        let declarations = info.ir.elements.iter().filter_map(|element| match element {
            ProgramElement::ExportTypedef {
                name,
                type_vars,
                ty: ty @ (Type::Struct { .. } | Type::Enum { .. }),
            } => Some(Declaration {
                name,
                type_params: type_vars,
                ty,
            }),
            // An exported alias names no struct or enum.
            _ => None,
        });
        let mut generics = GenericStructs {
            declarations: declarations.collect(),
            ..GenericStructs::default()
        };
        let mut uses = BTreeMap::new();
        for ty in named_types(info) {
            generics.collect_uses(ty, &mut uses);
        }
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
                let declaration = generics.declarations.iter().find(|d| d.name == name);
                match declaration.copied() {
                    Some(declaration)
                        if uses[name]
                            .iter()
                            .all(|fields| matches(&declaration, fields)) =>
                    {
                        generics.bound.insert(name, declaration);
                    }
                    _ => {
                        generics.refused.insert(name);
                    }
                }
            }
        }
    }

    /// The name of the Rust type of `ty`, a struct or an enum that has the name
    /// `name` in its module: the name that the contract exports it under, or
    /// `name` when no exported declaration gives `ty`.
    ///
    /// Two declarations can give one type. The last one names it, as in the
    /// compiler's TypeScript.
    pub(crate) fn rust_name<'t>(&self, name: &'t str, ty: &Type) -> &'t str
    where
        'a: 't,
    {
        let mut declarations = self.declarations.iter();
        declarations
            .rfind(|declaration| unify(declaration.ty, ty, &mut HashMap::new()))
            .map_or(name, |declaration| declaration.name)
    }

    /// The declaration of the struct with the Rust name `rust_name`, when it
    /// binds to one generic Rust struct.
    pub(crate) fn declaration(&self, rust_name: &str) -> Option<Declaration<'a>> {
        self.bound.get(rust_name).copied()
    }

    fn decided(&self, rust_name: &str) -> bool {
        self.bound.contains_key(rust_name) || self.refused.contains(rust_name)
    }

    /// The fields of each use of a struct in `ty`, by Rust name, each set of
    /// fields once. A standard-library struct binds to its own generic type.
    fn collect_uses<'t>(
        &self,
        ty: &'t Type,
        uses: &mut BTreeMap<&'t str, Vec<&'t [(String, Type)]>>,
    ) where
        'a: 't,
    {
        match ty {
            Type::Struct { name, fields } if is_merkle_tree_digest(name, fields) => {}
            Type::Struct { name, fields } => {
                if library_struct(name, fields).is_none() {
                    let seen = uses.entry(self.rust_name(name, ty)).or_default();
                    if !seen.contains(&fields.as_slice()) {
                        seen.push(fields);
                    }
                }
                for (_, field_ty) in fields {
                    self.collect_uses(field_ty, uses);
                }
            }
            Type::Alias { ty: inner, .. } | Type::Vector { ty: inner, .. } => {
                self.collect_uses(inner, uses);
            }
            Type::Tuple(types) => types.iter().for_each(|t| self.collect_uses(t, uses)),
            Type::Adt { args, .. } => {
                for arg in args {
                    if let AdtArg::Type(t) = arg {
                        self.collect_uses(t, uses);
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
pub(crate) fn type_params(declaration: &Declaration, generics: &GenericStructs) -> Vec<Ident> {
    used_params(declaration, generics)
        .into_iter()
        .map(make_ident)
        .collect()
}

fn used_params<'a>(declaration: &Declaration<'a>, generics: &GenericStructs) -> Vec<&'a str> {
    declaration
        .type_params
        .iter()
        .map(String::as_str)
        .filter(|param| {
            let mut types = declaration.fields().iter().map(|(_, ty)| ty);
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
            let rust_name = generics.rust_name(name, ty);
            let generic =
                library_struct(name, fields).is_some() || generics.declaration(rust_name).is_some();
            generic && fields.iter().any(|(_, t)| mentions(t, param, generics))
        }
        _ => false,
    }
}

/// Whether some type arguments make `declaration` give the fields `fields`.
fn matches(declaration: &Declaration, fields: &[(String, Type)]) -> bool {
    unify_fields(declaration.fields(), fields, &mut HashMap::new())
}

/// The type arguments that make `declaration` give the fields `fields`, one
/// for each of [`type_params`], or `None` when no type arguments do.
pub(crate) fn type_args<'t>(
    declaration: &Declaration,
    fields: &'t [(String, Type)],
    generics: &GenericStructs,
) -> Option<Vec<&'t Type>> {
    let mut args = HashMap::new();
    if !unify_fields(declaration.fields(), fields, &mut args) {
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
        let declaration = Declaration {
            name: "Keyed",
            type_params: &["K".to_string(), "T".to_string()],
            ty: &Type::Struct {
                name: "Keyed".to_string(),
                fields: vec![
                    ("key".to_string(), wrap(Type::TypeVar("K".to_string()))),
                    ("value".to_string(), Type::TypeVar("T".to_string())),
                ],
            },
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
