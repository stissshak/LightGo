//! `#[derive(Reflect)]` and `#[derive(Replicate)]` for `lg_reflect`.
//!
//! How a derive macro works: rustc hands us the tokens of the struct/enum the attribute
//! is on; `syn` parses them into a syntax tree (`DeriveInput`); we walk the fields and use
//! `quote!` to write the `impl lg_reflect::Reflect for ...` block as new tokens, which
//! rustc then compiles as if you had typed it. `#name` inside `quote!` splices a variable
//! in; `#(...),*` repeats for every element of an iterator.
//!
//! The generated code only calls public items of `lg_reflect` through absolute paths
//! (`::lg_reflect::...`), so it works in any crate that depends on `lg_reflect`.
//! See `lg_reflect`'s crate docs for the attributes.

use proc_macro::TokenStream;
use proc_macro2::TokenStream as TokenStream2;
use quote::{format_ident, quote};
use syn::{
    Attribute, Data, DeriveInput, Expr, ExprLit, Fields, Lit, LitStr, Meta, Token, Type,
    parse_macro_input, parse_quote,
};

mod replicate;

/// Derive `lg_reflect::replicate::Replicate` (+ `NetField`): the type's binary encoding
/// for snapshots and its stable network name. See `lg_reflect::replicate`.
#[proc_macro_derive(Replicate, attributes(replicate))]
pub fn derive_replicate(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    replicate::expand(input)
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

/// Derive `lg_reflect::Reflect`. See the `lg_reflect` crate docs.
#[proc_macro_derive(Reflect, attributes(reflect))]
pub fn derive_reflect(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    // Errors become `compile_error!` tokens pointing at the offending span, so the user
    // sees a normal compiler error on their attribute.
    expand(input)
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

#[derive(Default)]
struct ContainerAttrs {
    default: bool,
    name: Option<String>,
}

#[derive(Default)]
struct FieldAttrs {
    skip: bool,
    readonly: bool,
    range: Option<(Expr, Expr)>,
}

impl FieldAttrs {
    fn any(&self) -> bool {
        self.skip || self.readonly || self.range.is_some()
    }
}

fn container_attrs(attrs: &[Attribute]) -> syn::Result<ContainerAttrs> {
    let mut out = ContainerAttrs::default();
    for attr in attrs.iter().filter(|a| a.path().is_ident("reflect")) {
        attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("default") {
                out.default = true;
                Ok(())
            } else if meta.path.is_ident("name") {
                let s: LitStr = meta.value()?.parse()?;
                out.name = Some(s.value());
                Ok(())
            } else {
                Err(meta.error(
                    "unknown #[reflect] option on a type; expected `default` or `name = \"...\"`",
                ))
            }
        })?;
    }
    Ok(out)
}

fn field_attrs(attrs: &[Attribute]) -> syn::Result<FieldAttrs> {
    let mut out = FieldAttrs::default();
    for attr in attrs.iter().filter(|a| a.path().is_ident("reflect")) {
        attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("skip") {
                out.skip = true;
                Ok(())
            } else if meta.path.is_ident("readonly") {
                out.readonly = true;
                Ok(())
            } else if meta.path.is_ident("range") {
                // `range(min, max)`: two expressions in parentheses.
                let content;
                syn::parenthesized!(content in meta.input);
                let min: Expr = content.parse()?;
                content.parse::<Token![,]>()?;
                let max: Expr = content.parse()?;
                out.range = Some((min, max));
                Ok(())
            } else {
                Err(meta.error(
                    "unknown #[reflect] option on a field; expected `skip`, `readonly` or `range(min, max)`",
                ))
            }
        })?;
    }
    Ok(out)
}

