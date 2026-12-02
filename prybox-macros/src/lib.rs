//! Procedural macros for prybox. Depend on `prybox`, which re-exports them.
//!
//! - `discover!()`, placed once in `src/lib.rs`, reads the crate's source and generates what lets
//!   scripts reach the app: glue for each `#[model]` (writes through the model, relations, scopes,
//!   factories, methods), and registrations for jobs, container services, events, notifications,
//!   and configuration sections.
//! - `#[expose]` registers a function, or an `impl` block's methods, so scripts can call them.
//!
//! Both only register static data. Nothing runs unless a prybox session starts.

use std::path::{Path, PathBuf};

use proc_macro::TokenStream;
use proc_macro2::{Span, TokenStream as TokenStream2};
use quote::{format_ident, quote};
use syn::ext::IdentExt as _;
use syn::spanned::Spanned as _;
use syn::{
    Attribute, Fields, FnArg, GenericArgument, Ident, Item, ItemFn, LitStr, Pat, PathArguments, ReturnType, Type,
};

// =================================================================================================
// Models: the glue `discover!()` generates for each `#[model]`
// =================================================================================================

/// The attributes that make a `#[model]` field a relation, as `laravel-rust-model-macros` reads
/// them.
const RELATION_ATTRIBUTES: &[&str] = &[
    "belongs_to",
    "has_one",
    "has_many",
    "belongs_to_many",
    "morph_to",
    "morph_one",
    "morph_many",
    "morph_to_many",
    "morphed_by_many",
    "has_one_through",
    "has_many_through",
];

/// What the crate holds for models: the models themselves, and what scripts reach through them.
#[derive(Default)]
struct Scan {
    models: Vec<Model>,
    /// `#[factory(User)] struct UserFactory`, as `("User", "UserFactory")`.
    factories: Vec<(String, String)>,
    /// The state methods (`pub fn name(self) -> Self`) of each type with an inherent `impl`.
    states: Vec<(String, String)>,
    /// Scopes on each type: `(type, scope, is a builder scope)`.
    scopes: Vec<(String, String, bool)>,
    /// Functions in each type's inherent `impl` blocks: the type, the function, and how deep the
    /// block's module is below the macro's.
    methods: Vec<(String, syn::ImplItemFn, usize)>,
    /// Types that derive `Deserialize`, which scripts can pass to methods.
    deserializable: Vec<String>,
}

#[derive(Clone)]
struct Model {
    /// `self::book::Book`.
    path: TokenStream2,
    name: String,
    cfgs: Vec<Attribute>,
    columns: Vec<Column>,
    relations: Vec<(Ident, String, Vec<Attribute>)>,
}

#[derive(Clone)]
struct Column {
    ident: Ident,
    name: String,
    /// The field's name in the model's JSON, after serde's `rename` and `rename_all`.
    record_name: String,
    is_key: bool,
    /// An `#[embed]` field, which spreads a struct over several columns.
    embedded: bool,
    /// `PasswordHash`, `RememberToken`, or `Encrypted`, with the `Option` it may be in.
    secret: Option<Secret>,
    cfgs: Vec<Attribute>,
}

#[derive(Clone)]
struct Secret {
    kind: String,
    optional: bool,
}

