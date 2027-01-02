//! `#[derive(MaxJsonLen)]`: the longest JSON `serde_json` writes for a type,
//! read from its `#[serde(..)]` attributes as serde reads them
//! (`serde_derive_internals`).

use proc_macro2::{Span, TokenStream};
use quote::{ToTokens, quote};
use serde_derive_internals::ast::{Container, Data, Field, Style};
use serde_derive_internals::attr::TagType;
use serde_derive_internals::{Ctxt, Derive};
use syn::spanned::Spanned;
use syn::{Attribute, DeriveInput, LitInt, LitStr};

/// `#[max_json_len(N)]`, and the container's `#[max_json_len(crate = "..")]`.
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

fn unsupported(span: Span, what: &str) -> syn::Error {
    syn::Error::new(
        span,
        format!("MaxJsonLen: can't see through `#[serde({what})]`: write the bound, `#[max_json_len(N)]`"),
    )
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
    /// A field's bound: its own `#[max_json_len(N)]`, else its type's.
    fn field(&mut self, f: &Field) -> syn::Result<TokenStream> {
        if let Some(n) = written(&f.original.attrs, None)? {
            return Ok(quote!(#n));
        }
        let span = f.original.ty.span();
        if f.attrs.serialize_with().is_some() {
            return Err(unsupported(span, "serialize_with"));
        }
        if f.attrs.flatten() {
            return Err(unsupported(span, "flatten"));
        }
        if f.attrs.getter().is_some() {
            return Err(unsupported(span, "getter"));
        }
        let (krate, ty) = (self.krate, f.ty);
        self.bounds.push(ty.clone());
        Ok(quote!(<#ty as #krate::MaxJsonLen>::MAX_JSON_LEN))
    }

    /// A value's bound: an object for named fields, the inner value for a
    /// newtype, an array for a tuple, `null` for a unit.
    fn fields(&mut self, style: Style, fields: &[Field], transparent: bool) -> syn::Result<TokenStream> {
        let krate = self.krate.clone();
        let mut entries = Vec::new();
        for f in fields.iter().filter(|f| !f.attrs.skip_serializing()) {
            entries.push((quoted(f.attrs.name().serialize_name()) + 1, self.field(f)?));
        }
        Ok(match style {
            Style::Unit => quote!(4usize),
            // A newtype is its one field as written: serde writes `[x]` for
            // two fields with one skipped.
            // Its field skipped, serde writes `null`.
            Style::Newtype => entries.pop().map_or(quote!(4usize), |(_, v)| v),
            _ if transparent => entries.pop().map_or(quote!(4usize), |(_, v)| v),
            Style::Struct => {
                let terms = entries.into_iter().map(|(key, v)| quote!(#key + #v));
                quote!(#krate::__private::delimited(&[#(#terms),*]))
            }
            Style::Tuple => {
                let terms = entries.into_iter().map(|(_, v)| v);
                quote!(#krate::__private::delimited(&[#(#terms),*]))
            }
        })
    }
}

pub fn expand(input: DeriveInput) -> syn::Result<TokenStream> {
    let mut krate = None;
    let written_bound = written(&input.attrs, Some(&mut krate))?;
    let krate = krate.as_ref().map_or_else(super::default_crate_path, |p| p.to_token_stream());
    let mut ctx = Ctx { krate: &krate, bounds: Vec::new() };
    let size = match written_bound {
        Some(n) => quote!(#n),
        None => {
            let cx = Ctxt::new();
            let container = Container::from_ast(&cx, &input, Derive::Serialize);
            cx.check()?;
            let container = container.ok_or_else(|| {
                syn::Error::new(input.ident.span(), "MaxJsonLen: serde can't read this type")
            })?;
            size(&mut ctx, &container)?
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

fn size(ctx: &mut Ctx, c: &Container) -> syn::Result<TokenStream> {
    let span = c.ident.span();
    if c.attrs.type_into().is_some() {
        return Err(unsupported(span, "into"));
    }
    if c.attrs.remote().is_some() {
        return Err(unsupported(span, "remote"));
    }
    let tag = c.attrs.tag();
    match &c.data {
        Data::Struct(style, fields) => {
            let value = ctx.fields(*style, fields, c.attrs.transparent())?;
            Ok(match (tag, style) {
                // `{"tag":"Name",..}`
                (TagType::Internal { tag }, Style::Struct) => {
                    let entry = quoted(tag) + 1 + quoted(c.attrs.name().serialize_name()) + 1;
                    quote!(#value + #entry)
                }
                _ => value,
            })
        }
        Data::Enum(variants) => {
            let mut sizes = Vec::new();
            for v in variants.iter().filter(|v| !v.attrs.skip_serializing()) {
                let vspan = v.ident.span();
                if v.attrs.serialize_with().is_some() {
                    return Err(unsupported(vspan, "serialize_with"));
                }
                let name = quoted(v.attrs.name().serialize_name());
                let content = match written(&v.original.attrs, None)? {
                    Some(n) => quote!(#n),
                    None => ctx.fields(v.style, &v.fields, false)?,
                };
                let unit = matches!(v.style, Style::Unit);
                sizes.push(match tag {
                    _ if v.attrs.untagged() => content,
                    TagType::None => content,
                    // `{"t":"Name","c":..}`, or `{"t":"Name"}` for a unit variant.
                    TagType::Adjacent { tag, content: key } => {
                        let head = 2 + quoted(tag) + 1 + name;
                        if unit {
                            quote!(#head)
                        } else {
                            let rest = 1 + quoted(key) + 1;
                            quote!(#head + #rest + #content)
                        }
                    }
                    TagType::Internal { tag } => {
                        let entry = quoted(tag) + 1 + name;
                        match v.style {
                            Style::Unit => {
                                let n = entry + 2;
                                quote!(#n)
                            }
                            // The tag joins the variant's own object.
                            Style::Struct => quote!(#content + #entry + 1),
                            _ => return Err(syn::Error::new(
                                vspan,
                                "MaxJsonLen: an internally tagged newtype variant takes its fields from the \
                                     inner type: write the bound, `#[max_json_len(N)]`",
                            )),
                        }
                    }
                    TagType::External if unit => quote!(#name),
                    // `{"Name":..}`
                    TagType::External => {
                        let wrap = name + 3;
                        quote!(#wrap + #content)
                    }
                });
            }
            let krate = ctx.krate;
            Ok(quote!(#krate::__private::max(&[#(#sizes),*])))
        }
    }
}
