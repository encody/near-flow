//! `#[derive(MaxJsonLen)]`.

use proc_macro2::{Span, TokenStream};
use quote::{quote, ToTokens};
use syn::spanned::Spanned;
use syn::{Attribute, Data, DeriveInput, Fields, LitInt, LitStr};

#[derive(Default)]
struct Container {
    krate: Option<syn::Path>,
    written: Option<LitInt>,
    rename_all: Option<(String, Span)>,
    transparent: bool,
    tag: Option<String>,
    content: Option<String>,
    untagged: bool,
    rename: Option<String>,
}

#[derive(Default)]
struct Item {
    written: Option<LitInt>,
    rename: Option<String>,
    skip: bool,
}

/// The `#[serde(..)]` options that can't change what serde serializes.
const NEUTRAL: &[&str] = &[
    "crate",
    "bound",
    "default",
    "deny_unknown_fields",
    "alias",
    "borrow",
    "deserialize_with",
    "skip_deserializing",
    "skip_serializing_if",
    "expecting",
    "other",
    "remote",
    "variant_identifier",
    "field_identifier",
    "from",
    "try_from",
];

fn unsupported(span: Span, what: &str) -> syn::Error {
    syn::Error::new(
        span,
        format!("MaxJsonLen: can't see through `#[serde({what})]`: write the bound, `#[max_json_len(N)]`"),
    )
}

/// The value of `rename = ".."`, or of its `serialize = ".."` form.
fn serialized_name(meta: &syn::meta::ParseNestedMeta) -> syn::Result<String> {
    if meta.input.peek(syn::Token![=]) {
        return Ok(meta.value()?.parse::<LitStr>()?.value());
    }
    let mut name = None;
    meta.parse_nested_meta(|inner| {
        let value = inner.value()?.parse::<LitStr>()?.value();
        if inner.path.is_ident("serialize") {
            name = Some(value);
        }
        Ok(())
    })?;
    name.ok_or_else(|| meta.error("MaxJsonLen: expected `rename = \"..\"` or `rename(serialize = \"..\")`"))
}

