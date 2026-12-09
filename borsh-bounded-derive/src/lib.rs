//! `#[derive(MaxBorshSize)]`: a struct's bound is the sum of its fields'; an
//! enum's is its one-byte tag plus its largest variant's.

use proc_macro::TokenStream;
use proc_macro2::TokenStream as TokenStream2;
use quote::{quote, ToTokens};
use syn::spanned::Spanned;
use syn::{parse_macro_input, Attribute, Data, DeriveInput, Field, Fields};

/// Derives `MaxBorshSize`.
///
/// Fields marked `#[borsh(skip)]` count zero. A field encoded another way
/// (`#[borsh(serialize_with = ..)]`) needs its bound written out:
/// `#[max_borsh_size(N)]`. The trait is named through the deriving crate's
/// dependency on `borsh-bounded`, or else on `near-flow`, which re-exports
/// it; `#[max_borsh_size(crate = "path")]` on the type names it otherwise.
#[proc_macro_derive(MaxBorshSize, attributes(max_borsh_size))]
pub fn derive(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    expand(input).unwrap_or_else(syn::Error::into_compile_error).into()
}

fn expand(input: DeriveInput) -> syn::Result<TokenStream2> {
    let krate = crate_path(&input.attrs)?;
    let mut bounds = Vec::new();
    let size = match &input.data {
        Data::Struct(s) => fields_size(&s.fields, &krate, &mut bounds)?,
        Data::Enum(e) => {
            let variants = e
                .variants
                .iter()
                .map(|v| fields_size(&v.fields, &krate, &mut bounds))
                .collect::<syn::Result<Vec<_>>>()?;
            quote!(1usize.saturating_add(#krate::__private::max(&[#(#variants),*])))
        }
        Data::Union(u) => {
            return Err(syn::Error::new(u.union_token.span(), "MaxBorshSize: unions aren't Borsh types"))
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
        }
    })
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
    use proc_macro_crate::{crate_name, FoundCrate};
    let named = |name: String| syn::Ident::new(&name, proc_macro2::Span::call_site());
    match (crate_name("borsh-bounded"), crate_name("near-flow")) {
        // borsh-bounded itself names itself `::borsh_bounded` (`extern crate self`).
        (Ok(FoundCrate::Itself), _) | (Err(_), Err(_)) => quote!(::borsh_bounded),
        (Ok(FoundCrate::Name(name)), _) => {
            let name = named(name);
            quote!(::#name)
        }
        (Err(_), Ok(FoundCrate::Name(name))) => {
            let name = named(name);
            quote!(::#name::borsh_bounded)
        }
        (Err(_), Ok(FoundCrate::Itself)) => quote!(::near_flow::borsh_bounded),
    }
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
#[proc_macro_derive(MaxJsonLen, attributes(max_json_len))]
pub fn derive_json(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    json::expand(input).unwrap_or_else(syn::Error::into_compile_error).into()
}

mod json;
