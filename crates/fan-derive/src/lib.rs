//! `#[derive(IntoFan, TryFromFan)]` 过程宏。
//!
//! 在命名结构体上生成 fan-object 编解码 trait 实现：
//!
//! ```ignore
//! #[derive(fan_derive::IntoFan, fan_derive::TryFromFan)]
//! #[fan(type_name = "user")]
//! struct User {
//!     #[fan(rename = "name")]
//!     name: String,
//!     age: i64,
//! }
//! ```
//!
//! 生成代码依赖 `fan_object` 在作用域中（与 serde derive 同款约定）。
//! 仅支持命名结构体；枚举、元组结构体、union 在编译期拒绝。

use proc_macro::TokenStream;
use quote::quote;
use syn::{parse_macro_input, Data, DeriveInput, Fields, LitStr};

/// 容器级与字段级属性解析结果。
struct ContainerAttrs {
    /// `#[fan(type_name = "user")]`，模型级原生契约名。
    type_name: Option<String>,
}

struct FieldAttrs {
    /// `#[fan(rename = "k")]` 覆盖契约键；默认用字段名。
    rename: Option<String>,
    /// `#[fan(skip)]` 跳过该字段。
    skip: bool,
}

fn parse_container_attrs(input: &DeriveInput) -> syn::Result<ContainerAttrs> {
    let mut type_name = None;
    for attr in &input.attrs {
        if !attr.path().is_ident("fan") {
            continue;
        }
        attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("type_name") {
                let value = meta.value()?;
                let lit: LitStr = value.parse()?;
                type_name = Some(lit.value());
                Ok(())
            } else {
                Err(meta.error("仅支持 type_name = \"...\""))
            }
        })?;
    }
    Ok(ContainerAttrs { type_name })
}

fn parse_field_attrs(field: &syn::Field) -> syn::Result<FieldAttrs> {
    let mut rename = None;
    let mut skip = false;
    for attr in &field.attrs {
        if !attr.path().is_ident("fan") {
            continue;
        }
        attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("rename") {
                let value = meta.value()?;
                let lit: LitStr = value.parse()?;
                rename = Some(lit.value());
                Ok(())
            } else if meta.path.is_ident("skip") {
                skip = true;
                Ok(())
            } else {
                Err(meta.error("仅支持 rename = \"...\" 与 skip"))
            }
        })?;
    }
    Ok(FieldAttrs { rename, skip })
}

/// 提取命名结构体字段，不支持的形态编译期拒绝。
fn named_fields(input: &DeriveInput) -> syn::Result<Vec<&syn::Field>> {
    match &input.data {
        Data::Struct(data) => match &data.fields {
            Fields::Named(named) => Ok(named.named.iter().collect()),
            Fields::Unnamed(_) => Err(syn::Error::new_spanned(
                input,
                "fan 编解码 derive 仅支持命名结构体，不支持元组结构体",
            )),
            Fields::Unit => Err(syn::Error::new_spanned(
                input,
                "fan 编解码 derive 不支持单元结构体",
            )),
        },
        Data::Enum(_) => Err(syn::Error::new_spanned(
            input,
            "fan 编解码 derive 暂不支持枚举",
        )),
        Data::Union(_) => Err(syn::Error::new_spanned(
            input,
            "fan 编解码 derive 不支持 union",
        )),
    }
}

fn require_type_name(input: &DeriveInput, attrs: &ContainerAttrs) -> syn::Result<String> {
    attrs.type_name.clone().ok_or_else(|| {
        syn::Error::new_spanned(
            input,
            "需要容器属性 #[fan(type_name = \"原生类型名\")] 以关联凡模型",
        )
    })
}

#[proc_macro_derive(IntoFan, attributes(fan))]
pub fn derive_into_fan(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    let name = &input.ident;
    let (impl_generics, ty_generics, where_clause) = input.generics.split_for_impl();

    let expanded = (|| -> syn::Result<proc_macro2::TokenStream> {
        let attrs = parse_container_attrs(&input)?;
        let _type_name = require_type_name(&input, &attrs)?;
        let fields = named_fields(&input)?;

        let mut writes = Vec::new();
        for field in fields {
            let fa = parse_field_attrs(field)?;
            if fa.skip {
                continue;
            }
            let ident = field.ident.as_ref().unwrap();
            let key = fa.rename.unwrap_or_else(|| ident.to_string());
            writes.push(quote! {
                {
                    let __fan_decl = ::fan_object::codec::resolve_field(__fan_class, #key)
                        .unwrap_or_else(|| ::std::panic!(
                            "模型 {} 缺少契约键 {} 对应的字段", __fan_class.name, #key
                        ));
                    __fan_instance.set(
                        __fan_decl.name.clone(),
                        ::fan_object::codec::IntoFan::into_fan(self.#ident, __fan_class),
                    );
                }
            });
        }

        Ok(quote! {
            impl #impl_generics ::fan_object::codec::IntoFan for #name #ty_generics #where_clause {
                fn into_fan(self, __fan_class: &::fan_object::Class) -> ::fan_object::Object {
                    let __fan_instance = ::fan_object::codec::new_instance(__fan_class);
                    #(#writes)*
                    ::fan_object::Object::Instance(::std::rc::Rc::new(__fan_instance))
                }
            }
        })
    })();

    match expanded {
        Ok(ts) => ts.into(),
        Err(e) => e.to_compile_error().into(),
    }
}

#[proc_macro_derive(TryFromFan, attributes(fan))]
pub fn derive_try_from_fan(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    let name = &input.ident;
    let (impl_generics, ty_generics, where_clause) = input.generics.split_for_impl();

    let expanded = (|| -> syn::Result<proc_macro2::TokenStream> {
        let attrs = parse_container_attrs(&input)?;
        let type_name = require_type_name(&input, &attrs)?;
        let fields = named_fields(&input)?;

        let mut reads = Vec::new();
        for field in fields {
            let fa = parse_field_attrs(field)?;
            let ident = field.ident.as_ref().unwrap();
            if fa.skip {
                reads.push(quote! { #ident: ::std::default::Default::default() });
                continue;
            }
            let key = fa.rename.unwrap_or_else(|| ident.to_string());
            let context = format!("字段 {key}");
            reads.push(quote! {
                #ident: {
                    let __fan_value = ::fan_object::codec::read_by_contract(&__fan_instance, #key)
                        .ok_or_else(|| ::std::format!(
                            "{} 缺少契约键 {}（模型 {}）", #context, #key, __fan_instance.class.name
                        ))?;
                    <_ as ::fan_object::codec::TryFromFan>::try_from_fan(&__fan_value)
                        .map_err(|e| ::std::format!("{}：{e}", #context))?
                }
            });
        }

        Ok(quote! {
            impl #impl_generics ::fan_object::codec::TryFromFan for #name #ty_generics #where_clause {
                fn try_from_fan(obj: &::fan_object::Object) -> ::std::result::Result<Self, ::std::string::String> {
                    let __fan_instance = match obj {
                        ::fan_object::Object::Instance(inst) => ::std::clone::Clone::clone(inst),
                        other => return ::std::result::Result::Err(
                            ::fan_object::codec::type_mismatch(
                                &::std::format!("{} 解码", #type_name), "模型实例", other
                            )
                        ),
                    };
                    ::fan_object::codec::check_native_name(&__fan_instance, #type_name, &::std::format!("{} 解码", #type_name))?;                    ::std::result::Result::Ok(Self { #(#reads),* })
                }
            }
        })
    })();

    match expanded {
        Ok(ts) => ts.into(),
        Err(e) => e.to_compile_error().into(),
    }
}
