//! Request-builder generation for the low-level client.
//!
//! This is part of the **Generation** stage of the Analysis → Planning → Generation → Output
//! pipeline (see [`super`]). For each method of a service it emits a fluent builder struct (e.g.
//! `CreateCatalogBuilder`) plus the `impl` block that lets callers set optional fields and `await`
//! the request. The builders are written to each service's `builders.rs` and complement the
//! low-level client emitted by [`super::client`]: the client constructs a builder, and the builder
//! drives the actual HTTP call.
//!
//! Builder setters carry the proto field documentation as `#[doc = "..."]` attributes, and
//! required-vs-optional partitioning comes from the per-method
//! [`GenerationPlan`](crate::analysis::GenerationPlan) computed during Planning. The emitted token
//! streams are pretty-printed through `super::format_tokens` before being returned as source
//! strings.

use itertools::Itertools;
use proc_macro2::TokenStream;
use quote::{format_ident, quote};
use syn::Path;

/// Generate the `#[doc = "..."]` attributes for a field or method, one per line.
///
/// Uses `doc` if present; otherwise generates a default `"Set <field_name>"` message.
fn field_doc_attr(doc: Option<&str>, field_name: &str) -> TokenStream {
    match doc.filter(|d| !d.trim().is_empty()) {
        Some(doc) => doc_tokens(Some(doc)),
        None => {
            let set_msg = format!(" Set {field_name}");
            quote! { #[doc = #set_msg] }
        }
    }
}

use super::{doc_tokens, format_tokens};
use crate::analysis::{BodyField, RequestParam, RequestType};
use crate::codegen::config::Runtime;
use crate::codegen::{MethodHandler, ServiceHandler};
use crate::parsing::types::{BaseType, RenderContext, unified_to_rust};

/// Generate builder code for all request types in a service, targeting `protocol`.
///
/// The builder layer is shared between REST and ConnectRPC — it only constructs the request proto
/// and calls `client.<method>(&request)`, which both low-level clients expose. `protocol` selects
/// which low-level client type the builders bind to (see
/// [`ServiceHandler::low_level_client_type`]) and which methods are in scope: REST builders are
/// emitted only for methods with an HTTP route; ConnectRPC builders are emitted for every method.
pub(crate) fn generate(
    service: &ServiceHandler<'_>,
    protocol: crate::codegen::ClientProtocol,
) -> crate::error::Result<String> {
    let builder_impls: Vec<_> = service
        .methods()
        .filter(|m| protocol == crate::codegen::ClientProtocol::Connect || m.plan.has_http_route)
        .map(|method| generate_request_builder(method, service, protocol))
        .try_collect()?;

    if builder_impls.is_empty() {
        return Ok(String::new());
    }

    let streams_messages = service.methods().any(|m| streams_messages(&m, protocol));
    generate_builders_module(service, &builder_impls, streams_messages)
}

/// Whether the low-level client returns the messages of `method` as a `Stream`. The Connect
/// client does for a server-streaming RPC; the REST client reads the whole answer.
fn streams_messages(method: &MethodHandler<'_>, protocol: crate::codegen::ClientProtocol) -> bool {
    protocol == crate::codegen::ClientProtocol::Connect && method.plan.metadata.server_streaming
}

/// Generate the complete builders module
fn generate_builders_module(
    service: &ServiceHandler<'_>,
    builder_tokens: &[TokenStream],
    streams_messages: bool,
) -> crate::error::Result<String> {
    let mod_path: Path = service.models_path();
    let foreign_models = service.foreign_models_imports();
    let result_path: Path = service.config.client_result_path();
    let empty_import = service.empty_request_import();

    // The streaming machinery (`into_stream`, `stream_paginated`, the futures
    // `Stream` traits) is emitted only for `List` methods. Pull its imports in
    // only when the service has at least one, so the imports aren't unused.
    let has_list = service
        .methods()
        .any(|m| matches!(m.plan.request_type, RequestType::List));

    // Boxed future/stream aliases the `IntoFuture` / `into_stream` impls return.
    // Natively they're `Send` (`BoxFuture`/`BoxStream`). When the client also builds
    // for wasm32 the browser transport's futures are `!Send`, so on wasm32 we alias to
    // the `Local*` (non-Send) variants — keeping one set of impls that compile
    // for both targets.
    let builds_for_wasm = service.config.builds_for_wasm();
    let box_alias = |name: TokenStream, native: TokenStream, local: TokenStream| {
        if builds_for_wasm {
            quote! {
                #[cfg(not(target_arch = "wasm32"))]
                type #name<'a, T> = #native<'a, T>;
                #[cfg(target_arch = "wasm32")]
                type #name<'a, T> = #local<'a, T>;
            }
        } else {
            quote! { type #name<'a, T> = #native<'a, T>; }
        }
    };
    let future_alias = box_alias(
        quote! { BoxFut },
        quote! { ::futures::future::BoxFuture },
        quote! { ::futures::future::LocalBoxFuture },
    );
    let stream_alias = if has_list || streams_messages {
        box_alias(
            quote! { BoxStr },
            quote! { ::futures::stream::BoxStream },
            quote! { ::futures::stream::LocalBoxStream },
        )
    } else {
        quote! {}
    };
    let box_aliases = quote! { #future_alias #stream_alias };
    let stream_helper_imports = if has_list {
        quote! {
            use futures::{TryStreamExt, StreamExt};
            use super::super::stream_paginated;
        }
    } else if streams_messages {
        quote! { use futures::{TryStreamExt, StreamExt}; }
    } else {
        quote! {}
    };

    let tokens = quote! {
        #![allow(unused_mut)]
        // The `use #mod_path::*` / `super::client::*` globs are convenience-wide;
        // not every builders module references every imported name (more so under
        // buffa). Silence unused-import noise rather than per-name pruning.
        #![allow(unused_imports)]
        #box_aliases
        #stream_helper_imports
        use std::future::IntoFuture;
        use #result_path;
        use #mod_path::*;
        #(#foreign_models)*
        #empty_import
        use super::client::*;

        #(#builder_tokens)*
    };

    format_tokens(tokens)
}

/// Generate a builder for a specific request type
fn generate_request_builder(
    method: MethodHandler<'_>,
    service: &ServiceHandler<'_>,
    protocol: crate::codegen::ClientProtocol,
) -> crate::error::Result<TokenStream> {
    let builder_ident = method.builder_type();
    let request_type_ident = method.input_type().ok_or_else(|| {
        crate::Error::Build(format!(
            "method `{}` has no input type (Empty input); cannot generate builder",
            method.plan.handler_function_name
        ))
    })?;
    let result_type = method.result_type();
    let client_type_ident = service.low_level_client_type(protocol);
    let method_name = format_ident!("{}", method.plan.handler_function_name);

    // Constructor params: all required parameters (path + required body fields)
    let required_params: Vec<&RequestParam> = method.required_parameters().collect();
    // Optional body fields get with_* setter methods (handles oneof variant expansion)
    let (_, optional_body) = method.split_body_fields();
    // Optional query params also get simple with_* setter methods
    let optional_query: Vec<&RequestParam> = method
        .optional_parameters()
        .filter(|p| matches!(p, RequestParam::Query(_)))
        .collect();

    // The `..Default::default()` spread in the constructor is only meaningful
    // when some field is left unset there: either optional fields (set later via
    // `with_*`) exist, or the buffa runtime's hidden `__buffa_unknown_fields`
    // needs filling. When the constructor already sets every field (a prost
    // request with only required params), the spread trips `clippy::needless_update`.
    let has_optional_fields = !optional_body.is_empty() || !optional_query.is_empty();
    let needs_default_spread =
        has_optional_fields || matches!(method.config.runtime, Runtime::Buffa);

    // Generate constructor
    let constructor = generate_constructor(
        &method,
        &request_type_ident,
        &client_type_ident,
        &required_params,
        needs_default_spread,
    );

    // Generate with_* methods: body fields first (handles oneof variants), then query params
    let with_methods_body = generate_with_methods(&method, &optional_body)?;
    let with_methods_query = optional_query
        .iter()
        .map(|param| generate_simple_with_method(&method, param));
    let with_methods: Vec<_> = with_methods_body
        .into_iter()
        .chain(with_methods_query)
        .collect();

    // Generate an operation-specific doc string before `method` is potentially moved.
    let resource_name = method
        .plan
        .handler_function_name
        .split_once('_')
        .map(|x| x.1)
        .unwrap_or(&method.plan.handler_function_name)
        .replace('_', " ");
    let builder_doc = match method.plan.request_type {
        RequestType::List => format!(" Builder for listing {resource_name}"),
        RequestType::Create => format!(" Builder for creating a {resource_name}"),
        RequestType::Get => format!(" Builder for getting a {resource_name}"),
        RequestType::Update => format!(" Builder for updating a {resource_name}"),
        RequestType::Delete => format!(" Builder for deleting a {resource_name}"),
        RequestType::Custom(_) => format!(" Builder for {resource_name}"),
    };

    let streams = streams_messages(&method, protocol);
    let into_stream_impl = if streams {
        Some(generate_message_stream_impl(&method, &method_name))
    } else if matches!(method.plan.request_type, RequestType::List) {
        Some(generate_into_stream_impl(method, &method_name)?)
    } else {
        None
    };

    // Generate IntoFuture implementation
    let into_future_impl = if streams {
        generate_collecting_into_future_impl(&builder_ident, &result_type, &method_name)
    } else {
        generate_into_future_impl(&builder_ident, &result_type, &method_name)
    };

    Ok(quote! {
        #[doc = #builder_doc]
        pub struct #builder_ident {
            client: #client_type_ident,
            request: #request_type_ident,
        }

        impl #builder_ident {
            #constructor

            #(#with_methods)*

            #into_stream_impl
        }

        #into_future_impl
    })
}

/// Generate the constructor for the builder
fn generate_constructor(
    method: &MethodHandler<'_>,
    request_type_ident: &proc_macro2::Ident,
    client_type_ident: &proc_macro2::Ident,
    required_params: &[&RequestParam],
    needs_default_spread: bool,
) -> TokenStream {
    let param_list = required_params.iter().map(|param| {
        let arg = crate::utils::arg_ident(param.name());
        let param_type = method.field_type(param.field_type(), RenderContext::Constructor);
        quote! { #arg: #param_type }
    });

    let field_assignments = required_params.iter().map(|param| {
        let field_ident = param.field_ident();
        let arg = crate::utils::arg_ident(param.name());
        let assignment =
            method.field_assignment(param.field_type(), &arg, &RenderContext::Constructor);
        // When the assignment is just the field ident (no `.into()`/cast), use field shorthand
        // (`field`) instead of `field: field`, which trips `redundant_field_names`.
        if field_ident == assignment.to_string() {
            quote! { #field_ident }
        } else {
            quote! { #field_ident: #assignment }
        }
    });

    let obtain_doc = format!(" Obtain via the corresponding method on `{client_type_ident}`.");
    let default_spread = if needs_default_spread {
        quote! { ..Default::default() }
    } else {
        quote! {}
    };
    quote! {
        #[doc = " Create a new builder instance."]
        #[doc = #obtain_doc]
        pub(crate) fn new(client: #client_type_ident, #(#param_list),*) -> Self {
            let request = #request_type_ident {
                #(#field_assignments,)*
                #default_spread
            };
            Self { client, request }
        }
    }
}

/// Generate with_* methods for optional fields
fn generate_with_methods(
    method: &MethodHandler<'_>,
    optional_fields: &[&BodyField],
) -> crate::error::Result<Vec<TokenStream>> {
    let mut methods = Vec::new();

    // First, generate individual methods for oneof variants
    for field in optional_fields {
        if matches!(field.field_type.base_type, BaseType::OneOf(_))
            && field.oneof_variants.is_some()
        {
            methods.extend(generate_oneof_variant_methods(method, field)?);
        }
    }

    // Then generate regular methods for non-oneof fields
    let regular_methods: Vec<TokenStream> = optional_fields
        .iter()
        .filter(|field| !matches!(field.field_type.base_type, BaseType::OneOf(_)))
        .map(|field| builder_with_impl(method, field))
        .collect();

    methods.extend(regular_methods);
    Ok(methods)
}

fn builder_with_impl(method: &MethodHandler<'_>, field: &BodyField) -> TokenStream {
    let field_ident = crate::utils::field_ident(&field.name);
    let arg = crate::utils::arg_ident(&field.name);
    let method_name = crate::utils::setter_ident(&field.name);
    let field_name = &field.name;

    let doc_attr = field_doc_attr(field.documentation.as_deref(), field_name);

    // A field without presence: `None` leaves it at its default.
    if field.defaulted {
        let field_type = method.field_type(&field.field_type, RenderContext::BuilderMethod);
        let assignment =
            method.field_assignment(&field.field_type, &arg, &RenderContext::Constructor);
        return quote! {
            #doc_attr
            pub fn #method_name(mut self, #arg: impl Into<Option<#field_type>>) -> Self {
                if let Some(#arg) = #arg.into() {
                    self.request.#field_ident = #assignment;
                }
                self
            }
        };
    }

    if let BaseType::Map(_, value) = &field.field_type.base_type {
        let value_type = method.field_type(value, RenderContext::BuilderMethod);
        quote! {
            #doc_attr
            pub fn #method_name<I, K, V>(mut self, #arg: I) -> Self
            where
                I: IntoIterator<Item = (K, V)>,
                K: Into<String>,
                V: Into<#value_type>,
            {
                self.request.#field_ident = #arg
                    .into_iter()
                    .map(|(k, v)| (k.into(), v.into()))
                    .collect();
                self
            }
        }
    } else if matches!(field.field_type.base_type, BaseType::Enum(_)) {
        let enum_ident = method.field_type(&field.field_type, RenderContext::BuilderMethod);
        let assignment =
            method.field_assignment(&field.field_type, &arg, &RenderContext::BuilderMethod);
        // A repeated enum takes the values and stores each in the runtime's representation.
        if field.repeated {
            return quote! {
                #doc_attr
                pub fn #method_name<I>(mut self, #arg: I) -> Self
                where
                    I: IntoIterator<Item = #enum_ident>,
                {
                    self.request.#field_ident = #arg
                        .into_iter()
                        .map(|#arg| #assignment)
                        .collect();
                    self
                }
            };
        }
        option_setter(
            &doc_attr,
            &method_name,
            &field_ident,
            &arg,
            &enum_ident,
            &assignment,
        )
    } else {
        let field_type = method.field_type(&field.field_type, RenderContext::BuilderMethod);
        if field.repeated {
            let assignment = quote! { #arg.into_iter().collect() };
            quote! {
                #doc_attr
                pub fn #method_name<I>(mut self, #arg: I) -> Self
                where
                    I: IntoIterator<Item = #field_type>,
                {
                    self.request.#field_ident = #assignment;
                    self
                }
            }
        } else {
            // Catch-all for non-enum, non-repeated fields: singular messages/oneofs
            // (stored as buffa `MessageField<T>` / prost `Option<Box<T>>`) and optional
            // scalars (`Option<T>`). The arg is `impl Into<Option<T>>`.
            //
            // Only buffa's `MessageField` needs the explicit `From<Option<T>>` step
            // (with the intermediate annotated to disambiguate the chained `.into()`);
            // optional scalars and the prost message representation are reached by a
            // plain `Option::into`.
            let is_singular_message = matches!(
                field.field_type.base_type,
                BaseType::Message(_) | BaseType::OneOf(_)
            );
            let assignment =
                if is_singular_message && matches!(method.config.runtime, Runtime::Buffa) {
                    quote! {
                        {
                            let #arg: ::core::option::Option<_> = #arg.into();
                            buffa::MessageField::from(#arg)
                        }
                    }
                } else {
                    quote! { #arg.into() }
                };
            option_setter(
                &doc_attr,
                &method_name,
                &field_ident,
                &arg,
                &field_type,
                &assignment,
            )
        }
    }
}

/// `pub fn <method_name>(mut self, <field>: impl Into<Option<<field_type>>>) -> Self`, setting the
/// request field to `assignment`.
fn option_setter(
    doc_attr: &TokenStream,
    method_name: &proc_macro2::Ident,
    field_ident: &proc_macro2::Ident,
    arg: &proc_macro2::Ident,
    field_type: &syn::Type,
    assignment: &TokenStream,
) -> TokenStream {
    quote! {
        #doc_attr
        pub fn #method_name(mut self, #arg: impl Into<Option<#field_type>>) -> Self {
            self.request.#field_ident = #assignment;
            self
        }
    }
}

/// Generate individual methods for each variant of a oneof field
fn generate_oneof_variant_methods(
    method: &MethodHandler<'_>,
    field: &BodyField,
) -> crate::error::Result<Vec<TokenStream>> {
    // No variants → no methods to emit. Keeps the invariant self-contained rather than relying
    // on the caller having checked `is_some()`.
    let Some(variants) = field.oneof_variants.as_ref() else {
        return Ok(Vec::new());
    };
    let oneof_field_ident = crate::utils::field_ident(&field.name);

    let enum_type_tokens = method.field_type(&field.field_type, RenderContext::BuilderMethod);

    variants
        .iter()
        .map(|variant| {
            let method_name = crate::utils::setter_ident(&variant.field_name);
            let param_ident = crate::utils::field_ident(&variant.field_name.replace('_', ""));
            let variant_name = format_ident!("{}", variant.variant_name);

            // Derive the Rust parameter type from the UnifiedType abstraction. Hard-fail with
            // context when the derived type string is unparsable rather than silently
            // substituting `String`, which would generate a wrong-typed builder method.
            let rust_type_str =
                unified_to_rust(&variant.field_type, RenderContext::Parameter, method.config.runtime);
            let param_type: syn::Type = syn::parse_str(&rust_type_str).map_err(|source| {
                crate::error::Error::InvalidRustPath {
                    path: rust_type_str.clone(),
                    message: format!(
                        "oneof variant `{}` of field `{}`",
                        variant.field_name, field.name
                    ),
                    source,
                }
            })?;

            let doc_attr = field_doc_attr(variant.documentation.as_deref(), &variant.field_name);

            // buffa boxes every message variant; prost stores it inline (as the model
            // constructors' `write_variant` does).
            let payload = match (&variant.field_type.base_type, method.config.runtime) {
                (BaseType::Message(_), Runtime::Buffa) => {
                    quote! { ::std::boxed::Box::new(#param_ident) }
                }
                _ => quote! { #param_ident },
            };

            Ok(quote! {
                #doc_attr
                pub fn #method_name(mut self, #param_ident: #param_type) -> Self {
                    self.request.#oneof_field_ident = Some(#enum_type_tokens::#variant_name(#payload));
                    self
                }
            })
        })
        .collect()
}

/// Generate IntoFuture implementation
fn generate_into_future_impl(
    builder_ident: &proc_macro2::Ident,
    result_type: &TokenStream,
    method_name: &proc_macro2::Ident,
) -> TokenStream {
    quote! {
        impl IntoFuture for #builder_ident {
            type Output = Result<#result_type>;
            type IntoFuture = BoxFut<'static, Self::Output>;

            fn into_future(self) -> Self::IntoFuture {
                let client = self.client;
                let request = self.request;
                Box::pin(async move { client.#method_name(&request).await })
            }
        }
    }
}

/// `IntoFuture` for a method whose client call returns a `Stream` of messages: awaiting the
/// builder reads the stream to its end.
fn generate_collecting_into_future_impl(
    builder_ident: &proc_macro2::Ident,
    result_type: &TokenStream,
    method_name: &proc_macro2::Ident,
) -> TokenStream {
    quote! {
        impl IntoFuture for #builder_ident {
            type Output = Result<#result_type>;
            type IntoFuture = BoxFut<'static, Self::Output>;

            fn into_future(self) -> Self::IntoFuture {
                let client = self.client;
                let request = self.request;
                Box::pin(async move { client.#method_name(&request).await?.try_collect().await })
            }
        }
    }
}

/// `into_stream` for a method whose client call returns a `Stream` of messages: the messages
/// as the server sends them. The call is made when the stream is first polled.
fn generate_message_stream_impl(
    method: &MethodHandler<'_>,
    method_name: &proc_macro2::Ident,
) -> TokenStream {
    let output_type = method.output_type();
    quote! {
        #[doc = " The messages as the server sends them, instead of all of them at the end."]
        pub fn into_stream(self) -> BoxStr<'static, Result<#output_type>> {
            let client = self.client;
            let request = self.request;
            ::futures::stream::once(async move { client.#method_name(&request).await })
                .try_flatten()
                .boxed()
        }
    }
}

/// Generate a simple `with_*` setter for a single optional query parameter.
fn generate_simple_with_method(method: &MethodHandler<'_>, param: &RequestParam) -> TokenStream {
    let field_ident = param.field_ident();
    let arg = crate::utils::arg_ident(param.name());
    let method_name = crate::utils::setter_ident(param.name());
    let field_name = param.name();

    let doc_attr = field_doc_attr(param.documentation(), field_name);

    let field_type = method.field_type(param.field_type(), RenderContext::BuilderMethod);

    // Enum fields must be cast to i32 at the FFI boundary
    let assignment = if matches!(param.field_type().base_type, BaseType::Enum(_)) {
        method.field_assignment(param.field_type(), &arg, &RenderContext::BuilderMethod)
    } else {
        quote! { #arg.into() }
    };
    option_setter(
        &doc_attr,
        &method_name,
        &field_ident,
        &arg,
        &field_type,
        &assignment,
    )
}

fn generate_into_stream_impl(
    method: MethodHandler<'_>,
    client_method_name: &proc_macro2::Ident,
) -> crate::error::Result<TokenStream> {
    let items_field = method.list_output_field().ok_or_else(|| {
        crate::Error::Build(format!(
            "List method `{}` has no non-page_token output field; cannot generate into_stream",
            method.plan.handler_function_name
        ))
    })?;
    let item_field_ident = crate::utils::field_ident(&items_field.name);
    let output_type_ident = items_field.unified_type.type_ident();

    // The browser stream is `!Send`, so on wasm32 box it with `boxed_local()`
    // (→ `LocalBoxStream`, the `BoxStr` alias resolves to). Natively, `boxed()`.
    let boxer = if method.config.builds_for_wasm() {
        quote! {
            #[cfg(not(target_arch = "wasm32"))]
            let stream = stream.boxed();
            #[cfg(target_arch = "wasm32")]
            let stream = stream.boxed_local();
            stream
        }
    } else {
        quote! { stream.boxed() }
    };

    // The paging fields are either proto3 `optional` (`Option<T>`) or plain (`T`, AIP-158), where
    // zero / the empty string means unset. The loop works on `Option`s (`remaining`, the cursor),
    // so wrap the plain fields on the way in and unwrap them on the way out.
    let PagingFields {
        max_results_optional,
        page_token_optional,
        next_page_token_optional,
    } = paging_fields(&method);
    let initial_remaining = if max_results_optional {
        quote! { self.request.max_results }
    } else {
        quote! { Some(self.request.max_results).filter(|r| *r > 0) }
    };
    let set_page_token = if page_token_optional {
        quote! { builder.request.page_token = page_token; }
    } else {
        quote! { builder.request.page_token = page_token.unwrap_or_default(); }
    };
    let set_max_results = if max_results_optional {
        quote! {
            if remaining.is_some() {
                builder.request.max_results = remaining;
            }
        }
    } else {
        quote! {
            if let Some(rem) = remaining {
                builder.request.max_results = rem;
            }
        }
    };
    let next_page_token = if next_page_token_optional {
        quote! { res.next_page_token.clone() }
    } else {
        quote! { Some(res.next_page_token.clone()).filter(|t| !t.is_empty()) }
    };

    Ok(quote! {
        /// Convert paginated request into stream of results
        pub fn into_stream(self) -> BoxStr<'static, Result<#output_type_ident>> {
            let remaining = #initial_remaining;
            let stream = stream_paginated((self, remaining), move |(mut builder, mut remaining), page_token| async move {
                #set_page_token
                // Request only the items still wanted, and keep no more than that.
                #set_max_results
                let mut res = builder.client.#client_method_name(&builder.request).await?;
                if let Some(ref mut rem) = remaining {
                    res.#item_field_ident.truncate((*rem).max(0) as usize);
                    *rem -= res.#item_field_ident.len() as i32;
                }
                let next_page_token = if remaining.is_some_and(|r| r <= 0) {
                    None
                } else {
                    #next_page_token
                };
                Ok((res, (builder, remaining), next_page_token))
            })
            .map_ok(|resp| futures::stream::iter(resp.#item_field_ident.into_iter().map(Ok)))
            .try_flatten();
            #boxer
        }
    })
}

/// Whether each paging field of a List method is proto3 `optional` (`Option<T>`) or plain (`T`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PagingFields {
    /// The request's `max_results`.
    max_results_optional: bool,
    /// The request's `page_token`.
    page_token_optional: bool,
    /// The response's `next_page_token`.
    next_page_token_optional: bool,
}

/// Read the presence of the paging fields off the List method's request and response messages.
/// A field the message doesn't declare counts as `optional`, the shape `into_stream` assumed
/// before plain fields were handled.
fn paging_fields(method: &MethodHandler<'_>) -> PagingFields {
    fn is_optional(message: Option<&crate::parsing::MessageInfo>, name: &str) -> bool {
        message
            .and_then(|m| m.fields.iter().find(|f| f.name == name))
            .is_none_or(|f| f.unified_type.is_optional)
    }
    let input = method.input_message();
    let output = method.output_message();
    PagingFields {
        max_results_optional: is_optional(input, "max_results"),
        page_token_optional: is_optional(input, "page_token"),
        next_page_token_optional: is_optional(output, "next_page_token"),
    }
}

#[cfg(test)]
mod tests {
    use crate::parsing::MessageField;
    use crate::parsing::types::{BaseType, UnifiedType};

    // Note: Tests for enum conversion and field analysis are now integrated into the MethodHandler
    // and would be better tested as part of handler integration tests

    #[test]
    fn test_field_analysis_simulation() {
        // Create a temporary method handler to use the centralized method
        // Note: In practice, this test would be refactored to test the handler methods directly
        let fields = vec![
            MessageField {
                name: "name".to_string(),
                json_name: None,
                response_header: None,
                request_header: None,
                emit_unpopulated: false,
                raw_body: false,
                unified_type: UnifiedType {
                    base_type: BaseType::String,
                    is_optional: false,
                    is_repeated: false,
                },
                documentation: None,
                oneof_variants: None,
                field_behavior: vec![],
                is_sensitive: false,
                resource_reference: None,
            },
            MessageField {
                name: "comment".to_string(),
                json_name: None,
                response_header: None,
                request_header: None,
                emit_unpopulated: false,
                raw_body: false,
                unified_type: UnifiedType {
                    base_type: BaseType::String,
                    is_optional: true,
                    is_repeated: false,
                },
                documentation: None,
                oneof_variants: None,
                field_behavior: vec![],
                is_sensitive: false,
                resource_reference: None,
            },
            MessageField {
                name: "properties".to_string(),
                json_name: None,
                response_header: None,
                request_header: None,
                emit_unpopulated: false,
                raw_body: false,
                unified_type: UnifiedType {
                    base_type: BaseType::Map(
                        Box::new(UnifiedType {
                            base_type: BaseType::String,
                            is_optional: false,
                            is_repeated: false,
                        }),
                        Box::new(UnifiedType {
                            base_type: BaseType::String,
                            is_optional: false,
                            is_repeated: false,
                        }),
                    ),
                    is_optional: true,
                    is_repeated: false,
                },
                documentation: None,
                oneof_variants: None,
                field_behavior: vec![],
                is_sensitive: false,
                resource_reference: None,
            },
        ];

        let mut required = Vec::new();
        let mut optional = Vec::new();

        for field in &fields {
            if field.unified_type.is_optional
                || field.unified_type.is_repeated
                || matches!(
                    field.unified_type.base_type,
                    BaseType::Map(_, _) | BaseType::Message(_) | BaseType::OneOf(_)
                )
            {
                optional.push(field);
            } else {
                required.push(field);
            }
        }

        let (required, optional) = (required, optional);

        assert_eq!(required.len(), 1);
        assert_eq!(required[0].name, "name");

        assert_eq!(optional.len(), 2);
        assert_eq!(optional[0].name, "comment");
        assert_eq!(optional[1].name, "properties");
    }
}
