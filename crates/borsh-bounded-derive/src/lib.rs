//! The derives of [`borsh-bounded`](https://docs.rs/borsh-bounded): use them
//! through that crate, which re-exports them.
//!
//! `#[derive(MaxBorshSize)]`: a struct's bound is the sum of its fields'; an
//! enum's is its one-byte tag plus its largest variant's. The layout hash
//! covers each field's name and type in order, and each variant's name and
//! discriminant.
//!
//! `#[derive(MaxJsonLen)]` (feature `json`, which borsh-bounded's `serde`
//! turns on): the same bound for serde_json's compact encoding, read from the
//! type's `#[serde(..)]` attributes.

#![warn(missing_docs)]

use proc_macro::TokenStream;
use proc_macro2::TokenStream as TokenStream2;
use quote::{ToTokens, quote};
use syn::spanned::Spanned;
use syn::{Attribute, Data, DeriveInput, Field, Fields, parse_macro_input};

/// Derives `MaxBorshSize`.
///
/// Fields marked `#[borsh(skip)]` count zero. A field encoded another way
/// (`#[borsh(serialize_with = ..)]`) needs its bound written out:
/// `#[max_borsh_size(N)]`. The trait is named through the deriving crate's
/// dependency on `borsh-bounded`, or on `near-flow`, which re-exports it,
/// whichever is a normal dependency (a dev-dependency is missing from the
/// library's own build); `#[max_borsh_size(crate = "path")]` on the type
/// names it otherwise.
///
/// `BORSH_LAYOUT` hashes each field's name and `BORSH_LAYOUT`, in order, and
/// for an enum each variant's name and explicit discriminant. A skipped
/// field doesn't count; a field with a written bound counts by its name and
/// bound only, so a change to its `serialize_with` function isn't seen.
#[proc_macro_derive(MaxBorshSize, attributes(max_borsh_size))]
pub fn derive(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    expand(input).unwrap_or_else(syn::Error::into_compile_error).into()
}

