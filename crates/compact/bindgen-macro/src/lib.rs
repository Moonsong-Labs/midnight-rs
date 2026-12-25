use std::path::Path;

use proc_macro::TokenStream;
use proc_macro2::TokenStream as TokenStream2;
use quote::{format_ident, quote};
use syn::parse::{Parse, ParseStream};

/// Parsed macro input supporting these forms:
///
/// - `contract!("analyzed-ir.sexp")`: flat output, struct named `Ledger`
/// - `contract!(Gateway, "analyzed-ir.sexp")`: wrapped in `pub mod gateway { ... }`
/// - `contract!(#[allow(...)] Gateway, "analyzed-ir.sexp")`: attributes forwarded to the module
/// - `contract!(#[crate(midnight_core::compact_bindgen)] Gateway, "analyzed-ir.sexp")`: custom crate path
struct ContractInput {
    attrs: Vec<syn::Attribute>,
    name: Option<syn::Ident>,
    path: syn::LitStr,
    crate_path: Option<syn::Path>,
}

impl Parse for ContractInput {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        let attrs = input.call(syn::Attribute::parse_outer)?;
        let name = if input.peek(syn::Ident) && input.peek2(syn::Token![,]) {
            let name: syn::Ident = input.parse()?;
            input.parse::<syn::Token![,]>()?;
            Some(name)
        } else {
            None
        };
        let path: syn::LitStr = input.parse()?;
        let crate_path = extract_crate_path(&attrs)?;
        let attrs = strip_crate_attr(attrs);
        if name.is_none() && !attrs.is_empty() {
            return Err(syn::Error::new_spanned(
                &path,
                "attributes require a named contract: contract!(#[...] Name, \"path\")",
            ));
        }
        Ok(ContractInput {
            attrs,
            name,
            path,
            crate_path,
        })
    }
}

/// Extract `#[crate(some::path)]` from attributes, returning the path if found.
fn extract_crate_path(attrs: &[syn::Attribute]) -> syn::Result<Option<syn::Path>> {
    for attr in attrs {
        if attr.path().is_ident("crate") {
            let value: syn::Path = attr.parse_args()?;
            return Ok(Some(value));
        }
    }
    Ok(None)
}

/// Remove `#[crate(...)]` attributes so they aren't forwarded to the generated module.
fn strip_crate_attr(attrs: Vec<syn::Attribute>) -> Vec<syn::Attribute> {
    attrs
        .into_iter()
        .filter(|a| !a.path().is_ident("crate"))
        .collect()
}

/// The compactc output directory of `artifact`, when `artifact` sits at
/// `compiler/analyzed-ir.sexp` inside it.
fn compactc_output_dir(artifact: &Path) -> Option<&Path> {
    if !artifact.ends_with("compiler/analyzed-ir.sexp") {
        return None;
    }
    artifact.parent()?.parent()
}

