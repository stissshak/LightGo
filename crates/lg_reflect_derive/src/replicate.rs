//! `#[derive(Replicate)]`: writes `NetField` (field-by-field binary encoding) and
//! `Replicate` (the stable network name) impls. See `lg_reflect::replicate`.

use proc_macro2::TokenStream as TokenStream2;
use quote::quote;
use syn::{Attribute, Data, DeriveInput, Fields, LitStr, parse_quote};

fn type_name(attrs: &[Attribute]) -> syn::Result<Option<String>> {
    let mut name = None;
    for attr in attrs.iter().filter(|a| a.path().is_ident("replicate")) {
        attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("name") {
                let s: LitStr = meta.value()?.parse()?;
                name = Some(s.value());
                Ok(())
            } else {
                Err(meta.error("expected `name = \"...\"` on a type"))
            }
        })?;
    }
    Ok(name)
}

fn is_skipped(attrs: &[Attribute]) -> syn::Result<bool> {
    let mut skip = false;
    for attr in attrs.iter().filter(|a| a.path().is_ident("replicate")) {
        attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("skip") {
                skip = true;
                Ok(())
            } else {
                Err(meta.error("expected `skip` on a field"))
            }
        })?;
    }
    Ok(skip)
}

pub(crate) fn expand(mut input: DeriveInput) -> syn::Result<TokenStream2> {
    let ident = input.ident.clone();
    let net_name = type_name(&input.attrs)?.unwrap_or_else(|| ident.to_string());
    // Generic parameters must be replicable themselves.
    for param in input.generics.type_params_mut() {
        param
            .bounds
            .push(parse_quote!(::lg_reflect::replicate::NetField));
    }
    let (impl_generics, ty_generics, where_clause) = input.generics.split_for_impl();

    let (write, read) = match &input.data {
        Data::Struct(s) => {
            let mut writes = Vec::new();
            let mut reads = Vec::new();
            for (i, f) in s.fields.iter().enumerate() {
                let member: syn::Member = match &f.ident {
                    Some(id) => id.clone().into(),
                    None => syn::Index::from(i).into(),
                };
                let ty = &f.ty;
                if is_skipped(&f.attrs)? {
                    reads.push(quote!(#member: ::core::default::Default::default()));
                } else {
                    writes.push(quote!(
                        ::lg_reflect::replicate::NetField::net_write(&self.#member, w);
                    ));
                    reads.push(quote!(
                        #member: <#ty as ::lg_reflect::replicate::NetField>::net_read(r)?
                    ));
                }
            }
            let build = match &s.fields {
                Fields::Unit => quote!(Self),
                _ => quote!(Self { #(#reads),* }),
            };
            (
                quote!(#(#writes)*),
                quote!(::core::result::Result::Ok(#build)),
            )
        }
        Data::Enum(e) => {
            if e.variants.len() > 256 {
                return Err(syn::Error::new_spanned(&ident, "at most 256 variants"));
            }
            let mut arms_w = Vec::new();
            let mut arms_r = Vec::new();
            for (i, v) in e.variants.iter().enumerate() {
                if !matches!(v.fields, Fields::Unit) {
                    return Err(syn::Error::new_spanned(
                        v,
                        "#[derive(Replicate)] supports enums without fields only \
                         (use a struct with an enum + data fields instead)",
                    ));
                }
                let vi = &v.ident;
                let idx = i as u8;
                arms_w.push(quote!(Self::#vi => #idx));
                arms_r.push(quote!(#idx => ::core::result::Result::Ok(Self::#vi)));
            }
            (
                quote!(w.push(match self { #(#arms_w),* });),
                quote!(match r.u8()? {
                    #(#arms_r,)*
                    _ => ::core::result::Result::Err(::lg_reflect::replicate::NetError::BadValue),
                }),
            )
        }
        Data::Union(_) => {
            return Err(syn::Error::new_spanned(
                &ident,
                "#[derive(Replicate)] does not support unions",
            ));
        }
    };

    Ok(quote! {
        impl #impl_generics ::lg_reflect::replicate::NetField for #ident #ty_generics #where_clause {
            #[allow(unused_variables)]
            fn net_write(&self, w: &mut ::lg_reflect::replicate::NetWriter) {
                #write
            }
            #[allow(unused_variables)]
            fn net_read(
                r: &mut ::lg_reflect::replicate::NetReader<'_>,
            ) -> ::core::result::Result<Self, ::lg_reflect::replicate::NetError> {
                #read
            }
        }
        impl #impl_generics ::lg_reflect::replicate::Replicate for #ident #ty_generics #where_clause {
            const NET_NAME: &'static str = #net_name;
        }
    })
}