fn expand(input: DeriveInput) -> syn::Result<TokenStream2> {
    let krate = crate_path(&input.attrs)?;
    let mut bounds = Vec::new();
    let (size, layout) = match &input.data {
        Data::Struct(s) => {
            let size = fields_size(&s.fields, &krate, &mut bounds)?;
            let fields = fields_layout(&s.fields, &krate)?;
            (size, quote!(#krate::layout("struct", &[#(#fields),*])))
        }
        Data::Enum(e) => {
            let variants = e
                .variants
                .iter()
                .map(|v| fields_size(&v.fields, &krate, &mut bounds))
                .collect::<syn::Result<Vec<_>>>()?;
            let size = quote!(1usize.saturating_add(#krate::__private::max(&[#(#variants),*])));
            let mut layouts = Vec::new();
            for v in &e.variants {
                let mut name = v.ident.to_string();
                let mut fields = fields_layout(&v.fields, &krate)?;
                if let Some((_, disc)) = &v.discriminant {
                    name.push_str(" = ");
                    name.push_str(&token_text(disc.to_token_stream()));
                    // Its value too, for a discriminant that names a constant.
                    fields.push(quote!((#disc) as u64));
                }
                layouts.push(quote!(#krate::layout(#name, &[#(#fields),*])));
            }
            let kind = if uses_discriminant(&input.attrs)? { "enum use_discriminant" } else { "enum" };
            (size, quote!(#krate::layout(#kind, &[#(#layouts),*])))
        }
        Data::Union(u) => {
            return Err(syn::Error::new(u.union_token.span(), "MaxBorshSize: unions aren't Borsh types"));
        }
    };
    let name = &input.ident;
    let mut generics = input.generics.clone();
    let where_clause = generics.make_where_clause();
    for ty in bounds {
        where_clause.predicates.push(syn::parse_quote!(#ty: #krate::MaxBorshSize));
    }
    let (impl_generics, ty_generics, where_clause) = generics.split_for_impl();
    Ok(quote! {
        impl #impl_generics #krate::MaxBorshSize for #name #ty_generics #where_clause {
            const MAX_BORSH_SIZE: usize = #size;
            const BORSH_LAYOUT: u64 = #layout;
        }
    })
}

/// One layout per encoded field: its name (or index) and its type's layout.
fn fields_layout(fields: &Fields, krate: &TokenStream2) -> syn::Result<Vec<TokenStream2>> {
    let mut out = Vec::new();
    for (i, field) in fields.iter().enumerate() {
        let name = field.ident.as_ref().map_or_else(|| i.to_string(), ToString::to_string);
        match field_bound(field)? {
            FieldBound::Skip => {}
            // Its type's encoding isn't known, but a change of type is seen.
            FieldBound::Written(n) => {
                let ty = token_text(field.ty.to_token_stream());
                let name = format!("{name}: {ty}, max_borsh_size({})", n.base10_digits());
                out.push(quote!(#krate::layout(#name, &[])));
            }
            FieldBound::Type => {
                let ty = &field.ty;
                out.push(quote!(#krate::layout(#name, &[<#ty as #krate::MaxBorshSize>::BORSH_LAYOUT])));
            }
        }
    }
    Ok(out)
}

/// Whether `#[borsh(use_discriminant = true)]` encodes variants by their
/// discriminants rather than their index.
fn uses_discriminant(attrs: &[Attribute]) -> syn::Result<bool> {
    let mut uses = false;
    for attr in attrs.iter().filter(|a| a.path().is_ident("borsh")) {
        attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("use_discriminant") {
                uses = meta.value()?.parse::<syn::LitBool>()?.value;
            } else if meta.input.peek(syn::Token![=]) {
                let _ = meta.value()?.parse::<syn::Expr>()?;
            } else if meta.input.peek(syn::token::Paren) {
                meta.parse_nested_meta(|inner| {
                    if inner.input.peek(syn::Token![=]) {
                        let _ = inner.value()?.parse::<syn::Expr>()?;
                    }
                    Ok(())
                })?;
            }
            Ok(())
        })?;
    }
    Ok(uses)
}

/// Tokens as text that depends only on the tokens, not on how a toolchain
/// prints them.
fn token_text(tokens: TokenStream2) -> String {
    use proc_macro2::{Delimiter, TokenTree};
    let mut out = Vec::new();
    for tt in tokens {
        out.push(match tt {
            TokenTree::Group(g) => {
                let (open, close) = match g.delimiter() {
                    Delimiter::Parenthesis => ("(", ")"),
                    Delimiter::Brace => ("{", "}"),
                    Delimiter::Bracket => ("[", "]"),
                    Delimiter::None => ("", ""),
                };
                format!("{open}{}{close}", token_text(g.stream()))
            }
            other => other.to_string(),
        });
    }
    out.join(" ")
}

fn fields_size(
    fields: &Fields,
    krate: &TokenStream2,
    bounds: &mut Vec<syn::Type>,
) -> syn::Result<TokenStream2> {
    let mut terms = Vec::new();
    for field in fields {
        match field_bound(field)? {
            FieldBound::Skip => {}
            FieldBound::Written(n) => terms.push(quote!(#n)),
            FieldBound::Type => {
                let ty = &field.ty;
                bounds.push(ty.clone());
                terms.push(quote!(<#ty as #krate::MaxBorshSize>::MAX_BORSH_SIZE));
            }
        }
    }
    Ok(quote!(#krate::__private::sum(&[#(#terms),*])))
}

enum FieldBound {
    Skip,
    Written(syn::LitInt),
    Type,
}

fn field_bound(field: &Field) -> syn::Result<FieldBound> {
    let mut written = None;
    for attr in field.attrs.iter().filter(|a| a.path().is_ident("max_borsh_size")) {
        written = Some(attr.parse_args::<syn::LitInt>()?);
    }
    let mut skip = false;
    let mut custom = None;
    for attr in field.attrs.iter().filter(|a| a.path().is_ident("borsh")) {
        attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("skip") {
                skip = true;
            } else if meta.path.is_ident("serialize_with") {
                custom = Some(meta.path.span());
                let _ = meta.value()?.parse::<syn::LitStr>()?;
            } else if meta.input.peek(syn::Token![=]) {
                let _ = meta.value()?.parse::<syn::Expr>()?;
            } else if meta.input.peek(syn::token::Paren) {
                meta.parse_nested_meta(|inner| {
                    if inner.input.peek(syn::Token![=]) {
                        let _ = inner.value()?.parse::<syn::Expr>()?;
                    }
                    Ok(())
                })?;
            }
            Ok(())
        })?;
    }
    match (skip, written, custom) {
        (true, _, _) => Ok(FieldBound::Skip),
        (_, Some(n), _) => Ok(FieldBound::Written(n)),
        (_, None, Some(span)) => Err(syn::Error::new(
            span,
            "MaxBorshSize: this field is encoded by `serialize_with`, so write its bound: `#[max_borsh_size(N)]`",
        )),
        _ => Ok(FieldBound::Type),
    }
}

/// How the deriving crate names `borsh-bounded`, from its manifest: its own
/// dependency on it (renamed or not), else `near-flow`'s re-export.
fn default_crate_path() -> TokenStream2 {
    use proc_macro_crate::{FoundCrate, crate_name};
    let named = |name: String| syn::Ident::new(&name, proc_macro2::Span::call_site());
    // Through borsh-bounded, unless only near-flow is a normal dependency:
    // a dev-dependency is missing from the library's own build.
    let via_near_flow = || {
        let manifest = std::env::var("CARGO_MANIFEST_DIR")
            .ok()
            .and_then(|dir| std::fs::read_to_string(std::path::Path::new(&dir).join("Cargo.toml")).ok())
            .unwrap_or_default();
        let [borsh_bounded, near_flow] = normal_dependencies(&manifest, ["borsh-bounded", "near-flow"]);
        near_flow && !borsh_bounded
    };
    match crate_name("borsh-bounded") {
        // borsh-bounded itself names itself `::borsh_bounded` (`extern crate self`).
        Ok(FoundCrate::Itself) => quote!(::borsh_bounded),
        Ok(FoundCrate::Name(name)) if !via_near_flow() => {
            let name = named(name);
            quote!(::#name)
        }
        _ => match crate_name("near-flow") {
            Ok(FoundCrate::Name(name)) => {
                let name = named(name);
                quote!(::#name::borsh_bounded)
            }
            Ok(FoundCrate::Itself) => quote!(::near_flow::borsh_bounded),
            Err(_) => quote!(::borsh_bounded),
        },
    }
}

/// Whether `manifest` lists each of `packages` as a normal dependency,
/// possibly for some targets only, under its own name or renamed.
fn normal_dependencies<const N: usize>(manifest: &str, packages: [&str; N]) -> [bool; N] {
    use toml_edit::{DocumentMut, Item};
    let mut found = [false; N];
    let Ok(doc) = manifest.parse::<DocumentMut>() else { return found };
    let targets = doc.get("target").and_then(Item::as_table_like).into_iter().flat_map(|t| t.iter());
    let deps = std::iter::once(doc.get("dependencies"))
        .chain(targets.map(|(_, t)| t.get("dependencies")))
        .flatten()
        .filter_map(Item::as_table_like)
        .flat_map(|deps| deps.iter());
    for (name, dep) in deps {
        let package = dep.get("package").and_then(Item::as_str).unwrap_or(name);
        for (f, p) in found.iter_mut().zip(packages) {
            *f |= p == package;
        }
    }
    found
}

fn crate_path(attrs: &[Attribute]) -> syn::Result<TokenStream2> {
    let mut path = None;
    for attr in attrs.iter().filter(|a| a.path().is_ident("max_borsh_size")) {
        attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("crate") {
                let lit: syn::LitStr = meta.value()?.parse()?;
                path = Some(lit.parse::<syn::Path>()?.into_token_stream());
                Ok(())
            } else {
                Err(meta.error("MaxBorshSize: expected `crate = \"path\"`"))
            }
        })?;
    }
    Ok(path.unwrap_or_else(default_crate_path))
}

/// Derives `MaxJsonLen` for types whose `Serialize` is serde's derive.
///
/// It reads `#[serde(..)]` as serde's derive does (`rename`, `rename_all`,
/// `skip`, `transparent`, `tag`, `content`, `untagged`, ..);
/// `skip_serializing_if` fields count as present. Those it can't see through
/// (`flatten`, `serialize_with`, `getter`, `into`, `remote`) need the bound
/// written out: `#[max_json_len(N)]` on the field, variant or type.
/// `#[max_json_len(crate = "path")]` names the crate when it is re-exported.
#[cfg(feature = "json")]
#[proc_macro_derive(MaxJsonLen, attributes(max_json_len))]
pub fn derive_json(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    json::expand(input).unwrap_or_else(syn::Error::into_compile_error).into()
}

#[cfg(feature = "json")]
mod json;

#[cfg(test)]
mod tests {
    #[test]
    fn a_dev_dependency_is_not_a_normal_one() {
        let manifest = r#"
            [dependencies]
            near-flow = "0.1"
            bb = { package = "borsh-bounded", version = "0.1" }
            [target.'cfg(unix)'.dependencies]
            serde = "1"
            [dev-dependencies]
            borsh = "1"
        "#;
        let found =
            super::normal_dependencies(manifest, ["near-flow", "borsh-bounded", "serde", "borsh", "bb"]);
        assert_eq!(found, [true, true, true, false, false]);
    }
}
