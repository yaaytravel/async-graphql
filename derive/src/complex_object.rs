use std::str::FromStr;

use proc_macro::TokenStream;
use proc_macro2::Ident;
use quote::quote;
use syn::{
    Block, Error, FnArg, GenericArgument, ImplItem, ImplItemFn, ItemImpl, Pat, PathArguments,
    ReturnType, Token, Type, TypeReference, ext::IdentExt, punctuated::Punctuated,
};

use crate::{
    args::{self, RenameRuleExt, RenameTarget, TypeDirectiveLocation},
    output_type::OutputType,
    static_desc,
    utils::{
        GeneratorResult, extract_input_args, gen_deprecation, gen_directive_calls,
        gen_no_such_field, gen_resolve_field_value, generate_default, generate_guards,
        get_cfg_attrs, get_crate_path, get_rustdoc, get_type_path_and_name, parse_complexity_expr,
        parse_graphql_attrs, remove_graphql_attrs, visible_fn,
    },
};

pub fn generate(
    object_args: &args::ComplexObject,
    item_impl: &mut ItemImpl,
) -> GeneratorResult<TokenStream> {
    let crate_name = get_crate_path(&object_args.crate_path, object_args.internal);
    let (self_ty, _) = get_type_path_and_name(item_impl.self_ty.as_ref())?;
    let generics = &item_impl.generics;
    let where_clause = &item_impl.generics.where_clause;

    let mut resolvers = Vec::new();
    let mut flattened_resolvers = Vec::new();
    let mut batch_fields = Vec::new();
    let mut batch_resolvers = Vec::new();
    let mut schema_fields = Vec::new();
    // The static table's fields, `None` once something cannot be static.
    let self_type: Option<Type> = match item_impl.self_ty.as_ref() {
        Type::Path(_) => Some(item_impl.self_ty.as_ref().clone()),
        _ => None,
    };
    let mut static_fields: Option<Vec<proc_macro2::TokenStream>> =
        (generics.params.is_empty() && self_type.is_some()).then(Vec::new);

    // Computation of the derived fields
    let mut derived_impls = vec![];
    for item in &mut item_impl.items {
        if let ImplItem::Fn(method) = item {
            let method_args: args::ComplexObjectField =
                parse_graphql_attrs(&method.attrs)?.unwrap_or_default();

            for derived in method_args.derived {
                if let Some(name) = derived.name
                    && let Some(into) = derived.into
                {
                    let base_function_name = &method.sig.ident;
                    let with = derived.with;
                    let into = Type::Verbatim(proc_macro2::TokenStream::from_str(&into).unwrap());

                    let mut new_impl = method.clone();
                    new_impl.sig.ident = name;
                    new_impl.sig.output =
                        syn::parse2::<ReturnType>(quote! { -> #crate_name::Result<#into> })
                            .expect("invalid result type");

                    let should_create_context = new_impl.sig.inputs.iter().nth(1).is_none_or(|x| {
                        if let FnArg::Typed(pat) = x
                            && let Type::Reference(TypeReference { elem, .. }) = &*pat.ty
                            && let Type::Path(path) = elem.as_ref()
                        {
                            return path.path.segments.last().unwrap().ident != "Context";
                        };
                        true
                    });

                    if should_create_context {
                        let arg_ctx = syn::parse2::<FnArg>(quote! { ctx: &Context<'_> })
                            .expect("invalid arg type");
                        new_impl.sig.inputs.insert(1, arg_ctx);
                    }

                    let other_atts: Punctuated<Ident, Token![,]> = Punctuated::from_iter(
                        new_impl
                            .sig
                            .inputs
                            .iter()
                            .filter_map(|x| match x {
                                FnArg::Typed(pat) => match &*pat.pat {
                                    Pat::Ident(ident) => Some(Ok(ident.ident.clone())),
                                    _ => Some(Err(Error::new_spanned(
                                        pat,
                                        "Must be a simple argument",
                                    ))),
                                },
                                FnArg::Receiver(_) => None,
                            })
                            .collect::<Result<Vec<Ident>, Error>>()?
                            .into_iter(),
                    );

                    // The base method returns a plain value or a `Result`, as
                    // written.
                    let base_value = quote! {{
                        use #crate_name::resolver_utils::{FieldReturnResult as _, FieldReturnValue as _};
                        let value = #self_ty::#base_function_name(&self, #other_atts).await;
                        (&value).field_return_kind().convert(value)?
                    }};
                    let new_block = match with {
                        Some(with) => quote!({
                            ::std::result::Result::Ok(#with(#base_value))
                        }),
                        None => quote!({
                            ::std::result::Result::Ok(#base_value.into())
                        }),
                    };

                    new_impl.block = syn::parse2::<Block>(new_block).expect("invalid block");

                    derived_impls.push(ImplItem::Fn(new_impl));
                }
            }
        }
    }
    item_impl.items.append(&mut derived_impls);

    for item in &mut item_impl.items {
        if let ImplItem::Fn(method) = item {
            let method_args: args::ComplexObjectField =
                parse_graphql_attrs(&method.attrs)?.unwrap_or_default();
            if method_args.skip {
                remove_graphql_attrs(&mut method.attrs);
                continue;
            }
            let is_async = method.sig.asyncness.is_some();
            let cfg_attrs = get_cfg_attrs(&method.attrs);

            if method_args.flatten || !cfg_attrs.is_empty() {
                static_fields = None;
            }
            if method_args.flatten {
                // Only used to inject the context placeholder if required.
                extract_input_args::<args::Argument>(&crate_name, method)?;

                let ty = match &method.sig.output {
                    ReturnType::Type(_, ty) => OutputType::parse(ty)?,
                    ReturnType::Default => {
                        return Err(Error::new_spanned(
                            &method.sig.output,
                            "Flatten resolver must have a return type",
                        )
                        .into());
                    }
                };
                let ty = ty.value_type();
                let ident = &method.sig.ident;

                let assert_generics = (!generics.params.is_empty()).then(|| {
                    let generics_list = &generics.params;
                    quote! { for(#generics_list) }
                });

                schema_fields.push(quote! {
                    #crate_name::static_assertions_next::assert_impl!(#assert_generics #ty: #crate_name::ObjectType);
                    <#ty>::create_type_info(registry);
                    if let #crate_name::registry::MetaType::Object { fields: obj_fields, .. } =
                        registry.create_fake_output_type::<#ty>() {
                        fields.extend(obj_fields);
                    }
                });

                let flattened_resolver = if is_async {
                    quote! {
                        #(#cfg_attrs)*
                        if let ::std::option::Option::Some(value) = #crate_name::ContainerType::resolve_field(&self.#ident(ctx).await, ctx).await? {
                            return ::std::result::Result::Ok(std::option::Option::Some(value));
                        }
                    }
                } else {
                    quote! {
                        #(#cfg_attrs)*
                        let value = self.#ident(ctx);
                        if let ::std::option::Option::Some(value) = #crate_name::ContainerType::resolve_field(&value, ctx).await? {
                            return ::std::result::Result::Ok(std::option::Option::Some(value));
                        }
                    }
                };
                flattened_resolvers.push(flattened_resolver);

                remove_graphql_attrs(&mut method.attrs);
                continue;
            }

            let field_name = method_args.name.clone().unwrap_or_else(|| {
                object_args
                    .rename_fields
                    .rename(method.sig.ident.unraw().to_string(), RenameTarget::Field)
            });
            let field_desc_value = get_rustdoc(&method.attrs)?;
            let has_field_desc = field_desc_value.is_some();
            let field_desc = field_desc_value
                .map(|s| quote! { ::std::option::Option::Some(::std::string::ToString::to_string(#s)) })
                .unwrap_or_else(|| quote! {::std::option::Option::None});
            let field_deprecation = gen_deprecation(&method_args.deprecation, &crate_name);
            let external = method_args.external;
            let shareable = method_args.shareable;
            let directives = gen_directive_calls(
                &crate_name,
                &method_args.directives,
                TypeDirectiveLocation::FieldDefinition,
            );
            let override_from = match &method_args.override_from {
                Some(from) => {
                    quote! { ::std::option::Option::Some(::std::string::ToString::to_string(#from)) }
                }
                None => quote! { ::std::option::Option::None },
            };
            let inaccessible = method_args.inaccessible;
            let tags = method_args
                .tags
                .iter()
                .map(|tag| quote!(::std::string::ToString::to_string(#tag)))
                .collect::<Vec<_>>();
            let requires_scopes = method_args
                .requires_scopes
                .iter()
                .map(|scopes| quote!(::std::string::ToString::to_string(#scopes)))
                .collect::<Vec<_>>();
            let requires = match &method_args.requires {
                Some(requires) => {
                    quote! { ::std::option::Option::Some(::std::string::ToString::to_string(#requires)) }
                }
                None => quote! { ::std::option::Option::None },
            };
            let provides = match &method_args.provides {
                Some(provides) => {
                    quote! { ::std::option::Option::Some(::std::string::ToString::to_string(#provides)) }
                }
                None => quote! { ::std::option::Option::None },
            };
            let cache_control = {
                let public = method_args.cache_control.is_public();
                let max_age = if method_args.cache_control.no_cache {
                    -1
                } else {
                    method_args.cache_control.max_age as i32
                };
                quote! {
                    #crate_name::CacheControl {
                        public: #public,
                        max_age: #max_age,
                    }
                }
            };

            let has_cache_control = method_args.cache_control.no_cache
                || method_args.cache_control.max_age != 0
                || !method_args.cache_control.is_public();
            let has_deprecation =
                !matches!(method_args.deprecation, args::Deprecation::NoDeprecated);
            let has_external = external;
            let has_shareable = shareable;
            let has_inaccessible = inaccessible;
            let has_requires = method_args.requires.is_some();
            let has_provides = method_args.provides.is_some();
            let has_override_from = method_args.override_from.is_some();
            let has_visible = !matches!(method_args.visible, None | Some(args::Visible::None));
            let has_tags = !method_args.tags.is_empty();
            let has_complexity = method_args.complexity.is_some();
            let has_directives = !method_args.directives.is_empty();
            let has_requires_scopes = !method_args.requires_scopes.is_empty();

            // Its first parameter is the objects instead of `self`.
            let objects = if method_args.batch {
                Some(take_batch_objects(method)?)
            } else {
                None
            };
            let args = extract_input_args::<args::Argument>(&crate_name, method)?;
            if let Some(objects) = objects {
                method.sig.inputs[0] = objects;
            }
            let mut schema_args = Vec::new();
            let mut use_params = Vec::new();
            let mut get_params = Vec::new();

            for (
                ident,
                ty,
                args::Argument {
                    name,
                    desc,
                    default,
                    default_with,
                    validator,
                    process_with,
                    visible,
                    inaccessible,
                    tags,
                    secret,
                    directives,
                    deprecation,
                    ..
                },
            ) in &args
            {
                let name = name.clone().unwrap_or_else(|| {
                    object_args
                        .rename_args
                        .rename(ident.ident.unraw().to_string(), RenameTarget::Argument)
                });
                let has_desc = desc.is_some();
                let default = generate_default(default, default_with)?;
                let schema_default = default.as_ref().map(|value| {
                    quote! {
                        ::std::option::Option::Some(::std::string::ToString::to_string(
                            &<#ty as #crate_name::InputType>::to_value(&#value)
                        ))
                    }
                });

                let has_visible = visible.is_some();
                let visible = visible_fn(visible);
                let has_tags = !tags.is_empty();
                let tags = tags
                    .iter()
                    .map(|tag| quote!(::std::string::ToString::to_string(#tag)))
                    .collect::<Vec<_>>();
                let has_directives = !directives.is_empty();
                let directives = gen_directive_calls(
                    &crate_name,
                    directives,
                    TypeDirectiveLocation::ArgumentDefinition,
                );
                let has_deprecation = !matches!(deprecation, args::Deprecation::NoDeprecated);
                let deprecation_expr = gen_deprecation(deprecation, &crate_name);

                let mut arg_sets = Vec::new();
                if has_desc {
                    let desc = desc.as_ref().expect("checked desc");
                    arg_sets.push(quote! {
                        arg.description = ::std::option::Option::Some(::std::string::ToString::to_string(#desc));
                    });
                }
                if let Some(schema_default) = schema_default {
                    arg_sets.push(quote!(arg.default_value = #schema_default;));
                }
                if has_deprecation {
                    arg_sets.push(quote!(arg.deprecation = #deprecation_expr;));
                }
                if has_visible {
                    arg_sets.push(quote!(arg.visible = #visible;));
                }
                if *inaccessible {
                    arg_sets.push(quote!(arg.inaccessible = true;));
                }
                if has_tags {
                    arg_sets.push(quote!(arg.tags = ::std::vec![ #(#tags),* ];));
                }
                if *secret {
                    arg_sets.push(quote!(arg.is_secret = true;));
                }
                if has_directives {
                    arg_sets
                        .push(quote!(arg.directive_invocations = ::std::vec![ #(#directives),* ];));
                }

                schema_args.push(quote! {
                    {
                        let arg = #crate_name::registry::add_input_value(
                            &mut field.args,
                            #name,
                            <#ty as #crate_name::InputType>::create_type_info(registry),
                        );
                        #(#arg_sets)*
                    }
                });

                let param_ident = &ident.ident;
                use_params.push(quote! { #param_ident });

                let default = match default {
                    Some(default) => {
                        quote! { ::std::option::Option::Some(|| -> #ty { #default }) }
                    }
                    None => quote! { ::std::option::Option::None },
                };

                let param_ident = &ident.ident;
                let process_with = match process_with.as_ref() {
                    Some(fn_path) => quote! { #fn_path(&mut #param_ident); },
                    None => Default::default(),
                };

                let validators = validator.clone().unwrap_or_default().create_validators(
                    &crate_name,
                    quote!(&#ident),
                    Some(quote!(.map_err(|err| err.into_server_error(__pos)))),
                )?;

                let mut non_mut_ident = ident.clone();
                non_mut_ident.mutability = None;
                get_params.push(quote! {
                    #[allow(non_snake_case, unused_mut)]
                    let (__pos, mut #non_mut_ident) = ctx.param_value::<#ty>(#name, #default)?;
                    #process_with
                    #validators
                    #[allow(non_snake_case)]
                    let #ident = #non_mut_ident;
                });
            }

            let output = method.sig.output.clone();
            let ty = match &output {
                ReturnType::Type(_, ty) => OutputType::parse(ty)?,
                ReturnType::Default => {
                    return Err(
                        Error::new_spanned(&output, "Resolver must have a return type").into(),
                    );
                }
            };
            let schema_ty = if method_args.batch {
                batch_value_type(&ty)?
            } else {
                ty.value_type()
            };
            let visible = visible_fn(&method_args.visible);

            let complexity = if let Some(complexity) = &method_args.complexity {
                let (variables, expr) = parse_complexity_expr(complexity.clone())?;
                let mut parse_args = Vec::new();
                for variable in variables {
                    if let Some((
                        ident,
                        ty,
                        args::Argument {
                            name,
                            default,
                            default_with,
                            ..
                        },
                    )) = args
                        .iter()
                        .find(|(pat_ident, _, _)| pat_ident.ident == variable)
                    {
                        let default = match generate_default(default, default_with)? {
                            Some(default) => {
                                quote! { ::std::option::Option::Some(|| -> #ty { #default }) }
                            }
                            None => quote! { ::std::option::Option::None },
                        };
                        let name = name.clone().unwrap_or_else(|| {
                            object_args
                                .rename_args
                                .rename(ident.ident.unraw().to_string(), RenameTarget::Argument)
                        });
                        parse_args.push(quote! {
                            let #ident: #ty = __ctx.param_value(__variables_definition, __field, #name, #default)?;
                        });
                    }
                }
                quote! {
                    Some(|__ctx, __variables_definition, __field, child_complexity| {
                        #(#parse_args)*
                        Ok(#expr)
                    })
                }
            } else {
                quote! { ::std::option::Option::None }
            };

            let mut field_sets = Vec::new();
            if has_field_desc {
                field_sets.push(quote!(field.description = #field_desc;));
            }
            if has_deprecation {
                field_sets.push(quote!(field.deprecation = #field_deprecation;));
            }
            if has_cache_control {
                field_sets.push(quote!(field.cache_control = #cache_control;));
            }
            if has_external {
                field_sets.push(quote!(field.external = true;));
            }
            if has_provides {
                field_sets.push(quote!(field.provides = #provides;));
            }
            if has_requires {
                field_sets.push(quote!(field.requires = #requires;));
            }
            if has_shareable {
                field_sets.push(quote!(field.shareable = true;));
            }
            if has_inaccessible {
                field_sets.push(quote!(field.inaccessible = true;));
            }
            if has_tags {
                field_sets.push(quote!(field.tags = ::std::vec![ #(#tags),* ];));
            }
            if has_override_from {
                field_sets.push(quote!(field.override_from = #override_from;));
            }
            if has_visible {
                field_sets.push(quote!(field.visible = #visible;));
            }
            if has_complexity {
                field_sets.push(quote!(field.compute_complexity = #complexity;));
            }
            if has_directives {
                field_sets
                    .push(quote!(field.directive_invocations = ::std::vec![ #(#directives),* ];));
            }
            if has_requires_scopes {
                field_sets
                    .push(quote!(field.requires_scopes = ::std::vec![ #(#requires_scopes),* ];));
            }

            if let Some(fields) = &mut static_fields {
                let desc = (method_args.directives.is_empty() && method_args.complexity.is_none())
                    .then(|| {
                        let description = static_desc::doc_literal(&method.attrs).ok()?;
                        let self_type = self_type.as_ref();
                        let ty = static_desc::static_type(&schema_ty, self_type)?;
                        let args = static_desc::args(
                            &crate_name,
                            self_type,
                            args.iter().map(|(ident, ty, arg)| {
                                let name = arg.name.clone().unwrap_or_else(|| {
                                    object_args.rename_args.rename(
                                        ident.ident.unraw().to_string(),
                                        RenameTarget::Argument,
                                    )
                                });
                                (name, ty, arg)
                            }),
                        )?;
                        static_desc::field(
                            &crate_name,
                            &static_desc::Field {
                                name: &field_name,
                                description: description.as_deref(),
                                ty: &ty,
                                args,
                                deprecation: &method_args.deprecation,
                                cache_control: &method_args.cache_control,
                                external: method_args.external,
                                requires: method_args.requires.as_deref(),
                                provides: method_args.provides.as_deref(),
                                visible: &method_args.visible,
                                shareable: method_args.shareable,
                                inaccessible: method_args.inaccessible,
                                tags: &method_args.tags,
                                override_from: method_args.override_from.as_deref(),
                                requires_scopes: &method_args.requires_scopes,
                            },
                        )
                    })
                    .flatten();
                match desc {
                    Some(desc) => fields.push(desc),
                    None => static_fields = None,
                }
            }

            schema_fields.push(quote! {
                #(#cfg_attrs)*
                {
                    let mut field = #crate_name::registry::MetaField::new(
                        ::std::string::ToString::to_string(#field_name),
                        <#schema_ty as #crate_name::OutputType>::create_type_info(registry),
                    );
                    #(#schema_args)*
                    #(#field_sets)*
                    fields.push((::std::string::ToString::to_string(#field_name), field));
                }
            });

            let field_ident = &method.sig.ident;
            // A method returning a plain value is called as written and its
            // value wrapped here, rather than rewriting its body into a nested
            // async block.
            let batch_call = |objects: proc_macro2::TokenStream| {
                let call = quote!(Self::#field_ident(#objects, ctx, #(#use_params),*).await);
                match &ty {
                    OutputType::Value(_) => quote!(#call),
                    OutputType::Result(_) => quote! {
                        #call.map_err(|err| ::std::convert::Into::<#crate_name::Error>::into(err).into_server_error(ctx.item.pos))?
                    },
                }
            };
            let resolve_obj = if method_args.batch {
                let values = batch_call(quote!(&[self]));
                quote! {
                    {
                        let values = #values;
                        #crate_name::resolver_utils::single_batch_value(ctx, values)
                    }
                }
            } else if is_async {
                match &ty {
                    OutputType::Value(_) => quote! {
                        ::std::result::Result::Ok::<_, #crate_name::ServerError>(
                            self.#field_ident(ctx, #(#use_params),*).await
                        )
                    },
                    OutputType::Result(_) => quote! {
                        {
                            let res = self.#field_ident(ctx, #(#use_params),*).await;
                            res.map_err(|err| ::std::convert::Into::<#crate_name::Error>::into(err).into_server_error(ctx.item.pos))
                        }
                    },
                }
            } else {
                match &ty {
                    OutputType::Value(_) => {
                        quote! {
                            ::std::result::Result::Ok(self.#field_ident(ctx, #(#use_params),*))
                        }
                    }
                    OutputType::Result(_) => {
                        quote! {
                            self.#field_ident(ctx, #(#use_params),*)
                                .map_err(|err| {
                                    ::std::convert::Into::<#crate_name::Error>::into(err)
                                        .into_server_error(ctx.item.pos)
                                })
                        }
                    }
                }
            };

            let guard_map_err = quote! {
                .map_err(|err| err.into_server_error(ctx.item.pos))
            };
            let guard = match method_args.guard.as_ref().or(object_args.guard.as_ref()) {
                Some(code) => Some(generate_guards(&crate_name, code, guard_map_err)?),
                None => None,
            };

            let resolve_value = gen_resolve_field_value(&crate_name, quote!(&obj), true);
            let resolve_block = if is_async {
                quote! {
                    let f = async move {
                        #(#get_params)*
                        #guard
                        #resolve_obj
                    };
                    let obj = f.await.map_err(|err| ctx.set_error_path(err))?;
                    let ctx_obj = ctx.with_selection_set(&ctx.item.node.selection_set);
                    return #crate_name::OutputType::resolve(&obj, &ctx_obj, ctx.item)
                        .await
                        .map(::std::option::Option::Some);
                }
            } else {
                quote! {
                    #(#get_params)*
                    #guard
                    let obj = #resolve_obj.map_err(|err| ctx.set_error_path(err))?;
                    return #resolve_value;
                }
            };

            if method_args.batch {
                let slot = batch_fields.len() as u16;
                let values = batch_call(quote!(objects));
                batch_resolvers.push(quote! {
                    #slot => ::std::boxed::Box::pin(async move {
                        let ctx = &ctx;
                        let values = async move {
                            #(#get_params)*
                            #guard
                            ::std::result::Result::Ok::<_, #crate_name::ServerError>(#values)
                        };
                        let values = values.await?;
                        #crate_name::resolver_utils::resolve_batch_values(ctx, paths, values).await
                    }),
                });
                batch_fields.push(field_name.clone());
            }

            resolvers.push(quote! {
                #(#cfg_attrs)*
                #field_name => ::std::boxed::Box::pin(async move {
                    let ctx = &ctx;
                    #resolve_block
                }),
            });

            remove_graphql_attrs(&mut method.attrs);
        }
    }

    let field_list = match static_fields {
        Some(fields) => quote! {
            const FIELD_LIST: #crate_name::registry::FieldList =
                #crate_name::registry::FieldList::Static(&[ #(#fields),* ]);

            fn fields(registry: &mut #crate_name::registry::Registry) -> ::std::vec::Vec<(::std::string::String, #crate_name::registry::MetaField)> {
                <Self as #crate_name::ComplexObject>::FIELD_LIST.build(registry)
            }
        },
        None => quote! {
            fn fields(registry: &mut #crate_name::registry::Registry) -> ::std::vec::Vec<(::std::string::String, #crate_name::registry::MetaField)> {
                let mut fields = ::std::vec::Vec::new();
                #(#schema_fields)*
                fields
            }
        },
    };

    let batch = (!batch_fields.is_empty()).then(|| {
        quote! {
            const BATCH_FIELDS: &'static [&'static ::std::primitive::str] = &[#(#batch_fields),*];

            fn resolve_batch<'__batch>(
                objects: &'__batch [&'__batch Self],
                slot: ::std::primitive::u16,
                ctx: #crate_name::Context<'__batch>,
                paths: &'__batch [#crate_name::QueryPathNode<'__batch>],
            ) -> #crate_name::resolver_utils::BoxColumn<'__batch> {
                match slot {
                    #(#batch_resolvers)*
                    _ => ::std::unreachable!(),
                }
            }
        }
    });

    let no_such_field = gen_no_such_field(&flattened_resolvers);

    let expanded = quote! {
        #item_impl

        #[allow(clippy::all, clippy::pedantic)]
        impl #generics #crate_name::ComplexObject for #self_ty #where_clause {
            #field_list

            #batch

            // Each field boxes a future of its own. One async block for all of
            // them would be as large as the largest field's, and a list keeps
            // one per object while it waits.
            fn resolve_field_boxed<'__field>(
                &'__field self,
                ctx: #crate_name::Context<'__field>,
            ) -> #crate_name::resolver_utils::BoxFieldResult<'__field> {
                let item = ctx.item;
                match item.node.name.node.as_str() {
                    #(#resolvers)*
                    _ => #no_such_field,
                }
            }
        }
    };

    Ok(expanded.into())
}

/// Takes the first parameter of a `batch` resolver, the objects, and puts a
/// `self` in its place, as every other resolver has.
fn take_batch_objects(method: &mut ImplItemFn) -> Result<FnArg, Error> {
    if method.sig.asyncness.is_none() {
        return Err(Error::new_spanned(
            &method.sig,
            "A batch resolver must be async.",
        ));
    }
    if let Some(attr) = get_cfg_attrs(&method.attrs).first() {
        return Err(Error::new_spanned(
            attr,
            "A batch resolver cannot be left out with `cfg`.",
        ));
    }
    match method.sig.inputs.first_mut() {
        Some(first @ FnArg::Typed(_)) => Ok(std::mem::replace(first, syn::parse_quote!(&self))),
        _ => Err(Error::new_spanned(
            &method.sig,
            "The first parameter of a batch resolver must be the objects: `objects: &[&Self]`.",
        )),
    }
}

/// The type of the field a `batch` resolver is for: what it returns a `Vec` of.
fn batch_value_type(ty: &OutputType<'_>) -> Result<Type, Error> {
    let ty = ty.value_type();
    if let Type::Path(path) = &ty
        && let Some(last) = path.path.segments.last()
        && last.ident == "Vec"
        && let PathArguments::AngleBracketed(args) = &last.arguments
        && let Some(GenericArgument::Type(value)) = args.args.first()
    {
        return Ok(value.clone());
    }
    Err(Error::new_spanned(
        &ty,
        "A batch resolver must return a `Vec` with one value for each object.",
    ))
}
