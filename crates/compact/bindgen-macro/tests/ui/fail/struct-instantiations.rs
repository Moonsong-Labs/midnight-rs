//! A struct at two instantiations that the bindings cannot bind as one generic
//! Rust struct is refused by name, rather than given the fields of one of
//! them. The analyzed IR has no declaration of a struct that the contract does
//! not export, and leaves out the size parameters of a declaration.

compact_bindgen::contract!("../../../../tests/fixtures/compiled/struct-refusals/compiler/analyzed-ir.sexp");

fn main() {}