/// Generate typed Rust bindings from a Compact `analyzed-ir.sexp` artifact.
///
/// The path is relative to the crate's `CARGO_MANIFEST_DIR`.
///
/// # ZK config directory
///
/// When the path ends in `compiler/analyzed-ir.sexp`, the layout that compactc
/// writes, the macro also emits `pub const ZK_CONFIG_DIR: &str` beside the
/// bindings. It is the absolute path of the compactc output directory (the
/// parent of `compiler/`) on the build machine. Pass it to `with_zk_config`,
/// which reads `keys/` and `zkir/` from it. A binary that runs on another
/// machine passes its own directory. An artifact at another path gets no
/// `ZK_CONFIG_DIR`.
///
/// # Name shadowing in flat form
///
/// In flat form (no module name) the generated items live in a hidden module
/// and are glob-re-exported (`pub use __*_bindings::*;`) into the calling
/// scope. Rust resolves an explicitly defined item over a glob import, so a
/// user item with the same name as a generated item takes precedence
/// silently: the generated item becomes unreachable at the call site instead
/// of causing a name-conflict error. This is what makes user-defined types
/// named `Value`, `Bytes`, or `StateValue` safe to declare next to the macro,
/// but it also means an accidental collision with a generated item is not
/// reported. Use the named-module form (`contract!(Gateway, "...")`) to keep
/// the generated items in their own module and avoid any overlap.
///
/// # Compact types with the name of a generated item
///
/// The structs and the enums of the contract live in the module
/// `compact_types` of the bindings, which a glob re-exports beside the other
/// generated items. A generated item takes precedence over a Compact type of
/// the same name. For example, `Contract` is the handle of the contract, and
/// a Compact struct `Contract` is `compact_types::Contract`.
///
/// # Examples
///
/// ```no_run
/// # mod flat {
/// // Flat: generates `Ledger` and all types directly in scope.
/// compact_bindgen::contract!("../../../tests/fixtures/compiled/gateway/compiler/analyzed-ir.sexp");
/// # }
///
/// # mod module {
/// // Module: generates `pub mod gateway { pub struct Gateway { ... } ... }`.
/// compact_bindgen::contract!(
///     Gateway,
///     "../../../tests/fixtures/compiled/gateway/compiler/analyzed-ir.sexp"
/// );
/// # }
///
/// # mod attributes {
/// // With attributes forwarded to the generated module.
/// compact_bindgen::contract!(
///     #[allow(missing_docs)]
///     Gateway,
///     "../../../tests/fixtures/compiled/gateway/compiler/analyzed-ir.sexp"
/// );
/// # }
///
/// # mod crate_path {
/// // Custom crate path. A crate that re-exports compact-bindgen passes the
/// // path of its re-export here, such as `midnight_core::compact_bindgen`.
/// compact_bindgen::contract!(
///     #[crate(compact_bindgen)]
///     Gateway,
///     "../../../tests/fixtures/compiled/gateway/compiler/analyzed-ir.sexp"
/// );
/// # }
/// # fn main() {}
/// ```
#[proc_macro]
pub fn contract(input: TokenStream) -> TokenStream {
    let ContractInput {
        attrs,
        name,
        path,
        crate_path,
    } = syn::parse_macro_input!(input as ContractInput);
    let contract_name = name
        .as_ref()
        .map_or_else(|| "Ledger".into(), ToString::to_string);

    let manifest_dir = std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR not set");
    let full_path = Path::new(&manifest_dir).join(path.value());

    let json = match std::fs::read_to_string(&full_path) {
        Ok(s) => s,
        Err(e) => {
            let msg = format!("failed to read {}: {}", full_path.display(), e);
            return syn::Error::new(path.span(), msg).to_compile_error().into();
        }
    };

    let crate_path_tokens: Option<TokenStream2> = crate_path.map(|p| quote! { #p });
    let inner: TokenStream2 = match compact_codegen::generate_bindings_from_artifact(
        &json,
        &contract_name,
        crate_path_tokens.as_ref(),
    ) {
        Ok(tokens) => tokens,
        Err(e) => {
            // No file path in the message: the error span already points at the
            // path literal, and a stable message keeps trybuild tests portable.
            let msg = format!("failed to generate contract bindings: {e}");
            return syn::Error::new(path.span(), msg).to_compile_error().into();
        }
    };

    let full_path_str = full_path.to_string_lossy().to_string();
    let track_file = quote! {
        const _: &[u8] = include_bytes!(#full_path_str);
    };
    let zk_config_dir = compactc_output_dir(&full_path).map(|dir| {
        let dir = dir.to_string_lossy().into_owned();
        quote! {
            /// The compactc output directory of this contract, as an absolute
            /// path on the build machine. It holds `compiler/`, and `keys/` and
            /// `zkir/` when compactc made them. Pass it to `with_zk_config`.
            pub const ZK_CONFIG_DIR: &str = #dir;
        }
    });
    let body = quote! { #inner #zk_config_dir };

    let snake = compact_codegen::to_snake_case(&contract_name);
    let lint_allows = quote! {
        #[allow(dead_code, clippy::borrow_deref_ref, clippy::explicit_auto_deref)]
    };
    let output = if name.is_some() {
        let mod_name = format_ident!("{}", snake);
        quote! {
            #track_file
            #(#attrs)*
            #lint_allows
            pub mod #mod_name {
                #body
            }
        }
    } else {
        // Flat form: the bindings land in the caller's module, but inside a
        // hidden module re-exported with a glob. The generated code imports
        // runtime items (`Bytes`, `StateValue`, ...) by name; emitting those
        // `use` declarations directly at the call site would hard-collide
        // (E0255) with user items of the same name, and the old glob import
        // let user items silently shadow the runtime types the generated code
        // referenced. The module keeps the imports scoped to the generated
        // code, while `pub use ...::*` keeps every generated item visible at
        // the call site exactly as before.
        let mod_name = format_ident!("__{}_bindings", snake);
        quote! {
            #track_file
            #[doc(hidden)]
            #lint_allows
            mod #mod_name {
                #body
            }
            pub use #mod_name::*;
        }
    };

    output.into()
}
