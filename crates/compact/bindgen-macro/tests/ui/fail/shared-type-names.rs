//! Two types that share a name are refused by that name, rather than bound to
//! the first of them: two enums, an enum beside a struct, and two uses of a
//! struct with no declaration that gives both, also when one has the fields of
//! the library's `Maybe`. The analyzed IR has no declaration of a type that the
//! contract does not export, and leaves out the size parameters of the others.

compact_bindgen::contract!("../../../../tests/fixtures/compiled/struct-refusals/compiler/analyzed-ir.sexp");

fn main() {}
