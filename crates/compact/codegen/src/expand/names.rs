//! The names of the contract's structs and enums.
//!
//! The analyzed IR names each struct and enum by the name in its module, and
//! two modules can declare one name. The bindings give an exported type the
//! name of its export, such as `ElGamal_Ciphertext`, as compactc's TypeScript
//! does.

use std::collections::HashMap;

use crate::ir::{AdtArg, AnalyzedIr, ProgramElement, Type};

use super::data_types::is_zswap_coin_public_key;
use super::generics::unify;
use super::types::{LIBRARY, library_shape};

/// The structs and the enums that a contract exports, in the order of the
/// artifact: the exported name of each, and its type under the name in its
/// module.
pub(crate) struct ExportedTypes<'a>(Vec<(&'a str, &'a Type)>);

impl<'a> ExportedTypes<'a> {
    pub(crate) fn new(artifact: &'a AnalyzedIr) -> Self {
        let exports = artifact
            .elements
            .iter()
            .filter_map(|element| match element {
                ProgramElement::ExportTypedef {
                    name,
                    ty: ty @ (Type::Struct { .. } | Type::Enum { .. }),
                    ..
                } => Some((name.as_str(), ty)),
                // An exported alias names no struct or enum.
                _ => None,
            });
        ExportedTypes(exports.collect())
    }

    /// `ty` with the exported name of each struct and enum in it. A type that
    /// the contract does not export keeps the name in its module.
    ///
    /// A type that a declaration gives becomes an instance of that declaration
    /// with its own names inside, so all the instances of a generic struct
    /// agree on the names inside it. When several declarations give one type,
    /// the last one names it, as in compactc's TypeScript.
    ///
    /// The declaration decides whether a struct inside a generic struct is the
    /// standard library's, so the type arguments cannot change that.
    pub(crate) fn rename(&self, ty: &Type) -> Type {
        if let Some(name) = library_name(ty) {
            return with_name(&name, self.rename_inside(ty));
        }
        let declaration = self.0.iter().rev().find_map(|(name, declared)| {
            let mut args = HashMap::new();
            unify(declared, ty, &mut args).then_some((name, declared, args))
        });
        let Some((name, declared, args)) = declaration else {
            return self.rename_inside(ty);
        };
        let args = args.into_iter().map(|(param, ty)| (param, self.rename(ty)));
        let ty = substitute(&self.rename_inside(declared), &args.collect());
        with_name(name, ty)
    }

    /// `ty` with the exported name of each struct and enum inside it.
    fn rename_inside(&self, ty: &Type) -> Type {
        map_inside(ty, |ty| self.rename(ty))
    }
}

/// The name of `ty` in the bindings when it is a struct of the standard library
/// that they know by its name and its shape.
fn library_name(ty: &Type) -> Option<String> {
    let Type::Struct { name, fields } = ty else {
        return None;
    };
    if library_shape(name, fields).is_some() {
        return Some(format!("{LIBRARY}{name}"));
    }
    let declared = is_zswap_coin_public_key(name, fields) || *ty == Type::contract_address();
    declared.then(|| name.clone())
}

/// The struct or the enum `ty` with the name `name`.
fn with_name(name: &str, ty: Type) -> Type {
    let name = name.to_string();
    match ty {
        Type::Struct { fields, .. } => Type::Struct { name, fields },
        Type::Enum { variants, .. } => Type::Enum { name, variants },
        other => other,
    }
}

/// `ty` with the type arguments `args` in place of its type parameters.
fn substitute(ty: &Type, args: &HashMap<&str, Type>) -> Type {
    match ty {
        Type::TypeVar(param) => args.get(param.as_str()).unwrap_or(ty).clone(),
        _ => map_inside(ty, |ty| substitute(ty, args)),
    }
}

/// `ty` with `f` applied to each type directly inside it.
fn map_inside(ty: &Type, f: impl Fn(&Type) -> Type) -> Type {
    match ty {
        Type::Vector { len, ty } => Type::Vector {
            len: *len,
            ty: Box::new(f(ty)),
        },
        Type::Tuple(types) => Type::Tuple(types.iter().map(f).collect()),
        Type::Struct { name, fields } => Type::Struct {
            name: name.clone(),
            fields: fields
                .iter()
                .map(|(field, ty)| (field.clone(), f(ty)))
                .collect(),
        },
        Type::Alias { nominal, name, ty } => Type::Alias {
            nominal: *nominal,
            name: name.clone(),
            ty: Box::new(f(ty)),
        },
        Type::Adt { name, args } => Type::Adt {
            name: name.clone(),
            args: args
                .iter()
                .map(|arg| match arg {
                    AdtArg::Type(ty) => AdtArg::Type(f(ty)),
                    AdtArg::Nat(n) => AdtArg::Nat(*n),
                })
                .collect(),
        },
        // The bindings take a contract as its address.
        Type::Contract { .. }
        | Type::Boolean
        | Type::Field(_)
        | Type::Unsigned(_)
        | Type::Point(_)
        | Type::Bytes(_)
        | Type::Opaque(_)
        | Type::Enum { .. }
        | Type::TypeVar(_)
        | Type::Unknown => ty.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn struct_type(name: &str, fields: &[(&str, Type)]) -> Type {
        let fields = fields.iter().cloned();
        Type::Struct {
            name: name.to_string(),
            fields: fields.map(|(name, ty)| (name.to_string(), ty)).collect(),
        }
    }

    /// Both modules declare an `Inner` that gives `Inner { a: Boolean, b:
    /// Boolean }`, and `M_Inner` names that type alone. Inside `N_Outer` it is
    /// `N_Inner` at each instantiation, or the Rust struct of `N_Outer` holds
    /// another type than its use.
    #[test]
    fn a_generic_struct_names_the_struct_inside_it() {
        let param = || Type::TypeVar("T".to_string());
        let inner = |name, a, b| struct_type(name, &[("a", a), ("b", b)]);
        let outer = |name, inner| struct_type(name, &[("inner", inner)]);
        let declarations = [
            ("N_Inner", inner("Inner", Type::Boolean, param())),
            (
                "N_Outer",
                outer("Outer", inner("Inner", Type::Boolean, param())),
            ),
            ("M_Inner", inner("Inner", param(), Type::Boolean)),
        ];
        let types = ExportedTypes(declarations.iter().map(|(name, ty)| (*name, ty)).collect());

        let shared = inner("Inner", Type::Boolean, Type::Boolean);
        assert_eq!(
            types.rename(&shared),
            inner("M_Inner", Type::Boolean, Type::Boolean)
        );
        for b in [Type::Boolean, Type::Bytes(32)] {
            assert_eq!(
                types.rename(&outer("Outer", inner("Inner", Type::Boolean, b.clone()))),
                outer("N_Outer", inner("N_Inner", Type::Boolean, b))
            );
        }
    }
}
