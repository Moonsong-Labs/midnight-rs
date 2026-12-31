use std::collections::HashMap;

use proc_macro2::{Ident, Literal, Span, TokenStream};
use quote::{ToTokens, quote};

/// Create an unsuffixed integer literal (produces `42` instead of `42usize`).
pub(crate) struct Lit(pub usize);

impl ToTokens for Lit {
    fn to_tokens(&self, tokens: &mut TokenStream) {
        Literal::usize_unsuffixed(self.0).to_tokens(tokens);
    }
}

/// Create an identifier, using raw syntax for reserved keywords.
/// Replaces characters invalid in Rust identifiers (`$`, etc.) with `_`, and
/// adds a `_` to a keyword that has no raw form, such as `self`.
pub(crate) fn make_ident(name: &str) -> Ident {
    const NO_RAW_FORM: &[&str] = &["self", "Self", "super", "crate", "_"];
    // Edition 2024 reserved keywords that syn may not reject.
    const EDITION_2024_RESERVED: &[&str] = &["gen"];

    // Replace characters that are invalid in Rust identifiers.
    // Compact uses `$` in witness/circuit names (e.g., `vote$commit`).
    let mut sanitized = sanitize_ident(name);
    if NO_RAW_FORM.contains(&sanitized.as_str()) {
        sanitized.push('_');
    }

    if EDITION_2024_RESERVED.contains(&sanitized.as_str()) {
        return Ident::new_raw(&sanitized, Span::call_site());
    }
    syn::parse_str::<Ident>(&sanitized)
        .unwrap_or_else(|_| Ident::new_raw(&sanitized, Span::call_site()))
}

/// Replace characters that are not valid in Rust identifiers with `_`.
fn sanitize_ident(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// A compile error for each two of `names` that `rust_name` gives one Rust
/// name. `what` says what the names are, in the plural.
pub(super) fn refuse_shared_names<'n>(
    what: &str,
    names: impl IntoIterator<Item = &'n str>,
    rust_name: impl Fn(&str) -> String,
) -> TokenStream {
    let mut seen = HashMap::new();
    names
        .into_iter()
        .filter_map(|name| {
            let rust_name = rust_name(name);
            let other = seen.insert(rust_name.clone(), name)?;
            let msg = format!(
                "the {what} `{other}` and `{name}` both give the Rust name `{rust_name}`. Rename \
                 one of them"
            );
            Some(quote! { compile_error!(#msg); })
        })
        .collect()
}

/// `s` in PascalCase. One `_` between two words goes, and each other `_`
/// stays, so that `Token_transfer` and `Token__transfer` stay apart: a leading
/// `_` is the usual mark of an unchecked circuit, also behind an import prefix.
pub(crate) fn to_pascal_case(s: &str) -> String {
    s.split(['_', '-', '$'])
        .map(|word| {
            let mut chars = word.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().chain(chars).collect(),
                None => "_".to_string(),
            }
        })
        .collect()
}

pub fn to_snake_case(s: &str) -> String {
    let mut result = String::new();
    for (i, c) in s.chars().enumerate() {
        if c == '$' || c == '-' {
            result.push('_');
        } else if c.is_uppercase() {
            if i > 0 {
                result.push('_');
            }
            result.push(c.to_lowercase().next().unwrap_or(c));
        } else {
            result.push(c);
        }
    }
    result
}