fn skip_value(meta: &syn::meta::ParseNestedMeta) -> syn::Result<()> {
    if meta.input.peek(syn::Token![=]) {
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
}

fn written(attrs: &[Attribute], krate: Option<&mut Option<syn::Path>>) -> syn::Result<Option<LitInt>> {
    let mut out = None;
    let mut krate = krate;
    for attr in attrs.iter().filter(|a| a.path().is_ident("max_json_len")) {
        if let Ok(n) = attr.parse_args::<LitInt>() {
            out = Some(n);
            continue;
        }
        attr.parse_nested_meta(|meta| match krate.as_deref_mut() {
            Some(k) if meta.path.is_ident("crate") => {
                *k = Some(meta.value()?.parse::<LitStr>()?.parse()?);
                Ok(())
            }
            _ => Err(meta
                .error("MaxJsonLen: expected `#[max_json_len(N)]` or `#[max_json_len(crate = \"path\")]`")),
        })?;
    }
    Ok(out)
}

fn container(attrs: &[Attribute]) -> syn::Result<Container> {
    let mut c = Container::default();
    c.written = written(attrs, Some(&mut c.krate))?;
    for attr in attrs.iter().filter(|a| a.path().is_ident("serde")) {
        attr.parse_nested_meta(|meta| {
            let key = meta.path.get_ident().map(ToString::to_string).unwrap_or_default();
            match key.as_str() {
                "rename_all" => {
                    let span = meta.path.span();
                    c.rename_all = Some((serialized_name(&meta)?, span));
                }
                "transparent" => c.transparent = true,
                "untagged" => c.untagged = true,
                "tag" => c.tag = Some(meta.value()?.parse::<LitStr>()?.value()),
                "content" => c.content = Some(meta.value()?.parse::<LitStr>()?.value()),
                // An internally tagged struct's tag holds its name.
                "rename" => c.rename = Some(serialized_name(&meta)?),
                k if NEUTRAL.contains(&k) => skip_value(&meta)?,
                _ if c.written.is_some() => skip_value(&meta)?,
                k => return Err(unsupported(meta.path.span(), k)),
            }
            Ok(())
        })?;
    }
    Ok(c)
}

fn item(attrs: &[Attribute]) -> syn::Result<Item> {
    let mut it = Item { written: written(attrs, None)?, ..Item::default() };
    for attr in attrs.iter().filter(|a| a.path().is_ident("serde")) {
        attr.parse_nested_meta(|meta| {
            let key = meta.path.get_ident().map(ToString::to_string).unwrap_or_default();
            match key.as_str() {
                "rename" => it.rename = Some(serialized_name(&meta)?),
                "skip" | "skip_serializing" => it.skip = true,
                k if NEUTRAL.contains(&k) => skip_value(&meta)?,
                _ if it.written.is_some() => skip_value(&meta)?,
                k => return Err(unsupported(meta.path.span(), k)),
            }
            Ok(())
        })?;
    }
    Ok(it)
}

/// serde's `rename_all` conversions, as serde_derive applies them.
fn convert(rule: &str, name: &str, variant: bool, span: Span) -> syn::Result<String> {
    let snake = || {
        if !variant {
            return name.to_owned();
        }
        let mut out = String::new();
        for (i, ch) in name.char_indices() {
            if i > 0 && ch.is_uppercase() {
                out.push('_');
            }
            out.push(ch.to_ascii_lowercase());
        }
        out
    };
    Ok(match rule {
        "lowercase" => {
            if variant {
                name.to_ascii_lowercase()
            } else {
                name.to_owned()
            }
        }
        "UPPERCASE" => name.to_ascii_uppercase(),
        "PascalCase" => {
            if variant {
                name.to_owned()
            } else {
                let mut out = String::new();
                let mut upper = true;
                for ch in name.chars() {
                    if ch == '_' {
                        upper = true;
                    } else if upper {
                        out.push(ch.to_ascii_uppercase());
                        upper = false;
                    } else {
                        out.push(ch);
                    }
                }
                out
            }
        }
        "camelCase" => {
            let pascal = convert("PascalCase", name, variant, span)?;
            let mut chars = pascal.chars();
            match chars.next() {
                Some(first) => first.to_ascii_lowercase().to_string() + chars.as_str(),
                None => String::new(),
            }
        }
        "snake_case" => snake(),
        "SCREAMING_SNAKE_CASE" => snake().to_ascii_uppercase(),
        "kebab-case" => snake().replace('_', "-"),
        "SCREAMING-KEBAB-CASE" => snake().to_ascii_uppercase().replace('_', "-"),
        other => {
            return Err(syn::Error::new(span, format!("MaxJsonLen: unknown `rename_all = \"{other}\"`")))
        }
    })
}

/// A JSON string's length: quotes, and each character as serde_json escapes it.
fn quoted(s: &str) -> usize {
    2 + s
        .chars()
        .map(|c| match c {
            '"' | '\\' | '\n' | '\r' | '\t' | '\u{8}' | '\u{c}' => 2,
            c if (c as u32) < 0x20 => 6,
            c => c.len_utf8(),
        })
        .sum::<usize>()
}

struct Ctx<'a> {
    krate: &'a TokenStream,
    bounds: Vec<syn::Type>,
}

