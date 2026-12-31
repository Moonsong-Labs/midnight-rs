//! Two types that share a name are refused by that name, rather than bound to
//! the first of them: two instantiations of a struct with no declaration that
//! gives both, two enums, and an enum beside a struct. The analyzed IR has no
//! declaration of a type that the contract does not export, and leaves out the
//! size parameters of a declaration.

compact_bindgen::contract!("../../../../tests/fixtures/compiled/struct-refusals/compiler/analyzed-ir.sexp");

fn main() {}