/// Collect `///` doc comments. `/// text` is sugar for `#[doc = " text"]`.
fn docs(attrs: &[Attribute]) -> Option<String> {
    let lines: Vec<String> = attrs
        .iter()
        .filter(|a| a.path().is_ident("doc"))
        .filter_map(|a| match &a.meta {
            Meta::NameValue(nv) => match &nv.value {
                Expr::Lit(ExprLit {
                    lit: Lit::Str(s), ..
                }) => Some(s.value()),
                _ => None,
            },
            _ => None,
        })
        .map(|line| {
            line.strip_prefix(' ')
                .unwrap_or(&line)
                .trim_end()
                .to_owned()
        })
        .collect();
    // Un-wrap: lines of one paragraph are joined with spaces (source comments are
    // hard-wrapped at ~90 columns; tools re-wrap anyway); blank lines separate paragraphs.
    let text = lines
        .split(|l| l.trim().is_empty())
        .map(|para| para.iter().map(|l| l.trim()).collect::<Vec<_>>().join(" "))
        .filter(|para| !para.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");
    (!text.is_empty()).then_some(text)
}

fn opt_string(o: Option<String>) -> TokenStream2 {
    match o {
        Some(s) => quote!(::core::option::Option::Some(::std::string::String::from(#s))),
        None => quote!(::core::option::Option::None),
    }
}

fn range_tokens(range: &Option<(Expr, Expr)>) -> TokenStream2 {
    match range {
        Some((min, max)) => quote!(::lg_reflect::__private::range(#min, #max)),
        None => quote!(::core::option::Option::None),
    }
}

/// Code that range-checks `value_expr` (a reference) if the field has a range.
fn range_check(attrs: &FieldAttrs, value_ref: &TokenStream2, fname: &str) -> TokenStream2 {
    match &attrs.range {
        Some((min, max)) => quote! {
            ::lg_reflect::__private::check_field_range(#value_ref, #min, #max)
                .map_err(|e| e.at(#fname))?;
        },
        None => quote!(),
    }
}

fn expand(mut input: DeriveInput) -> syn::Result<TokenStream2> {
    let cattrs = container_attrs(&input.attrs)?;
    let ident = input.ident.clone();
    let type_name = cattrs.name.clone().unwrap_or_else(|| ident.to_string());
    let type_docs = docs(&input.attrs);

    // Generic types: require every type parameter to be `Reflect` too.
    for param in input.generics.type_params_mut() {
        param.bounds.push(parse_quote!(::lg_reflect::Reflect));
    }
    let (impl_generics, ty_generics, where_clause) = input.generics.split_for_impl();

    let body = match &input.data {
        Data::Struct(s) => match &s.fields {
            Fields::Named(_) => named_struct(&s.fields, &type_name, type_docs, cattrs.default)?,
            Fields::Unnamed(f) if f.unnamed.len() == 1 => {
                newtype_struct(&s.fields, &type_name, type_docs)?
            }
            Fields::Unnamed(_) => tuple_struct(&s.fields, &type_name, type_docs)?,
            Fields::Unit => unit_struct(&type_name, type_docs),
        },
        Data::Enum(e) => {
            if cattrs.default {
                return Err(syn::Error::new_spanned(
                    &input.ident,
                    "#[reflect(default)] is only supported on structs",
                ));
            }
            enumeration(e, &type_name, type_docs)?
        }
        Data::Union(_) => {
            return Err(syn::Error::new_spanned(
                &input.ident,
                "#[derive(Reflect)] does not support unions",
            ));
        }
    };

    Ok(quote! {
        impl #impl_generics ::lg_reflect::Reflect for #ident #ty_generics #where_clause {
            #body
        }
    })
}

struct NamedField<'a> {
    member: &'a syn::Ident,
    name: String,
    ty: &'a Type,
    attrs: FieldAttrs,
    docs: Option<String>,
}

fn named_fields(fields: &Fields) -> syn::Result<Vec<NamedField<'_>>> {
    fields
        .iter()
        .map(|f| {
            let member = f.ident.as_ref().expect("named field");
            Ok(NamedField {
                member,
                // `r#type` -> "type": the raw-identifier prefix is Rust syntax, not a name.
                name: member.to_string().trim_start_matches("r#").to_owned(),
                ty: &f.ty,
                attrs: field_attrs(&f.attrs)?,
                docs: docs(&f.attrs),
            })
        })
        .collect()
}

fn field_schema_tokens(f: &NamedField<'_>) -> TokenStream2 {
    let name = &f.name;
    let ty = f.ty;
    let docs = opt_string(f.docs.clone());
    let readonly = f.attrs.readonly;
    let range = range_tokens(&f.attrs.range);
    quote! {
        ::lg_reflect::FieldSchema {
            name: ::std::string::String::from(#name),
            docs: #docs,
            readonly: #readonly,
            range: #range,
            schema: <#ty as ::lg_reflect::Reflect>::schema(),
        }
    }
}

fn named_struct(
    fields: &Fields,
    type_name: &str,
    type_docs: Option<String>,
    default: bool,
) -> syn::Result<TokenStream2> {
    let all = named_fields(fields)?;
    let reflected: Vec<&NamedField<'_>> = all.iter().filter(|f| !f.attrs.skip).collect();
    let skipped: Vec<&NamedField<'_>> = all.iter().filter(|f| f.attrs.skip).collect();

    let docs = opt_string(type_docs);
    let field_schemas = reflected.iter().map(|f| field_schema_tokens(f));
    let names: Vec<&str> = reflected.iter().map(|f| f.name.as_str()).collect();
    let members: Vec<&syn::Ident> = reflected.iter().map(|f| f.member).collect();
    let skipped_members = skipped.iter().map(|f| f.member);

    // from_value: either "start from Default and apply" or "every field required".
    let from_value = if default {
        quote! {
            let mut out = <Self as ::core::default::Default>::default();
            ::lg_reflect::Reflect::apply(&mut out, value)?;
            ::core::result::Result::Ok(out)
        }
    } else {
        // Temporaries named by index (`__f0`), so a field called `map` or `value` can't
        // clash with our own local variables.
        let temps: Vec<syn::Ident> = (0..reflected.len())
            .map(|i| format_ident!("__f{}", i))
            .collect();
        let tys = reflected.iter().map(|f| f.ty);
        let checks = reflected
            .iter()
            .zip(&temps)
            .map(|(f, t)| range_check(&f.attrs, &quote!(&#t), &f.name));
        quote! {
            let map = ::lg_reflect::__private::expect_map(value, #type_name)?;
            ::lg_reflect::__private::check_keys(map, &[#(#names),*], #type_name)?;
            ::lg_reflect::__private::check_required(map, &[#(#names),*], #type_name)?;
            #( let #temps: #tys = ::lg_reflect::__private::field(map, #names)?; #checks )*
            ::core::result::Result::Ok(Self {
                #( #members: #temps, )*
                #( #skipped_members: ::core::default::Default::default(), )*
            })
        }
    };

    let apply_fields = reflected.iter().map(|f| {
        let member = f.member;
        let name = &f.name;
        let check = range_check(&f.attrs, &quote!(&self.#member), name);
        quote! {
            if ::lg_reflect::__private::apply_field(&mut self.#member, map, #name)? { #check }
        }
    });

    Ok(quote! {
        fn schema() -> ::lg_reflect::Schema {
            ::lg_reflect::Schema {
                name: ::std::string::String::from(#type_name),
                docs: #docs,
                kind: ::lg_reflect::SchemaKind::Struct {
                    fields: ::std::vec![#(#field_schemas),*],
                    partial: #default,
                },
            }
        }

        fn to_value(&self) -> ::lg_reflect::Value {
            #[allow(unused_mut)]
            let mut map = ::lg_reflect::Map::new();
            #( map.insert(#names, ::lg_reflect::Reflect::to_value(&self.#members)); )*
            ::lg_reflect::Value::Map(map)
        }

        fn from_value(value: &::lg_reflect::Value) -> ::core::result::Result<Self, ::lg_reflect::ReflectError> {
            #from_value
        }

        fn apply(&mut self, patch: &::lg_reflect::Value) -> ::core::result::Result<(), ::lg_reflect::ReflectError> {
            let map = ::lg_reflect::__private::expect_map(patch, #type_name)?;
            ::lg_reflect::__private::check_keys(map, &[#(#names),*], #type_name)?;
            #( #apply_fields )*
            ::core::result::Result::Ok(())
        }
    })
}

/// `struct Meters(f32);` -> transparent: same value and schema shape as the inner type.
fn newtype_struct(
    fields: &Fields,
    type_name: &str,
    type_docs: Option<String>,
) -> syn::Result<TokenStream2> {
    let field = fields.iter().next().expect("one field");
    let attrs = field_attrs(&field.attrs)?;
    if attrs.skip || attrs.readonly {
        return Err(syn::Error::new_spanned(
            field,
            "`skip` / `readonly` are not supported on the field of a newtype struct",
        ));
    }
    let ty = &field.ty;
    let docs = opt_string(type_docs);
    let check = range_check(&attrs, &quote!(&self.0), "0");
    let check_new = range_check(&attrs, &quote!(&out.0), "0");
    Ok(quote! {
        fn schema() -> ::lg_reflect::Schema {
            let inner = <#ty as ::lg_reflect::Reflect>::schema();
            let docs: ::core::option::Option<::std::string::String> = #docs;
            ::lg_reflect::Schema {
                name: ::std::string::String::from(#type_name),
                docs: docs.or(inner.docs),
                kind: inner.kind,
            }
        }

        fn to_value(&self) -> ::lg_reflect::Value {
            ::lg_reflect::Reflect::to_value(&self.0)
        }

        fn from_value(value: &::lg_reflect::Value) -> ::core::result::Result<Self, ::lg_reflect::ReflectError> {
            let out = Self(<#ty as ::lg_reflect::Reflect>::from_value(value)?);
            #check_new
            ::core::result::Result::Ok(out)
        }

        fn apply(&mut self, patch: &::lg_reflect::Value) -> ::core::result::Result<(), ::lg_reflect::ReflectError> {
            ::lg_reflect::Reflect::apply(&mut self.0, patch)?;
            #check
            ::core::result::Result::Ok(())
        }
    })
}

/// `struct Pair(f32, f32);` -> an array `[a, b]`.
fn tuple_struct(
    fields: &Fields,
    type_name: &str,
    type_docs: Option<String>,
) -> syn::Result<TokenStream2> {
    for f in fields {
        if field_attrs(&f.attrs)?.any() {
            return Err(syn::Error::new_spanned(
                f,
                "#[reflect(..)] field options are not supported on tuple structs; use named fields",
            ));
        }
    }
    let tys: Vec<&Type> = fields.iter().map(|f| &f.ty).collect();
    let len = tys.len();
    let idx: Vec<syn::Index> = (0..len).map(syn::Index::from).collect();
    let idx_str: Vec<String> = (0..len).map(|i| i.to_string()).collect();
    let docs = opt_string(type_docs);
    Ok(quote! {
        fn schema() -> ::lg_reflect::Schema {
            ::lg_reflect::Schema {
                name: ::std::string::String::from(#type_name),
                docs: #docs,
                kind: ::lg_reflect::SchemaKind::Tuple {
                    items: ::std::vec![#( <#tys as ::lg_reflect::Reflect>::schema() ),*],
                },
            }
        }

        fn to_value(&self) -> ::lg_reflect::Value {
            ::lg_reflect::Value::List(::std::vec![#( ::lg_reflect::Reflect::to_value(&self.#idx) ),*])
        }

        fn from_value(value: &::lg_reflect::Value) -> ::core::result::Result<Self, ::lg_reflect::ReflectError> {
            let items = ::lg_reflect::__private::expect_list(value, #len, #type_name)?;
            ::core::result::Result::Ok(Self(#(
                <#tys as ::lg_reflect::Reflect>::from_value(&items[#idx]).map_err(|e| e.at(#idx_str))?
            ),*))
        }

        fn apply(&mut self, patch: &::lg_reflect::Value) -> ::core::result::Result<(), ::lg_reflect::ReflectError> {
            let items = ::lg_reflect::__private::expect_list(patch, #len, #type_name)?;
            #( ::lg_reflect::Reflect::apply(&mut self.#idx, &items[#idx]).map_err(|e| e.at(#idx_str))?; )*
            ::core::result::Result::Ok(())
        }
    })
}

/// `struct Enemy;` -> `{}` (tag components).
fn unit_struct(type_name: &str, type_docs: Option<String>) -> TokenStream2 {
    let docs = opt_string(type_docs);
    quote! {
        fn schema() -> ::lg_reflect::Schema {
            ::lg_reflect::Schema {
                name: ::std::string::String::from(#type_name),
                docs: #docs,
                kind: ::lg_reflect::SchemaKind::Struct { fields: ::std::vec::Vec::new(), partial: true },
            }
        }

        fn to_value(&self) -> ::lg_reflect::Value {
            ::lg_reflect::Value::Map(::lg_reflect::Map::new())
        }

        fn from_value(value: &::lg_reflect::Value) -> ::core::result::Result<Self, ::lg_reflect::ReflectError> {
            // Accept `{}` or `null`.
            if let ::lg_reflect::Value::Map(map) = value {
                ::lg_reflect::__private::check_keys(map, &[], #type_name)?;
            } else if *value != ::lg_reflect::Value::Null {
                return ::core::result::Result::Err(::lg_reflect::ReflectError::type_mismatch(
                    concat!("an empty object {} for ", #type_name), value));
            }
            ::core::result::Result::Ok(Self)
        }
    }
}

fn enumeration(
    e: &syn::DataEnum,
    type_name: &str,
    type_docs: Option<String>,
) -> syn::Result<TokenStream2> {
    let type_docs = opt_string(type_docs);
    let mut variant_schemas = Vec::new();
    let mut to_value_arms = Vec::new();
    let mut from_string_arms = Vec::new();
    let mut from_map_arms = Vec::new();
    let mut data_names = Vec::new();
    let all_names: Vec<String> = e.variants.iter().map(|v| v.ident.to_string()).collect();

    for v in &e.variants {
        let vident = &v.ident;
        let vname = vident.to_string();
        let vdocs = opt_string(docs(&v.attrs));
        for f in &v.fields {
            if field_attrs(&f.attrs)?.any() {
                return Err(syn::Error::new_spanned(
                    f,
                    "#[reflect(..)] field options are not supported inside enum variants yet",
                ));
            }
        }
        match &v.fields {
            Fields::Unit => {
                variant_schemas.push(quote! {
                    ::lg_reflect::VariantSchema {
                        name: ::std::string::String::from(#vname), docs: #vdocs,
                        data: ::lg_reflect::VariantData::Unit,
                    }
                });
                to_value_arms.push(quote! {
                    Self::#vident => ::lg_reflect::Value::String(::std::string::String::from(#vname)),
                });
                from_string_arms.push(quote!(#vname => ::core::result::Result::Ok(Self::#vident),));
                from_map_arms.push(quote!(#vname => ::core::result::Result::Ok(Self::#vident),));
            }
            Fields::Unnamed(f) => {
                data_names.push(vname.clone());
                let tys: Vec<&Type> = f.unnamed.iter().map(|f| &f.ty).collect();
                let binds: Vec<syn::Ident> =
                    (0..tys.len()).map(|i| format_ident!("__f{}", i)).collect();
                variant_schemas.push(quote! {
                    ::lg_reflect::VariantSchema {
                        name: ::std::string::String::from(#vname), docs: #vdocs,
                        data: ::lg_reflect::VariantData::Tuple(::std::vec![
                            #( <#tys as ::lg_reflect::Reflect>::schema() ),*
                        ]),
                    }
                });
                if tys.len() == 1 {
                    let ty = tys[0];
                    to_value_arms.push(quote! {
                        Self::#vident(__f0) => {
                            let mut m = ::lg_reflect::Map::new();
                            m.insert(#vname, ::lg_reflect::Reflect::to_value(__f0));
                            ::lg_reflect::Value::Map(m)
                        }
                    });
                    from_map_arms.push(quote! {
                        #vname => ::core::result::Result::Ok(Self::#vident(
                            <#ty as ::lg_reflect::Reflect>::from_value(data).map_err(|e| e.at(#vname))?
                        )),
                    });
                } else {
                    let len = tys.len();
                    let idx: Vec<usize> = (0..len).collect();
                    let idx_str: Vec<String> = idx.iter().map(ToString::to_string).collect();
                    to_value_arms.push(quote! {
                        Self::#vident(#(#binds),*) => {
                            let mut m = ::lg_reflect::Map::new();
                            m.insert(#vname, ::lg_reflect::Value::List(::std::vec![
                                #( ::lg_reflect::Reflect::to_value(#binds) ),*
                            ]));
                            ::lg_reflect::Value::Map(m)
                        }
                    });
                    from_map_arms.push(quote! {
                        #vname => {
                            let items = ::lg_reflect::__private::expect_list(data, #len, #vname)
                                .map_err(|e| e.at(#vname))?;
                            ::core::result::Result::Ok(Self::#vident(#(
                                <#tys as ::lg_reflect::Reflect>::from_value(&items[#idx])
                                    .map_err(|e| e.at(#idx_str).at(#vname))?
                            ),*))
                        }
                    });
                }
            }
            Fields::Named(_) => {
                data_names.push(vname.clone());
                let fields = named_fields(&v.fields)?;
                let schemas = fields.iter().map(field_schema_tokens);
                let members: Vec<&syn::Ident> = fields.iter().map(|f| f.member).collect();
                let names: Vec<&str> = fields.iter().map(|f| f.name.as_str()).collect();
                let binds: Vec<syn::Ident> = (0..fields.len())
                    .map(|i| format_ident!("__f{}", i))
                    .collect();
                variant_schemas.push(quote! {
                    ::lg_reflect::VariantSchema {
                        name: ::std::string::String::from(#vname), docs: #vdocs,
                        data: ::lg_reflect::VariantData::Struct(::std::vec![#(#schemas),*]),
                    }
                });
                to_value_arms.push(quote! {
                    Self::#vident { #(#members: #binds),* } => {
                        #[allow(unused_mut)]
                        let mut inner = ::lg_reflect::Map::new();
                        #( inner.insert(#names, ::lg_reflect::Reflect::to_value(#binds)); )*
                        let mut m = ::lg_reflect::Map::new();
                        m.insert(#vname, ::lg_reflect::Value::Map(inner));
                        ::lg_reflect::Value::Map(m)
                    }
                });
                from_map_arms.push(quote! {
                    #vname => {
                        let fm = ::lg_reflect::__private::expect_map(data, #vname).map_err(|e| e.at(#vname))?;
                        ::lg_reflect::__private::check_keys(fm, &[#(#names),*], #vname).map_err(|e| e.at(#vname))?;
                        ::lg_reflect::__private::check_required(fm, &[#(#names),*], #vname).map_err(|e| e.at(#vname))?;
                        ::core::result::Result::Ok(Self::#vident {
                            #( #members: ::lg_reflect::__private::field(fm, #names).map_err(|e| e.at(#vname))?, )*
                        })
                    }
                });
            }
        }
    }

    let needs_data_arm = if data_names.is_empty() {
        quote!()
    } else {
        quote! {
            #(#data_names)|* => ::core::result::Result::Err(
                ::lg_reflect::__private::variant_needs_data(s, #type_name)),
        }
    };

    Ok(quote! {
        fn schema() -> ::lg_reflect::Schema {
            ::lg_reflect::Schema {
                name: ::std::string::String::from(#type_name),
                docs: #type_docs,
                kind: ::lg_reflect::SchemaKind::Enum {
                    variants: ::std::vec![#(#variant_schemas),*],
                },
            }
        }

        fn to_value(&self) -> ::lg_reflect::Value {
            match self {
                #(#to_value_arms)*
            }
        }

        fn from_value(value: &::lg_reflect::Value) -> ::core::result::Result<Self, ::lg_reflect::ReflectError> {
            const VARIANTS: &[&str] = &[#(#all_names),*];
            match value {
                ::lg_reflect::Value::String(s) => match s.as_str() {
                    #(#from_string_arms)*
                    #needs_data_arm
                    other => ::core::result::Result::Err(
                        ::lg_reflect::__private::unknown_variant(other, VARIANTS, #type_name)),
                },
                ::lg_reflect::Value::Map(m) if m.len() == 1 => {
                    let (tag, data) = m.iter().next().expect("one entry");
                    let _ = data; // unused when every variant is a unit variant
                    match tag {
                        #(#from_map_arms)*
                        other => ::core::result::Result::Err(
                            ::lg_reflect::__private::unknown_variant(other, VARIANTS, #type_name)),
                    }
                }
                other => ::core::result::Result::Err(
                    ::lg_reflect::__private::bad_enum_value(other, #type_name)),
            }
        }
    })
}