impl Ctx<'_> {
    fn ty(&mut self, ty: &syn::Type) -> TokenStream {
        let krate = self.krate;
        self.bounds.push(ty.clone());
        quote!(<#ty as #krate::MaxJsonLen>::MAX_JSON_LEN)
    }

    /// A value's bound: an object for named fields, the inner value for one
    /// unnamed field, an array for several, `null` for none.
    fn fields(
        &mut self,
        fields: &Fields,
        rule: Option<&(String, Span)>,
        transparent: bool,
    ) -> syn::Result<TokenStream> {
        let krate = self.krate.clone();
        let mut entries = Vec::new();
        for f in fields {
            let it = item(&f.attrs)?;
            if it.skip {
                continue;
            }
            let value = match it.written {
                Some(n) => quote!(#n),
                None => self.ty(&f.ty),
            };
            let key = f.ident.as_ref().map(|ident| {
                let raw = ident.to_string();
                let raw = raw.strip_prefix("r#").unwrap_or(&raw).to_owned();
                match (&it.rename, rule) {
                    (Some(r), _) => Ok(r.clone()),
                    (None, Some((rule, span))) => convert(rule, &raw, false, *span),
                    (None, None) => Ok(raw),
                }
            });
            entries.push((key.transpose()?, value));
        }
        Ok(match fields {
            Fields::Unit => quote!(4usize),
            Fields::Named(_) if !transparent => {
                let terms = entries.into_iter().map(|(k, v)| {
                    let key = quoted(&k.unwrap_or_default()) + 1;
                    quote!(#key + #v)
                });
                quote!(#krate::__private::delimited(&[#(#terms),*]))
            }
            // A newtype is one field as written: serde writes `[x]` for two
            // fields with one skipped.
            _ if (transparent && entries.len() == 1)
                || (matches!(fields, Fields::Unnamed(_)) && fields.len() == 1) =>
            {
                entries.pop().map(|(_, v)| v).unwrap_or_default()
            }
            _ => {
                let terms = entries.into_iter().map(|(_, v)| v);
                quote!(#krate::__private::delimited(&[#(#terms),*]))
            }
        })
    }
}

pub fn expand(input: DeriveInput) -> syn::Result<TokenStream> {
    let c = container(&input.attrs)?;
    let krate = c.krate.as_ref().map_or_else(super::default_crate_path, |p| p.to_token_stream());
    let mut ctx = Ctx { krate: &krate, bounds: Vec::new() };
    let size = match (&c.written, &input.data) {
        (Some(n), _) => quote!(#n),
        (None, Data::Struct(s)) => {
            let value = ctx.fields(&s.fields, c.rename_all.as_ref(), c.transparent)?;
            match (&c.tag, &s.fields) {
                // `{"tag":"Name",..}`
                (Some(tag), Fields::Named(_)) => {
                    let name = c.rename.clone().unwrap_or_else(|| input.ident.to_string());
                    let entry = quoted(tag) + 1 + quoted(&name) + 1;
                    quote!(#value + #entry)
                }
                _ => value,
            }
        }
        (None, Data::Enum(e)) => {
            let mut variants = Vec::new();
            for v in &e.variants {
                let it = item(&v.attrs)?;
                if it.skip {
                    continue;
                }
                let name = match (&it.rename, &c.rename_all) {
                    (Some(r), _) => r.clone(),
                    (None, Some((rule, span))) => convert(rule, &v.ident.to_string(), true, *span)?,
                    (None, None) => v.ident.to_string(),
                };
                let name_len = quoted(&name);
                let content = match it.written {
                    Some(n) => quote!(#n),
                    None => ctx.fields(&v.fields, None, false)?,
                };
                let unit = matches!(v.fields, Fields::Unit);
                variants.push(match (&c.tag, &c.content, c.untagged) {
                    (_, _, true) => content,
                    (Some(tag), Some(content_key), _) => {
                        // `{"t":"Name","c":..}`, or `{"t":"Name"}` for a unit variant.
                        let head = 2 + quoted(tag) + 1 + name_len;
                        if unit {
                            quote!(#head)
                        } else {
                            let rest = 1 + quoted(content_key) + 1;
                            quote!(#head + #rest + #content)
                        }
                    }
                    (Some(tag), None, _) => {
                        let tag_entry = quoted(tag) + 1 + name_len;
                        match &v.fields {
                            Fields::Unit => {
                                let n = tag_entry + 2;
                                quote!(#n)
                            }
                            // The tag joins the variant's own object.
                            Fields::Named(_) => quote!(#content + #tag_entry + 1),
                            Fields::Unnamed(_) => {
                                return Err(syn::Error::new(
                                    v.span(),
                                    "MaxJsonLen: an internally tagged newtype variant takes its fields from the inner type: write the bound, `#[max_json_len(N)]`",
                                ))
                            }
                        }
                    }
                    (None, _, _) if unit => quote!(#name_len),
                    // `{"Name":..}`
                    (None, _, _) => {
                        let wrap = name_len + 3;
                        quote!(#wrap + #content)
                    }
                });
            }
            quote!(#krate::__private::max(&[#(#variants),*]))
        }
        (None, Data::Union(u)) => {
            return Err(syn::Error::new(u.union_token.span(), "MaxJsonLen: unions aren't serde types"))
        }
    };
    let name = &input.ident;
    let mut generics = input.generics.clone();
    let where_clause = generics.make_where_clause();
    for ty in ctx.bounds {
        where_clause.predicates.push(syn::parse_quote!(#ty: #krate::MaxJsonLen));
    }
    let (impl_generics, ty_generics, where_clause) = generics.split_for_impl();
    Ok(quote! {
        impl #impl_generics #krate::MaxJsonLen for #name #ty_generics #where_clause {
            const MAX_JSON_LEN: usize = #size;
        }
    })
}