/// The glue that lets scripts drive each model in `scan`: its `PryModel` implementation and its
/// registration. `discover!()` builds the scan.
fn generate_models(scan: &Scan) -> TokenStream2 {
    let model_names: Vec<String> = scan.models.iter().map(|model| model.name.clone()).collect();
    let mut errors: Option<syn::Error> = None;

    let p = quote!(::prybox::__private);
    let mut output = TokenStream2::new();

    for model in &scan.models {
        let Model {
            path,
            name,
            cfgs,
            columns,
            relations,
        } = model;
        let (factories, states, scopes) = (&scan.factories, &scan.states, &scan.scopes);
        let methods = match model_methods(&scan, model, &model_names) {
            Ok(methods) => methods,
            Err(error) => {
                match &mut errors {
                    Some(errors) => errors.combine(error),
                    None => errors = Some(error),
                }
                ModelMethods::default()
            }
        };
        let ModelMethods {
            infos: method_infos,
            arms: method_arms,
        } = methods;
        let key = columns
            .iter()
            .find(|column| column.is_key)
            .or_else(|| columns.iter().find(|column| column.ident == "id"));
        let record_key = key.map_or_else(|| "id".to_owned(), |column| column.record_name.clone());
        let key = key.map_or_else(|| "id".to_owned(), |column| column.name.clone());
        let secret_columns: Vec<&str> = columns
            .iter()
            .filter(|column| column.secret.is_some())
            .map(|column| column.name.as_str())
            .collect();
        let column_names: Vec<&str> = columns.iter().map(|column| column.name.as_str()).collect();
        let relation_names: Vec<&str> = relations.iter().map(|(_, name, _)| name.as_str()).collect();

        let create_arms = columns.iter().map(|column| setter_arm(column, &quote!(create), &p));
        let factory = factories.iter().find(|(model, _)| model == name).map(|(_, factory)| {
            let state_names: Vec<&str> =
                states.iter().filter(|(owner, _)| owner == factory).map(|(_, state)| state.as_str()).collect();
            let state_idents = state_names.iter().map(|state| Ident::new_raw(state, Span::call_site()));
            quote! {
                const HAS_FACTORY: bool = true;
                const FACTORY_STATES: &'static [&'static str] = &[#(#state_names),*];

                fn __factory(
                    count: ::core::option::Option<usize>,
                    states: ::std::vec::Vec<::std::string::String>,
                    values: #p::Map<::std::string::String, #p::Json>,
                ) -> #p::BoxFuture<'static, ::laravel::Result<::std::vec::Vec<Self>>> {
                    ::std::boxed::Box::pin(async move {
                        // Check the overrides before creating anything...
                        let _ = <Self as #p::PryModel>::__fill(<Self>::create(), values.clone())?;
                        let mut factory = <Self>::factory();
                        for state in &states {
                            factory = match state.as_str() {
                                #(#state_names => factory.#state_idents(),)*
                                other => return ::core::result::Result::Err(#p::unknown_state(
                                    #name, other, <Self as #p::PryModel>::FACTORY_STATES,
                                )),
                            };
                        }
                        if !values.is_empty() {
                            factory = factory.state(move |create, _| {
                                <Self as #p::PryModel>::__fill(create, values.clone()).expect("prybox checked these values")
                            });
                        }
                        match count {
                            ::core::option::Option::None => ::core::result::Result::Ok(::std::vec![factory.create().await?]),
                            ::core::option::Option::Some(count) => factory.count(count).create().await,
                        }
                    })
                }
            }
        });
        let update_arms = columns.iter().map(|column| setter_arm(column, &quote!(update), &p));
        let load_arms = relations.iter().map(|(ident, name, cfgs)| {
            quote! { #(#cfgs)* #name => (&#p::Load(<Self>::#ident)).load(models), }
        });
        let relation_arms = relations.iter().map(|(ident, name, cfgs)| {
            quote! { #(#cfgs)* #name => (&#p::Relate::<Self, _>::new(<Self>::#ident)).handle(), }
        });
        let with_count_arms = relations.iter().map(|(ident, name, cfgs)| {
            quote! { #(#cfgs)* #name => (&#p::Count::<Self, _>::new(<Self>::#ident)).with_count(query), }
        });
        let condition_scopes: Vec<&str> = scopes
            .iter()
            .filter(|(owner, _, builder)| owner == name && !builder)
            .map(|(_, scope, _)| scope.as_str())
            .collect();
        let builder_scopes: Vec<&str> = scopes
            .iter()
            .filter(|(owner, _, builder)| owner == name && *builder)
            .map(|(_, scope, _)| scope.as_str())
            .collect();
        let condition_idents = condition_scopes
            .iter()
            .map(|scope| Ident::new_raw(scope, Span::call_site()));
        let builder_idents = builder_scopes
            .iter()
            .map(|scope| Ident::new_raw(scope, Span::call_site()));

        output.extend(quote! {
            #(#cfgs)*
            const _: () = {
                #[allow(unused_imports)]
                use #p::{LoadEager as _, LoadFallback as _, ParseDeserialize as _, ParseFallback as _, RelateFallback as _, RelateHandle as _};
                #[allow(unused_imports)]
                use #p::{FailDisplay as _, FailFallback as _, FailInto as _, ShowFallback as _, ShowModel as _, ShowModels as _, ShowOptionalModel as _, ShowSerialize as _};
                #[allow(unused_imports)]
                use #p::{ActAsFallback as _, ActAsUser as _, CountFallback as _, CountRelation as _};

                impl #p::PryModel for #path {
                    const NAME: &'static str = #name;
                    const KEY: &'static str = #key;
                    const RECORD_KEY: &'static str = #record_key;
                    const SECRET_COLUMNS: &'static [&'static str] = &[#(#secret_columns),*];
                    const RELATIONS: &'static [&'static str] = &[#(#relation_names),*];
                    const COLUMNS: &'static [&'static str] = &[#(#column_names),*];

                    fn __query() -> ::laravel::db::Builder<Self> {
                        <Self>::query()
                    }

                    fn __fill(
                        create: <Self as ::laravel::model::Model>::Create,
                        values: #p::Map<::std::string::String, #p::Json>,
                    ) -> ::laravel::Result<<Self as ::laravel::model::Model>::Create> {
                        let mut create = create;
                        for (column, value) in values {
                            create = match column.as_str() {
                                #(#create_arms)*
                                other => return ::core::result::Result::Err(#p::unknown_column(
                                    #name, other, <Self as #p::PryModel>::COLUMNS,
                                )),
                            };
                        }
                        ::core::result::Result::Ok(create)
                    }

                    fn __create(values: #p::Map<::std::string::String, #p::Json>)
                        -> #p::BoxFuture<'static, ::laravel::Result<Self>>
                    {
                        ::std::boxed::Box::pin(async move { <Self as #p::PryModel>::__fill(<Self>::create(), values)?.await })
                    }

                    #factory

                    fn __update(&mut self, values: #p::Map<::std::string::String, #p::Json>)
                        -> #p::BoxFuture<'_, ::laravel::Result<()>>
                    {
                        ::std::boxed::Box::pin(async move {
                            let mut update = self.update();
                            for (column, value) in values {
                                update = match column.as_str() {
                                    #(#update_arms)*
                                    other => return ::core::result::Result::Err(#p::unknown_column(
                                        #name, other, <Self as #p::PryModel>::COLUMNS,
                                    )),
                                };
                            }
                            let _ = update.await?;
                            ::core::result::Result::Ok(())
                        })
                    }

                    fn __delete(self) -> #p::BoxFuture<'static, ::laravel::Result<()>> {
                        ::std::boxed::Box::pin(<Self>::delete(self))
                    }

                    const CONDITION_SCOPES: &'static [&'static str] = &[#(#condition_scopes),*];
                    const BUILDER_SCOPES: &'static [&'static str] = &[#(#builder_scopes),*];

                    fn __pry_condition_scope(name: &str) -> ::core::option::Option<::laravel::db::Condition> {
                        match name {
                            #(#condition_scopes => ::core::option::Option::Some(<Self>::#condition_idents()),)*
                            _ => ::core::option::Option::None,
                        }
                    }

                    fn __pry_builder_scope(name: &str, query: ::laravel::db::Builder<Self>) -> ::laravel::Result<::laravel::db::Builder<Self>> {
                        match name {
                            #(#builder_scopes => ::core::result::Result::Ok(<Self>::#builder_idents(query)),)*
                            other => ::core::result::Result::Err(::laravel::Error::msg(::std::format!(
                                "`{}` has no builder scope `{}`", #name, other
                            ))),
                        }
                    }

                    fn __pry_with_count(
                        query: ::laravel::db::Builder<Self>,
                        relation: &str,
                    ) -> ::laravel::Result<::laravel::db::Builder<Self>> {
                        match relation {
                            #(#with_count_arms)*
                            other => ::core::result::Result::Err(#p::unknown_relation(#name, other)),
                        }
                    }

                    fn __pry_authenticatable() -> bool {
                        (&#p::ActAs::<Self>::new()).authenticatable()
                    }

                    fn __pry_acting_as(
                        request: ::laravel::testing::TestRequest,
                        key: #p::Json,
                    ) -> #p::BoxFuture<'static, ::laravel::Result<::laravel::testing::TestRequest>> {
                        (&#p::ActAs::<Self>::new()).acting_as(request, key)
                    }

                    const METHODS: &'static [#p::ModelMethod] = &[#(#method_infos),*];

                    #[allow(unused_variables, clippy::needless_borrow)]
                    fn __pry_call(
                        __app: ::laravel::Application,
                        key: ::core::option::Option<#p::Json>,
                        method: ::std::string::String,
                        __args: ::std::vec::Vec<#p::Json>,
                    ) -> #p::BoxFuture<'static, ::laravel::Result<(#p::Json, ::core::option::Option<#p::Json>)>> {
                        ::std::boxed::Box::pin(async move {
                            let key = key.unwrap_or(#p::Json::Null);
                            match method.as_str() {
                                #(#method_arms)*
                                other => ::core::result::Result::Err(::laravel::Error::msg(::std::format!(
                                    "`{}` has no method `{}` scripts can call", #name, other
                                ))),
                            }
                        })
                    }

                    fn __pry_relation(name: &str) -> ::core::option::Option<#p::RelationHandle> {
                        match name {
                            #(#relation_arms)*
                            _ => ::core::option::Option::None,
                        }
                    }

                    fn __load<'a>(models: &'a mut ::std::vec::Vec<Self>, relation: &'a str)
                        -> #p::BoxFuture<'a, ::laravel::Result<()>>
                    {
                        match relation {
                            #(#load_arms)*
                            other => {
                                let error = #p::unknown_relation(#name, other);
                                ::std::boxed::Box::pin(async move { ::core::result::Result::Err(error) })
                            }
                        }
                    }
                }

                #p::inventory::submit! {
                    #p::ModelRegistration { ops: #p::ops::<#path> }
                }
            };
        });
    }

    if let Some(errors) = errors {
        output.extend(errors.to_compile_error());
    }
    output
}

/// A model's callable methods: their registrations and `__pry_call`'s match arms.
#[derive(Default)]
struct ModelMethods {
    infos: Vec<TokenStream2>,
    arms: Vec<TokenStream2>,
}

/// The names a record method can't take: the record's own methods, and its fields.
const RECORD_NAMES: &[&str] = &[
    "update",
    "delete",
    "refresh",
    "load",
    "notify",
    "toJSON",
    "toString",
    "valueOf",
    "constructor",
];

/// The methods in a model's inherent `impl` blocks that scripts may call: each `pub fn` taking
/// `&self` or `&mut self` as a record method, and associated functions marked
/// `#[prybox::expose]`. The rules match `discover!()`'s, so no method breaks the build.
fn model_methods(scan: &Scan, model: &Model, models: &[String]) -> syn::Result<ModelMethods> {
    let p = quote!(::prybox::__private);
    let mut found = ModelMethods::default();
    let mut errors: Option<syn::Error> = None;
    for (owner, method, depth) in &scan.methods {
        if owner != &model.name {
            continue;
        }
        let mut args = ExposeArgs::default();
        let mut marked = false;
        for attr in method.attrs.iter().filter(|attr| is_expose_attribute(attr)) {
            marked = true;
            let tokens = match &attr.meta {
                syn::Meta::List(list) => list.tokens.clone(),
                _ => TokenStream2::new(),
            };
            args = parse_expose_args(tokens, true)?;
        }
        if args.skip {
            continue;
        }
        let refuse = |spanned: &dyn quote::ToTokens, message: &str| -> syn::Result<()> {
            if marked {
                Err(syn::Error::new_spanned(spanned, message))
            } else {
                Ok(())
            }
        };
        let mut fail = |error: syn::Error| match &mut errors {
            Some(errors) => errors.combine(error),
            None => errors = Some(error),
        };

        let signature = &method.sig;
        let receiver = signature.receiver();
        let plain_reference = receiver.is_some_and(|r| r.reference.is_some() && r.colon_token.is_none());
        let mutable = receiver.is_some_and(|r| r.mutability.is_some());
        let check = (|| {
            if receiver.is_some() && !plain_reference {
                refuse(&signature.inputs, "a record method takes `&self` or `&mut self`")?;
                return Ok(false);
            }
            if receiver.is_none() && !marked {
                return Ok(false);
            }
            if !marked && !matches!(method.vis, syn::Visibility::Public(_)) {
                return Ok(false);
            }
            if !reaches(&method.vis, *depth) {
                refuse(
                    &method.vis,
                    "scripts reach only methods the crate root can call; make it `pub`",
                )?;
                return Ok(false);
            }
            if !signature.generics.params.is_empty() {
                refuse(&signature.generics, "`#[prybox::expose]` methods can't be generic")?;
                return Ok(false);
            }
            if let Some(unsafety) = &signature.unsafety {
                refuse(
                    unsafety,
                    "`#[prybox::expose]` can't call an `unsafe fn`: its caller has to uphold what it requires",
                )?;
                return Ok(false);
            }
            if matches!(&signature.output, ReturnType::Type(_, ty) if matches!(&**ty, Type::ImplTrait(_))) {
                refuse(&signature.output, "a method returning `impl Trait` can't be exposed")?;
                return Ok(false);
            }
            Ok(true)
        })();
        match check {
            Ok(true) => {}
            Ok(false) => continue,
            Err(error) => {
                fail(error);
                continue;
            }
        }

        let ident = &signature.ident;
        let rust_name = ident.unraw().to_string();
        let method_name = args.name.clone().unwrap_or_else(|| camel_case(&rust_name));
        // A record's fields and own methods keep their names...
        let on_record = receiver.is_some();
        let taken = on_record
            && (RECORD_NAMES.contains(&method_name.as_str())
                || model.columns.iter().any(|column| column.name == method_name)
                || model.relations.iter().any(|(_, relation, _)| relation == &method_name));
        if taken {
            if let Err(error) = refuse(
                ident,
                &format!("records already have `{method_name}`; rename it with `name = \"..\"`"),
            ) {
                fail(error);
            }
            continue;
        }
        let script_name = format!("{}.{method_name}", model.name);
        let Some(discovered) = (match discovered_params(signature, marked, &script_name, models, &scan.deserializable) {
            Ok(params) => params,
            Err(error) => {
                fail(error);
                continue;
            }
        }) else {
            continue;
        };
        let tie = discovered.tie(&quote!(<Self>::#ident), signature);
        let DiscoveredParams {
            mut bindings,
            call_arguments,
            params,
            ..
        } = discovered;
        bindings.insert(0, tie);

        let invoke = if on_record {
            let binding = if mutable {
                quote!(let mut __model)
            } else {
                quote!(let __model)
            };
            bindings.insert(
                0,
                quote!(#binding: Self = #p::find::<Self>(key, #script_name, "the record").await?;),
            );
            quote!(__model.#ident(#(#call_arguments),*))
        } else {
            quote!(<Self>::#ident(#(#call_arguments),*))
        };
        let result = discovered_result(signature, invoke, &script_name);
        let record = if mutable {
            quote!(::core::option::Option::Some(#p::model_json(&__model)?))
        } else {
            quote!(::core::option::Option::None)
        };
        found.arms.push(quote! {
            #method_name => {
                #(#bindings)*
                let __value = #result?;
                ::core::result::Result::Ok((__value, #record))
            }
        });
        let doc = doc_comment(&method.attrs);
        let read_only = args.read_only;
        found.infos.push(quote! {
            #p::ModelMethod { name: #method_name, read_only: #read_only, params: &[#(#params),*], doc: #doc, on_record: #on_record }
        });
    }
    match errors {
        Some(errors) => Err(errors),
        None => Ok(found),
    }
}

/// The match arm that sets `column` on a create or update builder from the script's JSON.
///
/// The value's type is inferred from the model's typed column constant (`Self::title`), never
/// written out, because the field's type is only in scope in the model's own file.
fn setter_arm(column: &Column, builder: &TokenStream2, p: &TokenStream2) -> TokenStream2 {
    let Column {
        ident,
        name,
        cfgs,
        secret,
        embedded,
        ..
    } = column;
    let parse = |parser: TokenStream2| quote!((&#parser).parse(<Self as #p::PryModel>::NAME, #name, value)?);

    let set = if *embedded {
        quote!(return ::core::result::Result::Err(#p::embedded(<Self as #p::PryModel>::NAME, #name)))
    } else {
        match secret {
            None => {
                let value = parse(quote!(#p::Parse::column(&<Self>::#ident)));
                quote!(#builder.#ident(#value))
            }
            // A secret column takes the plain value, which the model hashes or encrypts...
            Some(Secret { kind, optional: false }) => {
                let parser = if kind == "Encrypted" {
                    quote!(#p::encrypted(&<Self>::#ident))
                } else {
                    quote!(#p::secret_text(&<Self>::#ident))
                };
                let value = parse(parser);
                quote!(#builder.#ident(#value))
            }
            Some(Secret { kind, optional: true }) => {
                let parser = if kind == "Encrypted" {
                    quote!(#p::encrypted_optional(&<Self>::#ident))
                } else {
                    quote!(#p::secret_text_optional(&<Self>::#ident))
                };
                let value = parse(parser);
                quote! {
                    match #value {
                        ::core::option::Option::Some(plain) => #builder.#ident(plain),
                        ::core::option::Option::None => #builder.#ident(#p::none_of(&<Self>::#ident)),
                    }
                }
            }
        }
    };

    quote! { #(#cfgs)* #name => #set, }
}

fn manifest_dir() -> PathBuf {
    PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap_or_else(|_| ".".into()))
}

/// The file the macro is written in, or the first of `defaults` that exists.
fn invoking_file(defaults: &[&str], macro_name: &str) -> syn::Result<PathBuf> {
    if let Some(file) = proc_macro::Span::call_site().local_file() {
        let file = if file.is_relative() {
            std::env::current_dir().unwrap_or_default().join(file)
        } else {
            file
        };
        if file.exists() {
            return Ok(file);
        }
    }
    let manifest = manifest_dir();
    for candidate in defaults {
        let path = manifest.join(candidate);
        if path.exists() {
            return Ok(path);
        }
    }
    Err(syn::Error::new(
        Span::call_site(),
        format!(
            "can't tell which file `prybox::{macro_name}!()` is in; pass its path, as in `prybox::{macro_name}!(\"{}\")`",
            defaults[0]
        ),
    ))
}

/// The directory that holds a module file's child modules: `src/models` for `src/models/mod.rs`
/// or `src/models.rs`.
fn module_directory(file: &Path) -> PathBuf {
    let parent = file.parent().unwrap_or(Path::new(".")).to_path_buf();
    match file.file_stem().and_then(|stem| stem.to_str()) {
        Some("mod" | "lib" | "main") | None => parent,
        Some(stem) => parent.join(stem),
    }
}

/// Whether a method is marked `#[prybox::expose(skip)]`.
fn is_skipped(method: &syn::ImplItemFn) -> bool {
    method
        .attrs
        .iter()
        .filter(|attr| is_expose_attribute(attr))
        .any(|attr| match &attr.meta {
            syn::Meta::List(list) => parse_expose_args(list.tokens.clone(), true).is_ok_and(|args| args.skip),
            _ => false,
        })
}

/// Whether a method is a factory state a script may chain: visible outside its module, taking
/// only `self` by value, not generic or unsafe, and returning `Self`.
fn is_state_method(method: &syn::ImplItemFn, owner: &str) -> bool {
    let signature = &method.sig;
    if signature.unsafety.is_some() {
        return false;
    }
    let visible = !matches!(method.vis, syn::Visibility::Inherited);
    let only_self = signature.inputs.len() == 1
        && matches!(signature.inputs.first(), Some(FnArg::Receiver(receiver)) if receiver.reference.is_none());
    let returns_self = match &signature.output {
        ReturnType::Type(_, ty) => {
            matches!(&**ty, Type::Path(path) if path.path.is_ident("Self") || path.path.is_ident(owner))
        }
        ReturnType::Default => false,
    };
    visible && only_self && returns_self && signature.generics.params.is_empty() && signature.asyncness.is_none()
}

/// Whether a method is a scope scripts may use: a visible associated function that returns a
/// `Condition` and takes nothing (`Some(false)`), or takes and returns a `Builder` (`Some(true)`).
fn scope_kind(method: &syn::ImplItemFn, owner: &str) -> Option<bool> {
    let signature = &method.sig;
    if matches!(method.vis, syn::Visibility::Inherited)
        || !signature.generics.params.is_empty()
        || signature.asyncness.is_some()
        || signature.unsafety.is_some()
    {
        return None;
    }
    let returns = |name: &str| match &signature.output {
        ReturnType::Type(_, ty) => {
            matches!(&**ty, Type::Path(path) if path.path.segments.last().is_some_and(|s| s.ident == name))
        }
        ReturnType::Default => false,
    };
    // `Builder<Self>`, or `Builder<Model>` for this model, not another's...
    let own_builder = |ty: &Type| {
        let Type::Path(path) = ty else { return false };
        let Some(segment) = path.path.segments.last() else {
            return false;
        };
        let PathArguments::AngleBracketed(arguments) = &segment.arguments else {
            return false;
        };
        segment.ident == "Builder"
            && matches!(arguments.args.first(), Some(GenericArgument::Type(Type::Path(inner)))
                if inner.path.is_ident("Self") || inner.path.is_ident(owner))
    };
    match signature.inputs.iter().collect::<Vec<_>>().as_slice() {
        [] if returns("Condition") => Some(false),
        [FnArg::Typed(argument)] if returns("Builder") => {
            let ReturnType::Type(_, output) = &signature.output else {
                return None;
            };
            (own_builder(&argument.ty) && own_builder(output)).then_some(true)
        }
        _ => None,
    }
}

/// The file a `mod name;` declaration loads: its `#[path]`, `name.rs`, or `name/mod.rs`.
fn module_file(attrs: &[Attribute], directory: &Path, ident: &Ident) -> Option<PathBuf> {
    for attr in attrs {
        if attr.path().is_ident("path") {
            if let syn::Meta::NameValue(meta) = &attr.meta {
                if let syn::Expr::Lit(syn::ExprLit {
                    lit: syn::Lit::Str(path),
                    ..
                }) = &meta.value
                {
                    return Some(directory.join(path.value()));
                }
            }
        }
    }
    let name = ident.unraw().to_string();
    [
        directory.join(format!("{name}.rs")),
        directory.join(&name).join("mod.rs"),
    ]
    .into_iter()
    .find(|path| path.exists())
}

fn parse_model(item: &syn::ItemStruct, module: &[Ident], cfgs: Vec<Attribute>) -> Option<Model> {
    let Fields::Named(fields) = &item.fields else {
        return None;
    };
    if !item.generics.params.is_empty() {
        return None;
    }
    let rename_all = serde_value(&item.attrs, "rename_all");

    let mut columns = Vec::new();
    let mut relations = Vec::new();
    for field in &fields.named {
        let ident = field.ident.clone()?;
        let field_cfgs = cfg_attributes(&field.attrs);
        if let Some(_relation) = field
            .attrs
            .iter()
            .find(|attr| RELATION_ATTRIBUTES.iter().any(|name| last_segment_is(attr, name)))
        {
            // Laravel gives a relation's accessor its field's visibility, so the glue at the crate
            // root reaches only those visible there. A column's setters and constant have the
            // struct's, so every column counts, private ones too, which keeps a private secret
            // column guarded...
            if reaches(&field.vis, module.len()) {
                relations.push((ident.clone(), ident.unraw().to_string(), field_cfgs));
            }
            continue;
        }
        // Embeds take a value of their own type, like a column...
        let name = field
            .attrs
            .iter()
            .find(|attr| attr.path().is_ident("column"))
            .and_then(|attr| attr.parse_args::<LitStr>().ok())
            .map_or_else(|| ident.unraw().to_string(), |name| name.value());
        let is_key = field.attrs.iter().any(|attr| attr.path().is_ident("key"));
        let embedded = field.attrs.iter().any(|attr| attr.path().is_ident("embed"));
        let record_name = serde_value(&field.attrs, "rename")
            .unwrap_or_else(|| rename_case(&ident.unraw().to_string(), rename_all.as_deref()));
        columns.push(Column {
            secret: secret(&field.ty),
            ident,
            name,
            record_name,
            is_key,
            embedded,
            cfgs: field_cfgs,
        });
    }

    let ident = &item.ident;
    let path = if module.is_empty() {
        quote!(self::#ident)
    } else {
        quote!(self::#(#module)::*::#ident)
    };
    Some(Model {
        path,
        name: ident.unraw().to_string(),
        cfgs,
        columns,
        relations,
    })
}

/// The string a `#[serde(key = "..")]` attribute gives, such as `rename` or `rename_all`.
fn serde_value(attrs: &[Attribute], key: &str) -> Option<String> {
    attrs
        .iter()
        .filter(|attr| attr.path().is_ident("serde"))
        .find_map(|attr| {
            let mut found = None;
            let _ = attr.parse_nested_meta(|meta| {
                if meta.path.is_ident(key) {
                    if let Ok(value) = meta.value().and_then(|value| value.parse::<LitStr>()) {
                        found = Some(value.value());
                    }
                } else if meta.input.peek(syn::Token![=]) {
                    let _ = meta.value().and_then(|value| value.parse::<syn::Expr>());
                }
                Ok(())
            });
            found
        })
}

/// A snake_case field name as serde's `rename_all` spells it.
fn rename_case(field: &str, rule: Option<&str>) -> String {
    let words: Vec<&str> = field.split('_').filter(|word| !word.is_empty()).collect();
    let capital = |word: &str| {
        let mut chars = word.chars();
        chars
            .next()
            .map(|first| first.to_uppercase().chain(chars).collect::<String>())
            .unwrap_or_default()
    };
    match rule {
        Some("camelCase") => words
            .iter()
            .enumerate()
            .map(|(at, word)| if at == 0 { (*word).to_owned() } else { capital(word) })
            .collect(),
        Some("PascalCase") => words.iter().map(|word| capital(word)).collect(),
        Some("lowercase") => field.to_lowercase(),
        Some("UPPERCASE") => field.to_uppercase(),
        Some("SCREAMING_SNAKE_CASE") => field.to_uppercase(),
        Some("kebab-case") => field.replace('_', "-"),
        Some("SCREAMING-KEBAB-CASE") => field.replace('_', "-").to_uppercase(),
        _ => field.to_owned(),
    }
}

/// The secret type a field holds, as `#[model]` detects it: `PasswordHash`, `RememberToken`, or
/// `Encrypted`, alone or in an `Option`.
fn secret(ty: &Type) -> Option<Secret> {
    let (inner, optional) = match option_inner(ty) {
        Some(inner) => (inner, true),
        None => (ty, false),
    };
    let Type::Path(path) = inner else { return None };
    let last = path.path.segments.last()?.ident.to_string();
    ["PasswordHash", "RememberToken", "Encrypted"]
        .contains(&last.as_str())
        .then(|| Secret { kind: last, optional })
}

fn option_inner(ty: &Type) -> Option<&Type> {
    let Type::Path(path) = ty else { return None };
    let segment = path.path.segments.last()?;
    if segment.ident != "Option" {
        return None;
    }
    let PathArguments::AngleBracketed(arguments) = &segment.arguments else {
        return None;
    };
    match arguments.args.first()? {
        GenericArgument::Type(ty) => Some(ty),
        _ => None,
    }
}

fn last_segment_is(attr: &Attribute, name: &str) -> bool {
    attr.path().segments.last().is_some_and(|segment| segment.ident == name)
}

/// `cfg` attributes as text, to compare two items' conditions.
fn cfg_key(cfgs: &[Attribute]) -> Vec<String> {
    cfgs.iter()
        .map(|attr| quote::ToTokens::to_token_stream(attr).to_string())
        .collect()
}

fn cfg_attributes(attrs: &[Attribute]) -> Vec<Attribute> {
    attrs
        .iter()
        .filter(|attr| attr.path().is_ident("cfg"))
        .cloned()
        .collect()
}

/// Whether a `cfg` keeps an item to test builds: `cfg(test)`, or `cfg(all(.., test, ..))`.
fn is_test_only(attrs: &[Attribute]) -> bool {
    fn requires_test(meta: &syn::Meta) -> bool {
        match meta {
            syn::Meta::Path(path) => path.is_ident("test"),
            syn::Meta::List(list) if list.path.is_ident("all") => list
                .parse_args_with(syn::punctuated::Punctuated::<syn::Meta, syn::Token![,]>::parse_terminated)
                .is_ok_and(|metas| metas.iter().any(requires_test)),
            _ => false,
        }
    }
    attrs.iter().any(|attr| {
        attr.path().is_ident("cfg") && attr.parse_args::<syn::Meta>().is_ok_and(|meta| requires_test(&meta))
    })
}

trait MetaString {
    fn to_token_stream_string(&self) -> String;
}

impl MetaString for syn::Meta {
    fn to_token_stream_string(&self) -> String {
        quote!(#self).to_string()
    }
}

// =================================================================================================
// discover!()
// =================================================================================================

/// Make the app's container services, events, and notifications available to prybox scripts:
/// `Billing.refund(42)`, `events.dispatch("OrderShipped", { .. })`, `notify(user, "InvoicePaid")`.
///
/// Place it once, in `src/lib.rs`. It reads the crate's source at compile time. See
/// `prybox::discover`.
#[proc_macro]
pub fn discover(input: TokenStream) -> TokenStream {
    match expand_services(input.into()) {
        Ok(tokens) => tokens.into(),
        Err(error) => error.to_compile_error().into(),
    }
}

/// What reading the crate for services found.
#[derive(Default)]
struct ServiceScan {
    files: Vec<PathBuf>,
    /// Whether the scan starts at the crate root, so `crate::` paths resolve from it.
    at_crate_root: bool,
    structs: Vec<StructInfo>,
    /// Types the container builds: `#[singleton]`/`#[bind]` structs, and factory functions' types.
    services: Vec<String>,
    impls: Vec<ImplInfo>,
    aliases: Vec<Alias>,
    /// Types in the crate that derive `Deserialize`, which scripts can pass.
    deserializable: Vec<String>,
    /// The crate's `#[model]` structs, which scripts pass by key or as records.
    models: Vec<String>,
    /// Event types: structs that derive `Event`, and the types listeners take.
    events: Vec<String>,
    /// `impl Notification<N> for T` blocks, as `(T, N, cfgs)`.
    notifications: Vec<(String, String, Vec<Attribute>)>,
    /// The app's own configuration sections: structs that derive `Section`.
    config_sections: Vec<String>,
    /// `#[model]` structs: where each is, and what it holds.
    model_structs: Vec<(Vec<Ident>, Ident, Model)>,
    /// `#[factory(User)] struct UserFactory` structs.
    factories: Vec<FactoryInfo>,
    /// `#[job] impl X` blocks: the job type's module, name, and `cfg`s.
    jobs: Vec<(Vec<Ident>, Ident, Vec<Attribute>)>,
}

/// Whether `block` is an `impl` of the type `name` defined in `module`.
fn owns(block: &ImplInfo, module: &[Ident], name: &str) -> bool {
    block.owner == name && block.owner_module == module
}

/// The module an `impl` block's type path names from `module`: its own for `impl User`, and
/// `crate::`, `self::`, `super::`, or a relative path otherwise.
fn owner_module(path: &syn::Path, module: &[Ident], at_crate_root: bool) -> Option<Vec<Ident>> {
    let segments: Vec<&Ident> = path.segments.iter().map(|segment| &segment.ident).collect();
    let (_, prefix) = segments.split_last()?;
    let mut resolved = module.to_vec();
    for (at, segment) in prefix.iter().enumerate() {
        if *segment == "crate" && at == 0 {
            if !at_crate_root {
                return None;
            }
            resolved.clear();
        } else if *segment == "self" && at == 0 {
        } else if *segment == "super" {
            resolved.pop()?;
        } else {
            resolved.push((*segment).clone());
        }
    }
    Some(resolved)
}

struct StructInfo {
    module: Vec<Ident>,
    ident: Ident,
    /// Whether the macro's module can name it where it's defined.
    visible: bool,
    cfgs: Vec<Attribute>,
}

/// A `#[factory(Model)]` struct.
struct FactoryInfo {
    model: String,
    name: String,
    module: Vec<Ident>,
    /// Whether the macro's module can call the `Model::factory()` it generates, which has the
    /// factory's visibility.
    reachable: bool,
    cfgs: Vec<Attribute>,
}

struct ImplInfo {
    owner: String,
    /// The module the type the block is for is defined in, as the block's path names it.
    owner_module: Vec<Ident>,
    /// How deep the impl's module is below the macro's, for method visibility.
    depth: usize,
    cfgs: Vec<Attribute>,
    methods: Vec<syn::ImplItemFn>,
    /// `#[prybox::expose] impl ..`, which exposes the service itself.
    explicit: bool,
}

/// A `pub use` the macro's module can name: `module::name` is `target_module::target`, or, for a
/// glob, every item of `target_module`.
struct Alias {
    module: Vec<Ident>,
    name: Option<Ident>,
    target_module: Vec<Ident>,
    target: Option<Ident>,
    /// The `cfg`s the `pub use` and its module build under.
    cfgs: Vec<Attribute>,
}

fn expand_services(input: TokenStream2) -> syn::Result<TokenStream2> {
    let file = if input.is_empty() {
        invoking_file(&["src/lib.rs"], "discover")?
    } else {
        let relative: LitStr = syn::parse2(input)?;
        manifest_dir().join(relative.value())
    };
    let mut scan = ServiceScan {
        at_crate_root: matches!(file.file_stem().and_then(|stem| stem.to_str()), Some("lib" | "main")),
        ..ServiceScan::default()
    };
    collect_service_file(&file, &module_directory(&file), &[], &[], true, &mut scan)?;

    let mut output = TokenStream2::new();
    for file in &scan.files {
        let path = file.to_string_lossy().into_owned();
        output.extend(quote!(
            const _: &[u8] = ::core::include_bytes!(#path);
        ));
    }

    let mut services = scan.services.clone();
    services.sort();
    services.dedup();
    let mut errors: Option<syn::Error> = None;
    for service in &services {
        let Some(info) = unique_type(&scan, service) else {
            continue;
        };
        let module = info.module.clone();
        // A service annotated `#[prybox::expose]` is exposed by that, and only that...
        if scan
            .impls
            .iter()
            .any(|block| owns(block, &module, service) && block.explicit)
        {
            continue;
        }
        let Some((path, struct_cfgs)) = service_path(&scan, service) else {
            continue;
        };
        for block in scan.impls.iter().filter(|block| owns(block, &module, service)) {
            for method in &block.methods {
                match discovered_method(&scan, service, &path, block, method) {
                    Ok(Some(tokens)) => output.extend(quote! {
                        #(#struct_cfgs)*
                        #tokens
                    }),
                    Ok(None) => {}
                    Err(error) => match &mut errors {
                        Some(errors) => errors.combine(error),
                        None => errors = Some(error),
                    },
                }
            }
        }
    }
    output.extend(discovered_events(&scan));
    output.extend(discovered_models(&scan));
    output.extend(discovered_jobs(&scan));
    if let Some(errors) = errors {
        output.extend(errors.to_compile_error());
    }
    Ok(output)
}

/// The glue for each `#[model]` the macro's module can name, with its factory's states, its
/// scopes, and its methods. Only with prybox's `database` feature, which models need.
fn discovered_models(scan: &ServiceScan) -> TokenStream2 {
    let mut models = Scan {
        deserializable: scan.deserializable.clone(),
        ..Scan::default()
    };
    let mut owners = Vec::new();
    for (module, ident, model) in &scan.model_structs {
        let Some((path, _)) = path_of(scan, module, ident) else {
            continue;
        };
        models.models.push(Model { path, ..model.clone() });
        owners.push((module.clone(), model.name.clone(), cfg_key(&model.cfgs)));
    }
    if models.models.is_empty() {
        return TokenStream2::new();
    }
    let mut errors: Option<syn::Error> = None;
    let mut found = (Vec::new(), Vec::new(), Vec::new());
    // A scope, state, or method under other `cfg`s than its type may be missing from the build,
    // so it's left out, as is one the macro's module can't call...
    let builds_with = |block: &ImplInfo, owner_cfgs: &[String]| {
        let block_cfgs = cfg_key(&block.cfgs);
        block_cfgs.is_empty() || block_cfgs == owner_cfgs
    };
    for (module, name, model_cfgs) in &owners {
        for block in scan.impls.iter().filter(|block| owns(block, module, name)) {
            if block.explicit {
                let error = syn::Error::new(
                    Span::call_site(),
                    format!("`{name}` is a model, so `#[prybox::expose]` goes on its methods, not on its `impl` block"),
                );
                match &mut errors {
                    Some(errors) => errors.combine(error),
                    None => errors = Some(error),
                }
                continue;
            }
            if !builds_with(block, model_cfgs) {
                continue;
            }
            for method in block
                .methods
                .iter()
                .filter(|method| cfg_attributes(&method.attrs).is_empty() && !is_skipped(method))
            {
                let callable = reaches(&method.vis, block.depth);
                if let Some(builder) = scope_kind(method, name) {
                    if callable {
                        found
                            .1
                            .push((name.clone(), method.sig.ident.unraw().to_string(), builder));
                    }
                } else if !is_state_method(method, name) {
                    found.2.push((name.clone(), method.clone(), block.depth));
                }
            }
        }
    }
    // A factory the macro's module can call `Model::factory()` for, built under the model's `cfg`s...
    for factory in &scan.factories {
        let Some((_, model, model_cfgs)) = owners.iter().find(|(_, model, _)| *model == factory.model) else {
            continue;
        };
        if !factory.reachable || cfg_key(&factory.cfgs) != *model_cfgs {
            continue;
        }
        models.factories.push((model.clone(), factory.name.clone()));
        for block in scan
            .impls
            .iter()
            .filter(|block| owns(block, &factory.module, &factory.name) && builds_with(block, model_cfgs))
        {
            for method in &block.methods {
                if cfg_attributes(&method.attrs).is_empty()
                    && !is_skipped(method)
                    && is_state_method(method, &factory.name)
                    && reaches(&method.vis, block.depth)
                {
                    found
                        .0
                        .push((factory.name.clone(), method.sig.ident.unraw().to_string()));
                }
            }
        }
    }
    (models.states, models.scopes, models.methods) = found;
    let generated = generate_models(&models);
    let errors = errors.map(|errors| errors.to_compile_error());
    quote! { ::prybox::__prybox_database! { #generated } #errors }
}

/// The registration of each `#[job]` the macro's module can name.
fn discovered_jobs(scan: &ServiceScan) -> TokenStream2 {
    let p = quote!(::prybox::__private);
    let mut output = TokenStream2::new();
    for (module, ident, cfgs) in &scan.jobs {
        // A job type the macro's module can't name is skipped rather than failing the build...
        let Some((path, _)) = path_of(scan, module, ident) else {
            continue;
        };
        let short_name = ident.unraw().to_string();
        output.extend(quote! {
            #(#cfgs)*
            #p::inventory::submit! {
                #p::JobRegistration {
                    name: <#path as ::laravel::queue::Job>::NAME,
                    short_name: #short_name,
                    dispatch: #p::restored::<#path>,
                }
            }
        });
    }
    output
}

/// The registrations of the crate's events and notifications that the macro's module can name.
fn discovered_events(scan: &ServiceScan) -> TokenStream2 {
    let p = quote!(::prybox::__private);
    let mut output = TokenStream2::new();
    let mut events = scan.events.clone();
    events.sort();
    events.dedup();
    for event in &events {
        let Some((path, cfgs)) = service_path(scan, event) else {
            continue;
        };
        let rust_path = quote!(#path)
            .to_string()
            .replace(' ', "")
            .trim_start_matches("self::")
            .to_owned();
        output.extend(quote! {
            #(#cfgs)*
            const _: () = {
                #[allow(unused_imports)]
                use #p::{BuildDeserialize as _, BuildFallback as _, BuildQueueable as _};

                fn __prybox_dispatch(payload: #p::Json) -> #p::BoxFuture<'static, ::laravel::Result<()>> {
                    ::std::boxed::Box::pin(async move {
                        let event: #path = (&&&#p::Build::<#path>::new()).build(payload, #event).await?;
                        ::laravel::event::dispatch(event).await
                    })
                }

                #p::inventory::submit! {
                    #p::EventRegistration {
                        name: #event,
                        path: ::core::concat!(::core::module_path!(), "::", #rust_path),
                        dispatch: __prybox_dispatch,
                    }
                }
            };
        });
    }

    let mut sections = scan.config_sections.clone();
    sections.sort();
    sections.dedup();
    for section in &sections {
        let Some((path, cfgs)) = service_path(scan, section) else {
            continue;
        };
        let name = section_key(section);
        output.extend(quote! {
            #(#cfgs)*
            const _: () = {
                #[allow(unused_imports)]
                use #p::{DebugFallback as _, DebugOutput as _};

                fn __prybox_read(config: &::laravel::config::Config) -> ::core::option::Option<::std::string::String> {
                    config.get::<#path>().and_then(|section| (&#p::Debugged(section)).debugged())
                }

                #p::inventory::submit! {
                    #p::ConfigSectionRegistration { name: #name, read: __prybox_read }
                }
            };
        });
    }

    let mut notifications = scan.notifications.clone();
    notifications.sort_by(|a, b| (&a.0, &a.1).cmp(&(&b.0, &b.1)));
    notifications.dedup_by(|a, b| a.0 == b.0 && a.1 == b.1);
    let mut notification_glue = TokenStream2::new();
    for (notification, notifiable, impl_cfgs) in &notifications {
        // Scripts name the people to notify by key, so the notifiable must be one of the models...
        if !scan.models.contains(notifiable) {
            continue;
        }
        let Some((path, mut cfgs)) = service_path(scan, notification) else {
            continue;
        };
        let Some((notifiable_path, notifiable_cfgs)) = service_path(scan, notifiable) else {
            continue;
        };
        cfgs.extend(notifiable_cfgs);
        cfgs.extend(impl_cfgs.iter().cloned());
        let rust_path = quote!(#path)
            .to_string()
            .replace(' ', "")
            .trim_start_matches("self::")
            .to_owned();
        notification_glue.extend(quote! {
            #(#cfgs)*
            const _: () = {
                #[allow(unused_imports)]
                use #p::{BuildDeserialize as _, BuildFallback as _, BuildQueueable as _};

                fn __prybox_send(
                    keys: ::std::vec::Vec<#p::Json>,
                    data: #p::Json,
                    queue: bool,
                ) -> #p::BoxFuture<'static, ::laravel::Result<usize>> {
                    ::std::boxed::Box::pin(async move {
                        let notification: #path = (&&&#p::Build::<#path>::new()).build(data, #notification).await?;
                        let mut notifiables: ::std::vec::Vec<#notifiable_path> = ::std::vec::Vec::new();
                        for key in keys {
                            notifiables.push(#p::find::<#notifiable_path>(key, "notify", "to").await?);
                        }
                        if queue {
                            ::laravel::notification::to(&notifiables).queue(notification).await?;
                        } else {
                            ::laravel::notification::to(&notifiables).send(notification).await?;
                        }
                        ::core::result::Result::Ok(notifiables.len())
                    })
                }

                #p::inventory::submit! {
                    #p::NotificationRegistration {
                        name: #notification,
                        notifiable: #notifiable,
                        path: ::core::concat!(::core::module_path!(), "::", #rust_path),
                        send: __prybox_send,
                    }
                }
            };
        });
    }
    // Notifiables are models, which need prybox's database feature...
    output.extend(quote! { ::prybox::__prybox_database! { #notification_glue } });
    output
}

/// `T` in a listener's first argument, `Event<T>`, when it's a plain type name.
fn listened_event(signature: &syn::Signature) -> Option<String> {
    let FnArg::Typed(first) = signature.inputs.first()? else {
        return None;
    };
    let Type::Path(path) = &*first.ty else { return None };
    let segment = path.path.segments.last()?;
    if segment.ident != "Event" {
        return None;
    }
    let PathArguments::AngleBracketed(arguments) = &segment.arguments else {
        return None;
    };
    arguments.args.iter().find_map(|argument| match argument {
        GenericArgument::Type(ty) => simple_type_name(ty),
        _ => None,
    })
}

/// A type's name when it's a plain path without generics, as in `User` or `crate::models::User`.
fn simple_type_name(ty: &Type) -> Option<String> {
    let Type::Path(path) = ty else { return None };
    let segment = path.path.segments.last()?;
    matches!(segment.arguments, PathArguments::None).then(|| segment.ident.unraw().to_string())
}

/// Whether a `#[derive(..)]` lists a trait whose name is `name`, as in `laravel::event::Event`.
fn derives(attrs: &[Attribute], name: &str) -> bool {
    attrs.iter().filter(|attr| attr.path().is_ident("derive")).any(|attr| {
        attr.parse_args_with(syn::punctuated::Punctuated::<syn::Path, syn::Token![,]>::parse_terminated)
            .is_ok_and(|paths| {
                paths
                    .iter()
                    .any(|path| path.segments.last().is_some_and(|segment| segment.ident == name))
            })
    })
}

/// How the macro's module names a service type: where it's defined, or through a `pub use`.
fn service_path(scan: &ServiceScan, service: &str) -> Option<(TokenStream2, Vec<Attribute>)> {
    let info = unique_type(scan, service)?;
    path_of(scan, &info.module, &info.ident)
}

/// The one type in the crate named `name`, or `None` when there's none or more than one, which the
/// macro can't tell apart.
fn unique_type<'a>(scan: &'a ServiceScan, name: &str) -> Option<&'a StructInfo> {
    let mut found = scan.structs.iter().filter(|info| info.ident.unraw() == name);
    let info = found.next()?;
    found.next().is_none().then_some(info)
}

/// How the macro's module names the struct `ident` defined in `module`: where it's defined, or
/// through a `pub use`. `None` when it can't, as for a struct in a private module.
fn path_of(scan: &ServiceScan, module: &[Ident], ident: &Ident) -> Option<(TokenStream2, Vec<Attribute>)> {
    let info = scan
        .structs
        .iter()
        .find(|info| info.module == module && info.ident == *ident)?;
    let path = |module: &[Ident], ident: &Ident| {
        if module.is_empty() {
            quote!(self::#ident)
        } else {
            quote!(self::#(#module)::*::#ident)
        }
    };
    if info.visible {
        return Some((path(&info.module, &info.ident), info.cfgs.clone()));
    }
    let alias = scan.aliases.iter().find(|alias| {
        alias.target_module == info.module && alias.target.as_ref().is_none_or(|target| *target == info.ident)
    })?;
    let name = alias.name.as_ref().unwrap_or(&info.ident);
    let mut cfgs = info.cfgs.clone();
    cfgs.extend(alias.cfgs.iter().cloned());
    Some((path(&alias.module, name), cfgs))
}

/// The wrapper and registration for one method of a discovered service, or `None` when scripts
/// can't call it.
fn discovered_method(
    scan: &ServiceScan,
    service: &str,
    path: &TokenStream2,
    block: &ImplInfo,
    method: &syn::ImplItemFn,
) -> syn::Result<Option<TokenStream2>> {
    let p = quote!(::prybox::__private);
    let mut args = ExposeArgs::default();
    let mut marked = false;
    for attr in method.attrs.iter().filter(|attr| is_expose_attribute(attr)) {
        marked = true;
        let tokens = match &attr.meta {
            syn::Meta::List(list) => list.tokens.clone(),
            _ => TokenStream2::new(),
        };
        args = parse_expose_args(tokens, true)?;
    }
    if args.skip {
        return Ok(None);
    }
    let signature = &method.sig;
    // A marked method that can't be exposed says why; an unmarked one is just left out...
    let refuse = |spanned: &dyn quote::ToTokens, message: &str| -> syn::Result<Option<TokenStream2>> {
        if marked {
            Err(syn::Error::new_spanned(spanned, message))
        } else {
            Ok(None)
        }
    };

    let receiver = signature.receiver();
    let shared_self =
        receiver.is_some_and(|r| r.reference.is_some() && r.mutability.is_none() && r.colon_token.is_none());
    if receiver.is_some() && !shared_self {
        return refuse(
            &signature.inputs,
            "the container shares services, so exposed methods take `&self`",
        );
    }
    if receiver.is_none() && !marked {
        return Ok(None);
    }
    // Unmarked, only `pub` methods: `pub(crate)` reads as the app's internal API...
    if !marked && !matches!(method.vis, syn::Visibility::Public(_)) {
        return Ok(None);
    }
    if !reaches(&method.vis, block.depth) {
        return refuse(
            &method.vis,
            "scripts reach only methods the crate root can call; make it `pub`",
        );
    }
    if !signature.generics.params.is_empty() {
        return refuse(&signature.generics, "`#[prybox::expose]` methods can't be generic");
    }
    if let Some(unsafety) = &signature.unsafety {
        return refuse(
            unsafety,
            "`#[prybox::expose]` can't call an `unsafe fn`: its caller has to uphold what it requires",
        );
    }
    if matches!(&signature.output, ReturnType::Type(_, ty) if matches!(&**ty, Type::ImplTrait(_))) {
        return refuse(&signature.output, "a method returning `impl Trait` can't be exposed");
    }

    let ident = &signature.ident;
    let rust_name = ident.unraw().to_string();
    let script_name = format!(
        "{service}.{}",
        args.name.clone().unwrap_or_else(|| camel_case(&rust_name))
    );

    let Some(discovered) = discovered_params(signature, marked, &script_name, &scan.models, &scan.deserializable)?
    else {
        return Ok(None);
    };
    let tie = discovered.tie(&quote!(<#path>::#ident), signature);
    let DiscoveredParams {
        mut bindings,
        call_arguments,
        params,
        ..
    } = discovered;
    bindings.insert(0, tie);

    let invoke = if shared_self {
        bindings.insert(0, quote!(let __service = ::laravel::resolve::<#path>().await?;));
        quote!(__service.#ident(#(#call_arguments),*))
    } else {
        quote!(<#path>::#ident(#(#call_arguments),*))
    };
    let result = discovered_result(signature, invoke, &script_name);

    let doc = doc_comment(&method.attrs);
    let read_only = args.read_only;
    let type_path = quote!(#path)
        .to_string()
        .replace(' ', "")
        .trim_start_matches("self::")
        .to_owned();
    let rust_path = format!("{type_path}::{rust_name}");
    let mut cfgs = block.cfgs.clone();
    cfgs.extend(cfg_attributes(&method.attrs));

    Ok(Some(quote! {
        #(#cfgs)*
        const _: () = {
            #[allow(unused_imports)]
            use #p::{FailDisplay as _, FailFallback as _, FailInto as _, ShowFallback as _, ShowModel as _, ShowModels as _, ShowOptionalModel as _, ShowSerialize as _};

            #[allow(non_snake_case, unused_variables, clippy::needless_borrow)]
            fn __prybox_call(
                __app: ::laravel::Application,
                __args: ::std::vec::Vec<#p::Json>,
            ) -> #p::BoxFuture<'static, ::laravel::Result<#p::Json>> {
                ::std::boxed::Box::pin(async move {
                    #(#bindings)*
                    #result
                })
            }

            #p::inventory::submit! {
                #p::FnRegistration {
                    name: #script_name,
                    path: ::core::concat!(::core::module_path!(), "::", #rust_path),
                    read_only: #read_only,
                    params: &[#(#params),*],
                    doc: #doc,
                    call: __prybox_call,
                }
            }
        };
    }))
}

/// What a discovered method's parameters need: bindings that read them, the call's arguments,
/// and the registration's `(name, type)` list.
struct DiscoveredParams {
    bindings: Vec<TokenStream2>,
    call_arguments: Vec<TokenStream2>,
    params: Vec<TokenStream2>,
    /// For a parameter whose type only looks like one serde reads: `let __w = Arg::new();`, whose
    /// type a call that never runs ties to the parameter's, since the type as the source wrote it
    /// may not resolve where the glue is.
    witnesses: Vec<TokenStream2>,
    /// That call's arguments: each witness's value, and a placeholder for every other parameter.
    tie_arguments: Vec<TokenStream2>,
}

impl DiscoveredParams {
    /// The witnesses and the call that never runs, which go before the bindings, for a call to
    /// `function` (such as `<Catalog>::price`).
    fn tie(&self, function: &TokenStream2, signature: &syn::Signature) -> TokenStream2 {
        if self.witnesses.is_empty() {
            return TokenStream2::new();
        }
        let p = quote!(::prybox::__private);
        let receiver = signature.receiver().map(|_| quote!(#p::unreachable_value(),));
        let (witnesses, arguments) = (&self.witnesses, &self.tie_arguments);
        quote! {
            #(#witnesses)*
            #[allow(unreachable_code, clippy::diverging_sub_expression, clippy::let_underscore_future)]
            if false {
                let _ = #function(#receiver #(#arguments),*);
            }
        }
    }
}

/// The parameters of a method `discover!()` found, on a service or a model, or `None` when a script
/// can't fill them and the method isn't marked (a marked one gets an error instead).
///
/// Types are inferred from the call, never written out, because they may not be in scope where
/// the macro expands. A parameter whose type is one of the crate's `models` takes the model's key
/// or a record.
fn discovered_params(
    signature: &syn::Signature,
    marked: bool,
    script_name: &str,
    models: &[String],
    crate_types: &[String],
) -> syn::Result<Option<DiscoveredParams>> {
    let p = quote!(::prybox::__private);
    let mut bindings = Vec::new();
    let mut call_arguments = Vec::new();
    let mut params = Vec::new();
    let (mut witnesses, mut tie_arguments) = (Vec::new(), Vec::new());
    let mut index = 0usize;
    for (position, input) in signature.inputs.iter().enumerate() {
        let FnArg::Typed(typed) = input else { continue };
        let (binding, param_name) = match &*typed.pat {
            Pat::Ident(pat) => (
                format_ident!("__prybox_argument_{}", position),
                pat.ident.unraw().to_string(),
            ),
            _ => (
                format_ident!("__prybox_argument_{}", position),
                format!("argument {}", position + 1),
            ),
        };
        let ty = &*typed.ty;
        let witness = format_ident!("__prybox_type_{}", position);
        tie_arguments.push(quote!(#p::unreachable_value()));
        if is_application_reference(ty) {
            call_arguments.push(quote!(&__app));
            continue;
        }
        if inject_target(ty).is_some() {
            bindings.push(quote!(let #binding = ::laravel::resolve().await?;));
            call_arguments.push(quote!(#binding));
            continue;
        }
        if matches!(ty, Type::Reference(_)) {
            if marked {
                return Err(syn::Error::new_spanned(
                    ty,
                    "exposed methods take owned values from scripts (such as `String`, not `&str`)",
                ));
            }
            return Ok(None);
        }
        // A type whose name says scripts can pass it: a model, an optional one, `Self`, or one
        // serde obviously reads. Others would only fail when called, so they're left out...
        let passable = marked
            || is_model_type(ty, models)
            || option_inner(ty).is_some_and(|inner| is_model_type(inner, models) || is_self(inner))
            || is_self(ty)
            || deserializable(ty, crate_types);
        if !passable {
            return Ok(None);
        }
        // ...and the type itself, not its name, picks how: by key for a model, through serde
        // otherwise, and a clear error at run time when neither fits. The type is tied to the
        // parameter's through a call that never runs, so the glue never names it...
        let ty_string = quote!(#ty).to_string().replace(' ', "");
        params.push(quote!((#param_name, #ty_string)));
        let at = index;
        index += 1;
        witnesses.push(quote!(let #witness = #p::Arg::new();));
        if let Some(tied) = tie_arguments.last_mut() {
            *tied = quote!(#witness.value());
        }
        let fallback = if marked { quote!() } else { quote!(ArgFallback as _,) };
        let marked_fallback = marked.then(|| {
            quote! {
                ::prybox::__prybox_without_database! {
                    #[allow(unused_imports)]
                    use #p::ArgFallback as _;
                }
            }
        });
        bindings.push(quote! {
            let #binding = {
                #[allow(unused_imports)]
                use #p::{ArgModel as _, ArgOptionalModel as _, ArgDeserialize as _, #fallback};
                #marked_fallback
                (&&&&#witness).script_argument(&__args, #at, #script_name, #param_name).await?
            };
        });
        call_arguments.push(quote!(#binding));
    }
    Ok(Some(DiscoveredParams {
        bindings,
        call_arguments,
        params,
        witnesses,
        tie_arguments,
    }))
}

/// Whether `ty` is `Self`.
fn is_self(ty: &Type) -> bool {
    matches!(ty, Type::Path(path) if path.qself.is_none() && path.path.is_ident("Self"))
}

/// Whether `ty` names one of the crate's models, as in `User` or `crate::models::User`.
fn is_model_type(ty: &Type, models: &[String]) -> bool {
    matches!(ty, Type::Path(path) if path.qself.is_none() && path.path.segments.last().is_some_and(|segment| {
        matches!(segment.arguments, PathArguments::None) && models.contains(&segment.ident.unraw().to_string())
    }))
}

/// A discovered method's result as JSON, through `Serialize` when its type has it and a clear
/// error when not, so no return type breaks the build.
fn discovered_result(signature: &syn::Signature, invoke: TokenStream2, script_name: &str) -> TokenStream2 {
    let p = quote!(::prybox::__private);
    // An async method's future runs on prybox's runtime only when it's `Send`; one that isn't
    // fails when called rather than breaks the build...
    let call = if signature.asyncness.is_some() {
        quote! {{
            use #p::{LocalFuture as _, SendFuture as _};
            let __future = #invoke;
            (&&#p::FutureOf::of(&__future)).sendable(__future, #script_name)?
        }.await}
    } else {
        invoke
    };
    match &signature.output {
        ReturnType::Default => {
            quote! {{ #call; ::core::result::Result::<#p::Json, ::laravel::Error>::Ok(#p::Json::Null) }}
        }
        ReturnType::Type(_, ty) if returns_result(ty) => quote! {
            match #call {
                ::core::result::Result::Ok(value) => (&&&#p::Shown(&value)).show(#script_name),
                ::core::result::Result::Err(error) => ::core::result::Result::Err((&&#p::Failure::new(error)).into_error()),
            }
        },
        ReturnType::Type(..) => quote! {{ let value = #call; (&&&#p::Shown(&value)).show(#script_name) }},
    }
}

/// Whether serde can obviously read a parameter of this type: primitives, strings, JSON, the
/// standard containers of those, and the crate's own types that derive `Deserialize`.
fn deserializable(ty: &Type, crate_types: &[String]) -> bool {
    const SCALARS: &[&str] = &[
        "i8", "i16", "i32", "i64", "i128", "isize", "u8", "u16", "u32", "u64", "u128", "usize", "f32", "f64", "bool",
        "char", "String", "Value", "Json",
    ];
    const CONTAINERS: &[&str] = &[
        "Option", "Vec", "Box", "HashMap", "BTreeMap", "HashSet", "BTreeSet", "VecDeque",
    ];
    match ty {
        Type::Paren(inner) => deserializable(&inner.elem, crate_types),
        Type::Tuple(tuple) => tuple.elems.iter().all(|elem| deserializable(elem, crate_types)),
        Type::Array(array) => deserializable(&array.elem, crate_types),
        Type::Path(path) if path.qself.is_none() => {
            let Some(segment) = path.path.segments.last() else {
                return false;
            };
            let name = segment.ident.unraw().to_string();
            match &segment.arguments {
                PathArguments::None => SCALARS.contains(&name.as_str()) || crate_types.contains(&name),
                PathArguments::AngleBracketed(arguments) if CONTAINERS.contains(&name.as_str()) => {
                    arguments.args.iter().all(|argument| match argument {
                        GenericArgument::Type(ty) => deserializable(ty, crate_types),
                        _ => false,
                    })
                }
                _ => false,
            }
        }
        _ => false,
    }
}

/// Whether an item with this visibility, in a module `depth` below the macro's, is visible to the
/// macro's module.
fn reaches(visibility: &syn::Visibility, depth: usize) -> bool {
    match visibility {
        syn::Visibility::Public(_) => true,
        syn::Visibility::Inherited => depth == 0,
        syn::Visibility::Restricted(restricted) => {
            if restricted.path.is_ident("crate") {
                true
            } else if restricted.path.is_ident("super") {
                depth <= 1
            } else {
                restricted.path.is_ident("self") && depth == 0
            }
        }
    }
}

fn collect_service_file(
    file: &Path,
    directory: &Path,
    module: &[Ident],
    cfgs: &[Attribute],
    visible: bool,
    scan: &mut ServiceScan,
) -> syn::Result<()> {
    let source = std::fs::read_to_string(file).map_err(|error| {
        syn::Error::new(
            Span::call_site(),
            format!("prybox::discover!: can't read {}: {error}", file.display()),
        )
    })?;
    let parsed = syn::parse_file(&source).map_err(|error| {
        syn::Error::new(
            Span::call_site(),
            format!("prybox::discover!: can't parse {}: {error}", file.display()),
        )
    })?;
    scan.files.push(file.to_path_buf());
    collect_service_items(&parsed.items, directory, module, cfgs, visible, scan)
}

fn collect_service_items(
    items: &[Item],
    directory: &Path,
    module: &[Ident],
    cfgs: &[Attribute],
    visible: bool,
    scan: &mut ServiceScan,
) -> syn::Result<()> {
    let depth = module.len();
    let is_service = |attrs: &[Attribute]| {
        attrs
            .iter()
            .any(|attr| last_segment_is(attr, "singleton") || last_segment_is(attr, "bind"))
    };
    for item in items {
        match item {
            Item::Struct(item) => {
                if derives_deserialize(&item.attrs) {
                    scan.deserializable.push(item.ident.unraw().to_string());
                }
                if is_service(&item.attrs) {
                    scan.services.push(item.ident.unraw().to_string());
                }
                let mut struct_cfgs = cfgs.to_vec();
                struct_cfgs.extend(cfg_attributes(&item.attrs));
                if item.attrs.iter().any(|attr| last_segment_is(attr, "model")) {
                    scan.models.push(item.ident.unraw().to_string());
                    if let Some(model) = parse_model(item, module, struct_cfgs.clone()) {
                        scan.model_structs.push((module.to_vec(), item.ident.clone(), model));
                    }
                }
                if let Some(attr) = item.attrs.iter().find(|attr| last_segment_is(attr, "factory")) {
                    let model = attr
                        .parse_args::<syn::Path>()
                        .ok()
                        .and_then(|path| path.segments.last().map(|s| s.ident.unraw().to_string()));
                    if let Some(model) = model {
                        scan.factories.push(FactoryInfo {
                            model,
                            name: item.ident.unraw().to_string(),
                            module: module.to_vec(),
                            reachable: reaches(&item.vis, depth),
                            cfgs: struct_cfgs.clone(),
                        });
                    }
                }
                if derives(&item.attrs, "Event") {
                    scan.events.push(item.ident.unraw().to_string());
                }
                if derives(&item.attrs, "Section") {
                    scan.config_sections.push(item.ident.unraw().to_string());
                }
                scan.structs.push(StructInfo {
                    module: module.to_vec(),
                    ident: item.ident.clone(),
                    visible: visible && reaches(&item.vis, depth),
                    cfgs: struct_cfgs,
                });
            }
            // An enum is a type too: one named like a service makes the name ambiguous...
            Item::Enum(item) => {
                if derives_deserialize(&item.attrs) {
                    scan.deserializable.push(item.ident.unraw().to_string());
                }
                let mut enum_cfgs = cfgs.to_vec();
                enum_cfgs.extend(cfg_attributes(&item.attrs));
                scan.structs.push(StructInfo {
                    module: module.to_vec(),
                    ident: item.ident.clone(),
                    visible: visible && reaches(&item.vis, depth),
                    cfgs: enum_cfgs,
                });
            }
            // A listener's first argument, `Event<T>`, names an event...
            Item::Fn(item) if item.attrs.iter().any(|attr| last_segment_is(attr, "listener")) => {
                if let Some(event) = listened_event(&item.sig) {
                    scan.events.push(event);
                }
            }
            Item::Impl(item)
                if item.trait_.is_none() && item.attrs.iter().any(|attr| last_segment_is(attr, "listener")) =>
            {
                for item in &item.items {
                    if let syn::ImplItem::Fn(method) = item {
                        if method.sig.ident == "handle" {
                            scan.events.extend(listened_event(&method.sig));
                        }
                    }
                }
            }
            // `impl Notification<User> for InvoicePaid`...
            Item::Impl(item)
                if item
                    .trait_
                    .as_ref()
                    .is_some_and(|(_, path, _)| path.segments.last().is_some_and(|s| s.ident == "Notification")) =>
            {
                let notifiable = item
                    .trait_
                    .as_ref()
                    .and_then(|(_, path, _)| match &path.segments.last()?.arguments {
                        PathArguments::AngleBracketed(arguments) => {
                            arguments.args.iter().find_map(|argument| match argument {
                                GenericArgument::Type(ty) => simple_type_name(ty),
                                _ => None,
                            })
                        }
                        _ => None,
                    });
                if let (Some(notification), Some(notifiable)) = (simple_type_name(&item.self_ty), notifiable) {
                    if item.generics.params.is_empty() {
                        let mut impl_cfgs = cfgs.to_vec();
                        impl_cfgs.extend(cfg_attributes(&item.attrs));
                        scan.notifications.push((notification, notifiable, impl_cfgs));
                    }
                }
            }
            // `#[singleton] async fn stripe(..) -> laravel::Result<Stripe>` registers a `Stripe`...
            Item::Fn(item) if is_service(&item.attrs) => {
                if let ReturnType::Type(_, ty) = &item.sig.output {
                    let built = if returns_result(ty) {
                        result_ok_type(ty)
                    } else {
                        Some(&**ty)
                    };
                    if let Some(Type::Path(path)) = built {
                        if let Some(segment) = path.path.segments.last() {
                            scan.services.push(segment.ident.unraw().to_string());
                        }
                    }
                }
            }
            Item::Impl(item) if item.trait_.is_none() && item.generics.params.is_empty() => {
                if let Type::Path(path) = &*item.self_ty {
                    if let Some(segment) = path.path.segments.last() {
                        let mut impl_cfgs = cfgs.to_vec();
                        impl_cfgs.extend(cfg_attributes(&item.attrs));
                        if item.attrs.iter().any(|attr| last_segment_is(attr, "job")) {
                            if let Some(ident) = path.path.get_ident() {
                                scan.jobs.push((module.to_vec(), ident.clone(), impl_cfgs.clone()));
                            }
                        }
                        let Some(owner_module) = owner_module(&path.path, module, scan.at_crate_root) else {
                            continue;
                        };
                        scan.impls.push(ImplInfo {
                            owner: segment.ident.unraw().to_string(),
                            owner_module,
                            depth,
                            cfgs: impl_cfgs,
                            methods: item
                                .items
                                .iter()
                                .filter_map(|item| match item {
                                    syn::ImplItem::Fn(method) => Some(method.clone()),
                                    _ => None,
                                })
                                .collect(),
                            explicit: item.attrs.iter().any(is_expose_attribute),
                        });
                    }
                }
            }
            Item::Use(item) if visible && reaches(&item.vis, depth) => {
                let mut use_cfgs = cfgs.to_vec();
                use_cfgs.extend(cfg_attributes(&item.attrs));
                collect_aliases(&item.tree, module, module, &use_cfgs, scan);
            }
            Item::Mod(item) => {
                if is_test_only(&item.attrs) {
                    continue;
                }
                let mut path = module.to_vec();
                path.push(item.ident.clone());
                let mut child_cfgs = cfgs.to_vec();
                child_cfgs.extend(cfg_attributes(&item.attrs));
                let child_visible = visible && reaches(&item.vis, depth);
                let child_directory = directory.join(item.ident.unraw().to_string());
                if let Some((_, content)) = &item.content {
                    collect_service_items(content, &child_directory, &path, &child_cfgs, child_visible, scan)?;
                } else if let Some(file) = module_file(&item.attrs, directory, &item.ident) {
                    let child_directory = if file.file_name().is_some_and(|name| name == "mod.rs") {
                        file.parent().unwrap_or(directory).to_path_buf()
                    } else {
                        child_directory
                    };
                    collect_service_file(&file, &child_directory, &path, &child_cfgs, child_visible, scan)?;
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// Record the names a `pub use` makes visible in `module`. `prefix` is the module the path so far
/// points into, relative to the macro's.
fn collect_aliases(
    tree: &syn::UseTree,
    module: &[Ident],
    prefix: &[Ident],
    cfgs: &[Attribute],
    scan: &mut ServiceScan,
) {
    match tree {
        syn::UseTree::Path(path) => {
            let mut next = prefix.to_vec();
            if path.ident == "self" {
                // stays
            } else if path.ident == "super" {
                if next.pop().is_none() {
                    return;
                }
            } else if path.ident == "crate" {
                if !scan.at_crate_root || prefix != module {
                    return;
                }
                next.clear();
            } else {
                next.push(path.ident.clone());
            }
            collect_aliases(&path.tree, module, &next, cfgs, scan);
        }
        syn::UseTree::Name(name) if name.ident != "self" => scan.aliases.push(Alias {
            module: module.to_vec(),
            name: Some(name.ident.clone()),
            target_module: prefix.to_vec(),
            target: Some(name.ident.clone()),
            cfgs: cfgs.to_vec(),
        }),
        syn::UseTree::Rename(rename) => scan.aliases.push(Alias {
            module: module.to_vec(),
            name: Some(rename.rename.clone()),
            target_module: prefix.to_vec(),
            target: Some(rename.ident.clone()),
            cfgs: cfgs.to_vec(),
        }),
        syn::UseTree::Glob(_) => {
            scan.aliases.push(Alias {
                module: module.to_vec(),
                name: None,
                target_module: prefix.to_vec(),
                target: None,
                cfgs: cfgs.to_vec(),
            });
        }
        syn::UseTree::Group(group) => {
            for tree in &group.items {
                collect_aliases(tree, module, prefix, cfgs, scan);
            }
        }
        syn::UseTree::Name(_) => {}
    }
}

fn derives_deserialize(attrs: &[Attribute]) -> bool {
    attrs
        .iter()
        .any(|attr| attr.path().is_ident("derive") && attr.meta.to_token_stream_string().contains("Deserialize"))
}

/// `T` in `Result<T, E>`.
fn result_ok_type(ty: &Type) -> Option<&Type> {
    let Type::Path(path) = ty else { return None };
    let PathArguments::AngleBracketed(arguments) = &path.path.segments.last()?.arguments else {
        return None;
    };
    arguments.args.iter().find_map(|argument| match argument {
        GenericArgument::Type(ty) => Some(ty),
        _ => None,
    })
}

// =================================================================================================
// #[expose]
// =================================================================================================

/// Expose a function to prybox scripts. See `prybox::expose`.
#[proc_macro_attribute]
pub fn expose(args: TokenStream, item: TokenStream) -> TokenStream {
    match expand_expose(args.into(), item.into()) {
        Ok(tokens) => tokens.into(),
        Err(error) => error.to_compile_error().into(),
    }
}

/// What `#[prybox::expose(..)]` says: a name, `read_only`, or (on a method) `skip`.
#[derive(Default)]
struct ExposeArgs {
    name: Option<String>,
    read_only: bool,
    skip: bool,
}

fn parse_expose_args(args: TokenStream2, allow_skip: bool) -> syn::Result<ExposeArgs> {
    let mut parsed = ExposeArgs::default();
    let parser = syn::meta::parser(|meta| {
        if meta.path.is_ident("name") {
            parsed.name = Some(meta.value()?.parse::<LitStr>()?.value());
            Ok(())
        } else if meta.path.is_ident("read_only") {
            parsed.read_only = true;
            Ok(())
        } else if allow_skip && meta.path.is_ident("skip") {
            parsed.skip = true;
            Ok(())
        } else if allow_skip {
            Err(meta.error("`#[prybox::expose]` on a method takes `name = \"..\"`, `read_only`, and `skip`"))
        } else {
            Err(meta.error("`#[prybox::expose]` takes `name = \"..\"` and `read_only`"))
        }
    });
    syn::parse::Parser::parse2(parser, args)?;
    Ok(parsed)
}

fn expand_expose(args: TokenStream2, item: TokenStream2) -> syn::Result<TokenStream2> {
    match syn::parse2::<Item>(item)? {
        // On a method of an `impl` the attribute doesn't cover, it's a note for `discover!()`,
        // which reads it from the source: the method stays as written...
        Item::Fn(function) if function.sig.receiver().is_some() || is_associated_in_source(&function.sig.ident) => {
            parse_expose_args(args, true)?;
            Ok(quote!(#function))
        }
        Item::Fn(function) => expose_function(parse_expose_args(args, false)?, function),
        Item::Impl(block) => expose_impl(parse_expose_args(args, false)?, block),
        other => Err(syn::Error::new_spanned(
            other,
            "`#[prybox::expose]` goes on a function, or on an `impl` block of a service in the container",
        )),
    }
}

/// Whether `ident` names a function in an `impl` block of the attribute's file, and no free
/// function. An attribute on an associated function can't otherwise tell it from a free one.
fn is_associated_in_source(ident: &Ident) -> bool {
    fn walk(items: &[Item], ident: &Ident, in_impl: &mut bool, free: &mut bool) {
        for item in items {
            match item {
                Item::Fn(function)
                    if function.sig.ident == *ident && function.attrs.iter().any(is_expose_attribute) =>
                {
                    *free = true
                }
                Item::Impl(block) => {
                    if block
                        .items
                        .iter()
                        .any(|item| matches!(item, syn::ImplItem::Fn(method) if method.sig.ident == *ident))
                    {
                        *in_impl = true;
                    }
                }
                Item::Mod(module) => {
                    if let Some((_, content)) = &module.content {
                        walk(content, ident, in_impl, free);
                    }
                }
                _ => {}
            }
        }
    }
    let Some(file) = proc_macro::Span::call_site().local_file() else {
        return false;
    };
    let file = if file.is_relative() {
        std::env::current_dir().unwrap_or_default().join(file)
    } else {
        file
    };
    let Ok(source) = std::fs::read_to_string(file) else {
        return false;
    };
    let Ok(parsed) = syn::parse_file(&source) else {
        return false;
    };
    let (mut in_impl, mut free) = (false, false);
    walk(&parsed.items, ident, &mut in_impl, &mut free);
    in_impl && !free
}

/// How a wrapper reaches the exposed code.
enum Target<'a> {
    /// A free function, by name.
    Function(&'a Ident),
    /// A `&self` method of the service type, resolved from the container on each call.
    Method(&'a Ident),
    /// An associated function of the service type, without `self`.
    Associated(&'a Ident),
}

/// One exposed callable: the wrapper's body and the registration's parameter list.
struct Exposed {
    body: TokenStream2,
    params: Vec<TokenStream2>,
}

/// Turn a signature into a wrapper body that reads the script's arguments, injects the app and
/// services, calls `target`, and returns JSON.
fn expose_signature(signature: &syn::Signature, target: Target<'_>, script_name: &str) -> syn::Result<Exposed> {
    let p = quote!(::prybox::__private);
    if !signature.generics.params.is_empty() {
        return Err(syn::Error::new_spanned(
            &signature.generics,
            "`#[prybox::expose]` functions can't be generic",
        ));
    }
    if let Some(unsafety) = &signature.unsafety {
        return Err(syn::Error::new_spanned(
            unsafety,
            "`#[prybox::expose]` can't call an `unsafe fn`: its caller has to uphold what it requires",
        ));
    }

    let mut bindings = Vec::new();
    let mut call_arguments = Vec::new();
    let mut params = Vec::new();
    let mut index = 0usize;
    for (position, input) in signature.inputs.iter().enumerate() {
        let typed = match input {
            FnArg::Typed(typed) => typed,
            FnArg::Receiver(receiver) => {
                let shared =
                    receiver.reference.is_some() && receiver.mutability.is_none() && receiver.colon_token.is_none();
                if matches!(target, Target::Method(_)) && shared {
                    continue;
                }
                return Err(syn::Error::new_spanned(
                    receiver,
                    match target {
                        Target::Function(_) => "put `#[prybox::expose]` on the `impl` block to expose methods",
                        _ => {
                            "the container shares services, so exposed methods take `&self`; mark this one `#[prybox::expose(skip)]`"
                        }
                    },
                ));
            }
        };
        let binding = format_ident!("__prybox_argument_{}", position);
        let param_name = match &*typed.pat {
            Pat::Ident(pat) => pat.ident.unraw().to_string(),
            _ => format!("argument {}", position + 1),
        };
        let ty = &*typed.ty;

        if is_application_reference(ty) {
            call_arguments.push(quote!(&__app));
        } else if let Some(service) = inject_target(ty) {
            bindings.push(quote!(let #binding = ::laravel::resolve::<#service>().await?;));
            call_arguments.push(quote!(#binding));
        } else if let Type::Reference(reference) = ty {
            return Err(syn::Error::new_spanned(
                reference,
                "exposed functions take owned values from scripts (such as `String`, not `&str`); only `&Application` may be borrowed. Mark a method `#[prybox::expose(skip)]` to leave it out",
            ));
        } else {
            // A model takes its key or a record; anything else goes through serde...
            bindings.push(quote! {
                let #binding: #ty = (&&&&#p::Arg::<#ty>::new()).script_argument(&__args, #index, #script_name, #param_name).await?;
            });
            call_arguments.push(quote!(#binding));
            let ty_string = quote!(#ty).to_string().replace(' ', "");
            params.push(quote!((#param_name, #ty_string)));
            index += 1;
        }
    }

    let invoke = match target {
        Target::Function(ident) => quote!(#ident(#(#call_arguments),*)),
        Target::Method(ident) => {
            // The service, built the container's way: `#[singleton]`, `#[bind]`, or a provider.
            bindings.insert(0, quote!(let __service = ::laravel::resolve::<Self>().await?;));
            quote!(__service.#ident(#(#call_arguments),*))
        }
        Target::Associated(ident) => quote!(Self::#ident(#(#call_arguments),*)),
    };
    let call = if signature.asyncness.is_some() {
        quote!(#invoke.await)
    } else {
        invoke
    };
    // A model, or an `Option` or `Vec` of one, goes to the script as records it can call the
    // model's methods on...
    let show = quote! {{
        #[allow(unused_imports)]
        use #p::{ShowFallback as _, ShowModel as _, ShowModels as _, ShowOptionalModel as _, ShowSerialize as _};
        (&&&#p::Shown(&value)).show(#script_name)
    }};
    let result = match &signature.output {
        ReturnType::Default => quote! {{ #call; ::core::result::Result::Ok(#p::Json::Null) }},
        ReturnType::Type(_, ty) if returns_result(ty) => quote! {
            match #call {
                ::core::result::Result::Ok(value) => #show,
                // An error that converts into Laravel's, or one that only displays, as discovered
                // methods accept...
                ::core::result::Result::Err(error) => {
                    #[allow(unused_imports)]
                    use #p::{FailDisplay as _, FailFallback as _, FailInto as _};
                    ::core::result::Result::Err((&&#p::Failure::new(error)).into_error())
                }
            }
        },
        ReturnType::Type(..) => quote! {{ let value = #call; #show }},
    };

    Ok(Exposed {
        body: quote! {
            ::std::boxed::Box::pin(async move {
                #[allow(unused_imports)]
                use #p::{ArgDeserialize as _, ArgModel as _, ArgOptionalModel as _};
                ::prybox::__prybox_without_database! {
                    #[allow(unused_imports)]
                    use #p::ArgFallback as _;
                }
                #(#bindings)*
                #result
            })
        },
        params,
    })
}

fn doc_comment(attrs: &[Attribute]) -> String {
    attrs
        .iter()
        .filter(|attr| attr.path().is_ident("doc"))
        .filter_map(|attr| match &attr.meta {
            syn::Meta::NameValue(meta) => match &meta.value {
                syn::Expr::Lit(syn::ExprLit {
                    lit: syn::Lit::Str(text),
                    ..
                }) => Some(text.value().trim().to_owned()),
                _ => None,
            },
            _ => None,
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn expose_function(args: ExposeArgs, function: ItemFn) -> syn::Result<TokenStream2> {
    let p = quote!(::prybox::__private);
    let ident = &function.sig.ident;
    let rust_name = ident.unraw().to_string();
    let script_name = args.name.unwrap_or_else(|| camel_case(&rust_name));
    let wrapper = format_ident!("__prybox_expose_{}", rust_name);
    let Exposed { body, params } = expose_signature(&function.sig, Target::Function(ident), &script_name)?;
    let doc = doc_comment(&function.attrs);
    let read_only = args.read_only;
    let cfgs = cfg_attributes(&function.attrs);

    let span = function.span();
    Ok(quote::quote_spanned! {span=>
        #function

        #(#cfgs)*
        #[doc(hidden)]
        #[allow(non_snake_case, unused_variables, clippy::needless_borrow)]
        fn #wrapper(
            __app: ::laravel::Application,
            __args: ::std::vec::Vec<#p::Json>,
        ) -> #p::BoxFuture<'static, ::laravel::Result<#p::Json>> {
            #body
        }

        #(#cfgs)*
        #p::inventory::submit! {
            #p::FnRegistration {
                name: #script_name,
                path: ::core::concat!(::core::module_path!(), "::", #rust_name),
                read_only: #read_only,
                params: &[#(#params),*],
                doc: #doc,
                call: #wrapper,
            }
        }
    })
}

/// Whether an attribute is `#[prybox::expose]` (or `#[expose]`, imported).
fn is_expose_attribute(attr: &Attribute) -> bool {
    attr.path()
        .segments
        .last()
        .is_some_and(|segment| segment.ident == "expose")
}

/// `#[prybox::expose] impl Billing { .. }`: each `pub fn` taking `&self` becomes
/// `Billing.method(..)` in scripts, calling the service the container resolves.
fn expose_impl(args: ExposeArgs, mut block: syn::ItemImpl) -> syn::Result<TokenStream2> {
    let p = quote!(::prybox::__private);
    if let Some((_, path, _)) = &block.trait_ {
        return Err(syn::Error::new_spanned(
            path,
            "`#[prybox::expose]` goes on the service's own `impl` block, not a trait impl; scripts resolve the concrete type",
        ));
    }
    if !block.generics.params.is_empty() {
        return Err(syn::Error::new_spanned(
            &block.generics,
            "`#[prybox::expose]` can't expose a generic `impl` block",
        ));
    }
    let self_ty = block.self_ty.clone();
    let Type::Path(type_path) = &*self_ty else {
        return Err(syn::Error::new_spanned(
            &self_ty,
            "`#[prybox::expose]` exposes a named service type",
        ));
    };
    let type_name = type_path
        .path
        .segments
        .last()
        .map(|segment| segment.ident.unraw().to_string())
        .unwrap_or_default();
    let service_name = args.name.clone().unwrap_or_else(|| type_name.clone());

    let mut wrappers = Vec::new();
    let mut registrations = Vec::new();
    let mut errors: Option<syn::Error> = None;
    let mut fail = |error: syn::Error| match &mut errors {
        Some(errors) => errors.combine(error),
        None => errors = Some(error),
    };
    for item in &mut block.items {
        let syn::ImplItem::Fn(method) = item else { continue };
        let mut method_args = ExposeArgs::default();
        let mut marked = false;
        let mut kept = Vec::with_capacity(method.attrs.len());
        for attr in std::mem::take(&mut method.attrs) {
            if is_expose_attribute(&attr) {
                marked = true;
                let tokens = match &attr.meta {
                    syn::Meta::Path(_) => TokenStream2::new(),
                    syn::Meta::List(list) => list.tokens.clone(),
                    syn::Meta::NameValue(meta) => {
                        fail(syn::Error::new_spanned(meta, "use `#[prybox::expose(..)]`"));
                        continue;
                    }
                };
                match parse_expose_args(tokens, true) {
                    Ok(parsed) => method_args = parsed,
                    Err(error) => fail(error),
                }
            } else {
                kept.push(attr);
            }
        }
        method.attrs = kept;
        if method_args.skip {
            continue;
        }

        let takes_self = method.sig.receiver().is_some();
        let public = matches!(method.vis, syn::Visibility::Public(_));
        // Every public method that takes `self`; other functions only when marked.
        if !(marked || (public && takes_self)) {
            continue;
        }

        let ident = method.sig.ident.clone();
        let rust_name = ident.unraw().to_string();
        let method_name = method_args.name.clone().unwrap_or_else(|| camel_case(&rust_name));
        let script_name = format!("{service_name}.{method_name}");
        let target = if takes_self {
            Target::Method(&ident)
        } else {
            Target::Associated(&ident)
        };
        let Exposed { body, params } = match expose_signature(&method.sig, target, &script_name) {
            Ok(exposed) => exposed,
            Err(error) => {
                fail(error);
                continue;
            }
        };
        let wrapper = format_ident!("__prybox_expose_{}", rust_name);
        let doc = doc_comment(&method.attrs);
        let read_only = args.read_only || method_args.read_only;
        let path = format!("{type_name}::{rust_name}");
        // A method that only some builds have gets glue only in those...
        let mut cfgs = cfg_attributes(&block.attrs);
        cfgs.extend(cfg_attributes(&method.attrs));

        wrappers.push(quote! {
            #(#cfgs)*
            #[doc(hidden)]
            #[allow(non_snake_case, unused_variables, clippy::needless_borrow)]
            fn #wrapper(
                __app: ::laravel::Application,
                __args: ::std::vec::Vec<#p::Json>,
            ) -> #p::BoxFuture<'static, ::laravel::Result<#p::Json>> {
                #body
            }
        });
        registrations.push(quote! {
            #(#cfgs)*
            #p::inventory::submit! {
                #p::FnRegistration {
                    name: #script_name,
                    path: ::core::concat!(::core::module_path!(), "::", #path),
                    read_only: #read_only,
                    params: &[#(#params),*],
                    doc: #doc,
                    call: <#self_ty>::#wrapper,
                }
            }
        });
    }

    // On errors, keep the block as written (minus the attributes), so only the errors show.
    if let Some(errors) = errors {
        let errors = errors.to_compile_error();
        return Ok(quote!(#block #errors));
    }
    if wrappers.is_empty() {
        return Err(syn::Error::new_spanned(
            &block.self_ty,
            "`#[prybox::expose]` found nothing to expose: it exposes each `pub fn` that takes `&self`, and functions marked `#[prybox::expose]`",
        ));
    }

    let span = block.span();
    let block_cfgs = cfg_attributes(&block.attrs);
    Ok(quote::quote_spanned! {span=>
        #block

        #(#block_cfgs)*
        impl #self_ty {
            #(#wrappers)*
        }

        #(#registrations)*
    })
}

/// A configuration section's key in `config()`: `StripeConfig` is `stripe`, `PaymentSettings` is
/// `payment_settings`.
fn section_key(name: &str) -> String {
    // A word starts at a capital after a lowercase letter or a digit, or at the last capital of
    // an acronym, so `AWSConfig` is `aws_config`...
    let chars: Vec<char> = name.chars().collect();
    let mut snake = String::new();
    for (index, c) in chars.iter().enumerate() {
        if c.is_uppercase() && index > 0 {
            let previous = chars[index - 1];
            let next_lower = chars.get(index + 1).is_some_and(|next| next.is_lowercase());
            if previous.is_lowercase() || previous.is_ascii_digit() || (previous.is_uppercase() && next_lower) {
                snake.push('_');
            }
        }
        snake.extend(c.to_lowercase());
    }
    match snake.strip_suffix("_config") {
        Some(stripped) if !stripped.is_empty() => stripped.to_owned(),
        _ => snake,
    }
}

fn camel_case(snake: &str) -> String {
    let mut out = String::with_capacity(snake.len());
    let mut upper = false;
    for (index, c) in snake.trim_start_matches('_').chars().enumerate() {
        if c == '_' {
            upper = index > 0;
        } else if upper {
            out.extend(c.to_uppercase());
            upper = false;
        } else {
            out.push(c);
        }
    }
    out
}

fn is_application_reference(ty: &Type) -> bool {
    let Type::Reference(reference) = ty else { return false };
    if reference.mutability.is_some() {
        return false;
    }
    matches!(&*reference.elem, Type::Path(path) if path.path.segments.last().is_some_and(|segment| segment.ident == "Application"))
}

/// `T` in `Inject<T>`.
fn inject_target(ty: &Type) -> Option<&Type> {
    let Type::Path(path) = ty else { return None };
    let segment = path.path.segments.last()?;
    if segment.ident != "Inject" {
        return None;
    }
    let PathArguments::AngleBracketed(arguments) = &segment.arguments else {
        return None;
    };
    arguments.args.iter().find_map(|argument| match argument {
        GenericArgument::Type(ty) => Some(ty),
        _ => None,
    })
}

fn returns_result(ty: &Type) -> bool {
    matches!(ty, Type::Path(path) if path.path.segments.last().is_some_and(|segment| segment.ident == "Result"))
}

#[cfg(test)]
mod tests {
    #[test]
    fn names_config_sections_by_word() {
        assert_eq!(super::section_key("PaymentsConfig"), "payments");
        assert_eq!(super::section_key("PaymentSettings"), "payment_settings");
        assert_eq!(super::section_key("AWSConfig"), "aws");
        assert_eq!(super::section_key("OAuth2Client"), "o_auth2_client");
    }

    #[test]
    fn ties_every_parameter_it_reads_to_a_declared_witness() {
        let method: syn::ImplItemFn =
            syn::parse_quote! { pub fn shelf(&self, book: Option<Book>, limit: i64) -> i64 { 0 } };
        let names = ["Book".to_owned()];
        let found = super::discovered_params(&method.sig, false, "Catalog.shelf", &names, &names)
            .unwrap()
            .unwrap();
        let tie = found.tie(&quote::quote!(<Catalog>::shelf), &method.sig).to_string();
        for witness in ["__prybox_type_1", "__prybox_type_2"] {
            assert!(
                tie.contains(&format!("let {witness}")) && tie.contains(&format!("{witness} . value ()")),
                "{tie}"
            );
        }
    }

    use super::*;

    #[test]
    fn names_config_sections() {
        assert_eq!(section_key("StripeConfig"), "stripe");
        assert_eq!(section_key("PaymentSettings"), "payment_settings");
        assert_eq!(section_key("Config"), "config");
    }

    #[test]
    fn converts_names_to_camel_case() {
        assert_eq!(camel_case("reparse_book"), "reparseBook");
        assert_eq!(camel_case("stats"), "stats");
        assert_eq!(camel_case("book_stats_by_year"), "bookStatsByYear");
        assert_eq!(camel_case("_private_thing"), "privateThing");
    }

    #[test]
    fn knows_what_serde_can_read() {
        let crate_types = vec!["Refund".to_owned()];
        for ty in [
            "i64",
            "String",
            "Option<Vec<u32>>",
            "HashMap<String, f64>",
            "serde_json::Value",
            "(i64, bool)",
            "Refund",
            "Option<Refund>",
        ] {
            let ty: Type = syn::parse_str(ty).unwrap();
            assert!(deserializable(&ty, &crate_types), "{}", quote!(#ty));
        }
        for ty in [
            "&str",
            "Client",
            "Option<Client>",
            "impl Into<String>",
            "Section<Config>",
        ] {
            let ty: Type = syn::parse_str(ty).unwrap();
            assert!(!deserializable(&ty, &crate_types), "{}", quote!(#ty));
        }
    }

    #[test]
    fn visibility_from_the_macros_module() {
        let vis = |source: &str| -> syn::Visibility { syn::parse_str(source).unwrap() };
        assert!(reaches(&vis(""), 0) && !reaches(&vis(""), 1));
        assert!(reaches(&vis("pub"), 3) && reaches(&vis("pub(crate)"), 3));
        assert!(reaches(&vis("pub(super)"), 1) && !reaches(&vis("pub(super)"), 2));
    }

    #[test]
    fn follows_pub_use_aliases() {
        let mut scan = ServiceScan {
            at_crate_root: true,
            ..ServiceScan::default()
        };
        let services = vec![Ident::new("services", Span::call_site())];
        let tree: syn::ItemUse = syn::parse_str("pub use catalog::{Catalog, Shelf as Rack};").unwrap();
        collect_aliases(&tree.tree, &services, &services, &[], &mut scan);
        let tree: syn::ItemUse = syn::parse_str("pub use crate::billing::*;").unwrap();
        collect_aliases(&tree.tree, &services, &services, &[], &mut scan);
        let found: Vec<(String, String, String)> = scan
            .aliases
            .iter()
            .map(|alias| {
                let module = alias
                    .target_module
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join("::");
                let name = alias.name.as_ref().map_or("*".to_owned(), ToString::to_string);
                (
                    name,
                    module,
                    alias.target.as_ref().map_or("*".to_owned(), ToString::to_string),
                )
            })
            .collect();
        assert_eq!(
            found,
            [
                ("Catalog".into(), "services::catalog".into(), "Catalog".into()),
                ("Rack".into(), "services::catalog".into(), "Shelf".into()),
                ("*".into(), "billing".into(), "*".into()),
            ]
        );
    }

    #[test]
    fn finds_secret_columns() {
        let ty: Type = syn::parse_quote!(PasswordHash);
        assert_eq!(secret(&ty).unwrap().kind, "PasswordHash");
        let ty: Type = syn::parse_quote!(Option<laravel::crypt::Encrypted<String>>);
        let found = secret(&ty).unwrap();
        assert!(found.optional && found.kind == "Encrypted");
        let ty: Type = syn::parse_quote!(Option<String>);
        assert!(secret(&ty).is_none());
    }
}
