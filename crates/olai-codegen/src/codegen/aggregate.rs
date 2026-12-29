//! Generation of the Rust *aggregate root client* (e.g. `ExampleClient`).
//!
//! The aggregate client is the generated root the language bindings call into.
//! Generated Python/Node aggregate bindings invoke `self.client.<method>(...)` where `self.client`
//! is this aggregate; the method surface emitted here is built to EXACTLY MATCH those call sites
//! (see [`super::python::bindings::collection_client_struct`] and
//! [`super::python::bindings::generate_resource_accessor_method`], which this file mirrors).
//!
//! Structure:
//! - stores only a `CloudClient` + base `Url`; per-service low-level clients are built **on demand**
//!   (they hold just those two cheaply-cloneable values), so nothing is allocated per service in
//!   `new(client, base_url)`;
//! - for each service, collection-style builder constructors (and, for resource-scoped services, a
//!   resource accessor returning the generated scoped client — see [`super::resource_client`]);
//!   resource-less ("flat") services contribute *every* method as a flat builder constructor.

use itertools::Itertools;
use proc_macro2::TokenStream;
use quote::{format_ident, quote};

use super::config::{ClientProtocol, CodeGenConfig, ConnectProtocol};
use super::{BindingMode, MethodHandler, ServiceHandler, doc_tokens, format_tokens};
use crate::analysis::{GenerationPlan, RequestParam};
use crate::parsing::CodeGenMetadata;
use crate::parsing::types::RenderContext;

/// Generate the top-level `client.rs` aggregate root client.
///
/// Returns `None` when `config.bindings` is `None` (no aggregate name configured), in which case
/// no `client.rs` should be written.
pub(crate) fn generate(
    plan: &GenerationPlan,
    metadata: &CodeGenMetadata,
    config: &CodeGenConfig,
) -> crate::error::Result<Option<String>> {
    let Some(bindings) = config.bindings.as_ref() else {
        return Ok(None);
    };

    // The aggregate stores a `CloudClient` + base `Url` and builds the per-service low-level
    // clients on demand: the REST ones, or the Connect ones over a `CloudTransport` (see
    // [`CodeGenConfig::aggregate_protocol`]).
    let connect = config.aggregate_protocol() == ClientProtocol::Connect;

    let aggregate_ident = format_ident!("{}", bindings.aggregate_client_name);

    let mut services = ServiceHandler::for_plan(plan, metadata, config);
    services.sort_by(|a, b| a.plan.service_name.cmp(&b.plan.service_name));

    // Per service: the low-level passthrough accessor `<base>_client(&self) -> <LowLevelClient>` and
    // the methods (collection constructors, flat constructors, resource accessors). With
    // per-resource features, each service's accessors move into their own `impl` block behind the
    // service's feature gate; the main block then keeps only the constructors.
    let (passthrough_accessors, methods, gated_blocks) = if config.rest_client.resource_features {
        let blocks = services
            .iter()
            .map(|s| {
                let cfg = s.client_feature_cfg();
                let accessor = passthrough_accessor(s);
                let methods = service_methods(s);
                quote! {
                    #cfg
                    impl #aggregate_ident {
                        #accessor
                        #(#methods)*
                    }
                }
            })
            .collect_vec();
        (Vec::new(), Vec::new(), blocks)
    } else {
        let passthrough_accessors = services.iter().map(passthrough_accessor).collect_vec();
        let methods = services.iter().flat_map(service_methods).collect_vec();
        (passthrough_accessors, methods, Vec::new())
    };

    let (transport_import, transport_ident) = super::client::transport_tokens(config);
    let convenience_ctors = convenience_ctors(config, &transport_ident);
    let connect_config = connect.then(|| connect_config_method(config));
    let service_clients = services
        .iter()
        .filter(|s| s.has_service_client())
        .map(|s| service_client(s, &aggregate_ident))
        .collect_vec();

    let imports = generate_imports(&services, &transport_import);

    let tokens = quote! {
        // The per-service (`crate::codegen::<svc>::*`) and model globs below are
        // convenience-wide; the aggregate root only references a subset directly,
        // so a model whose types it never names (common under buffa) would trip
        // `unused_imports` under `-D warnings`.
        #![allow(unused_imports)]
        #imports

        #[derive(Clone)]
        pub struct #aggregate_ident {
            // `pub(crate)` so the client crate can add hand-written requests.
            pub(crate) client: #transport_ident,
            pub(crate) base_url: Url,
        }

        impl #aggregate_ident {
            /// Create a new aggregate client from a cloud client and base URL.
            ///
            /// Per-service clients are constructed on demand (they only hold a cheaply-cloneable
            /// `CloudClient` + `Url`), so nothing is allocated per service here.
            pub fn new(client: #transport_ident, mut base_url: Url) -> Self {
                if !base_url.path().ends_with('/') {
                    base_url.set_path(&format!("{}/", base_url.path()));
                }
                Self { client, base_url }
            }

            #convenience_ctors

            #connect_config

            #(#passthrough_accessors)*

            #(#methods)*
        }

        #(#gated_blocks)*

        #(#service_clients)*
    };

    Ok(Some(format_tokens(tokens)?))
}

/// The transport-specific convenience constructors of the aggregate client.
fn convenience_ctors(config: &CodeGenConfig, transport_ident: &syn::Ident) -> TokenStream {
    // Convenience constructors are transport-specific:
    // - `CloudClient` (native): unauthenticated + bearer-token variants.
    // - `WasmClient` (browser): the browser attaches the session, so only a
    //   parameterless `new_in_browser(base_url)`.
    // In dual-transport mode each ctor carries its own target-arch `cfg` (the
    // gate must sit on every fn, not the group); in single (default cloud) mode
    // the cloud ctors are emitted ungated.
    let dual = config.dual_transport();
    let native_cfg = if dual {
        quote! { #[cfg(not(target_arch = "wasm32"))] }
    } else {
        quote! {}
    };
    // `new_unauthenticated`/`new_with_token` for the transports that support them; a custom
    // transport gets only `new(transport, base_url)`.
    let token_ctors = if dual || config.uses_default_transport() {
        Some((
            quote! { #transport_ident::new_unauthenticated() },
            quote! { #transport_ident::new_with_token(token) },
        ))
    } else if config.uses_reqwest_transport() {
        Some((
            quote! { #transport_ident::default() },
            quote! { #transport_ident::default().with_token(token.to_string()) },
        ))
    } else {
        None
    };
    // `CloudClient` takes its `User-Agent` when it is made, from `ClientOptions`.
    let cloud_user_agent = (config.rest_client.user_agent.as_ref())
        .filter(|_| config.uses_cloud_client())
        .map(|product| format!("{product}/"));
    // The Connect aggregate needs the settings of `client_options()` too (HTTP/2 for gRPC).
    let through_options = config.uses_cloud_client()
        && (cloud_user_agent.is_some() || config.aggregate_protocol() == ClientProtocol::Connect);
    let token_ctors = match (through_options, token_ctors) {
        (true, Some(_)) => Some((
            quote! {
                #transport_ident::new_unauthenticated_with_options(
                    &Self::client_options(),
                    ::olai_http::RetryConfig::default(),
                    None,
                )
                .expect("the HTTP client of the default options")
            },
            quote! {
                #transport_ident::new_with_bearer(
                    ::olai_http::bearer::BearerAuth::static_token(token.to_string()),
                    &Self::client_options(),
                    ::olai_http::RetryConfig::default(),
                    None,
                )
                .expect("the HTTP client of the default options")
            },
        )),
        (_, token_ctors) => token_ctors,
    };
    let token_ctors = token_ctors.map(|(unauthenticated, with_token)| {
        quote! {
            #native_cfg
            /// Create a new aggregate client with no authentication.
            pub fn new_unauthenticated(base_url: Url) -> Self {
                Self::new(#unauthenticated, base_url)
            }

            #native_cfg
            /// Create a new aggregate client authenticating with a bearer token.
            // `token` stays `impl ToString` to match `CloudClient::new_with_token`'s own signature.
            pub fn new_with_token(base_url: Url, token: impl ToString) -> Self {
                Self::new(#with_token, base_url)
            }
        }
    });
    // `CloudClient` also takes olai-http's signers and bearer providers.
    let cloud_ctors = config.uses_cloud_client().then(|| {
        let user_agent = cloud_user_agent.as_ref().map(|prefix| {
            quote! {
                .with_config(
                    ::olai_http::ClientConfigKey::UserAgent,
                    concat!(#prefix, env!("CARGO_PKG_VERSION")),
                )
            }
        });
        // gRPC runs on HTTP/2 only; without TLS there is no ALPN to pick it.
        let http2_only = (config.aggregate_protocol() == ClientProtocol::Connect
            && config.connect_client.protocol == ConnectProtocol::Grpc)
            .then(|| quote! { .with_http2_only() });
        let user_agent_doc = cloud_user_agent.as_ref().map(|prefix| {
            let doc = format!(" The `User-Agent` is `{prefix}<client crate version>`.");
            quote! { #[doc = #doc] }
        });
        quote! {
            #native_cfg
            /// The HTTP settings of the constructors that make the `CloudClient`: plain
            /// `http` URLs are allowed, and no timeout ends a request.
            #user_agent_doc
            pub fn client_options() -> ::olai_http::ClientOptions {
                ::olai_http::ClientOptions::new()
                    .with_allow_http(true)
                    .with_timeout_disabled()
                    #http2_only
                    #user_agent
            }

            #native_cfg
            /// Create a new aggregate client whose bearer token comes from `provider`, such as
            /// one of [`olai_http::bearer::BearerAuth`], which keeps and refreshes its tokens.
            pub fn new_with_bearer(
                base_url: Url,
                provider: ::olai_http::bearer::BearerCredentialProvider,
            ) -> ::olai_http::Result<Self> {
                let client = #transport_ident::new_with_bearer(
                    provider,
                    &Self::client_options(),
                    ::olai_http::RetryConfig::default(),
                    None,
                )?;
                Ok(Self::new(client, base_url))
            }

            #native_cfg
            /// Create a new aggregate client that signs its requests with `signer`, for
            /// authentication that a bearer provider does not cover.
            pub fn new_with_signer(
                base_url: Url,
                signer: ::std::sync::Arc<dyn ::olai_http::RequestSigner>,
            ) -> ::olai_http::Result<Self> {
                let client = #transport_ident::new_with_request_signer(
                    signer,
                    &Self::client_options(),
                    ::olai_http::RetryConfig::default(),
                    None,
                )?;
                Ok(Self::new(client, base_url))
            }
        }
    });
    let wasm_ctor = dual.then(|| {
        quote! {
            #[cfg(target_arch = "wasm32")]
            /// Create a new aggregate client. The browser supplies the session
            /// (cookies / forwarded auth) on each request.
            pub fn new_in_browser(base_url: Url) -> Self {
                Self::new(#transport_ident::new(), base_url)
            }
        }
    });
    let user_agent = config.uses_reqwest_transport().then(|| {
        quote! {
            /// The same client, sending `user_agent` as the `User-Agent` of every request.
            pub fn with_user_agent(mut self, user_agent: impl Into<String>) -> Self {
                self.client = self.client.with_user_agent(user_agent);
                self
            }
        }
    });
    quote! {
        #token_ctors
        #cloud_ctors
        #wasm_ctor
        #user_agent
    }
}

/// The low-level passthrough accessor `<base>_client(&self) -> <LowLevelClient>`.
///
/// It builds a fresh per-service low-level client (cheap: `CloudClient`/`Url` are O(1) to clone) so
/// callers (e.g. a hybrid proxy server, or hand-written ergonomic wrappers) can drive requests
/// directly.
fn passthrough_accessor(service: &ServiceHandler<'_>) -> TokenStream {
    let accessor = format_ident!("{}_client", service.plan.base_path);
    let client_ty = low_level_client_path(service);
    let ctor = low_level_client_ctor(service);
    let doc = format!(
        "Low-level `{}` client exposing request/response passthrough methods.",
        service.plan.base_path
    );
    quote! {
        #[doc = #doc]
        pub fn #accessor(&self) -> #client_ty {
            #ctor
        }
    }
}

/// The fully-qualified path to a service's generated low-level per-service client of the
/// aggregate's protocol, e.g. `crate::codegen::catalogs::CatalogServiceClient`.
fn low_level_client_path(service: &ServiceHandler<'_>) -> TokenStream {
    let module = format_ident!("{}", service.plan.base_path);
    let client = service.low_level_client_type(service.config.aggregate_protocol());
    quote! { crate::codegen::#module::#client }
}

/// An expression constructing a fresh low-level per-service client from the aggregate's stored
/// `CloudClient` + `base_url` (both cheaply cloneable), e.g.
/// `crate::codegen::catalogs::CatalogServiceClient::new(self.client.clone(), self.base_url.clone())`,
/// or the Connect client over a `CloudTransport` of that `CloudClient`.
fn low_level_client_ctor(service: &ServiceHandler<'_>) -> TokenStream {
    let path = low_level_client_path(service);
    match service.config.aggregate_protocol() {
        ClientProtocol::Rest => {
            quote! { #path::new(self.client.clone(), self.base_url.clone()) }
        }
        ClientProtocol::Connect => quote! {
            #path::from_transport(
                ::olai_http::connectrpc::CloudTransport::new(self.client.clone()),
                self.connect_config(),
            )
        },
    }
}

/// `connect_config()` of a Connect aggregate: the base URL and the configured wire protocol.
fn connect_config_method(config: &CodeGenConfig) -> TokenStream {
    let protocol = match config.connect_client.protocol {
        ConnectProtocol::Connect => quote! { Connect },
        ConnectProtocol::Grpc => quote! { Grpc },
        ConnectProtocol::GrpcWeb => quote! { GrpcWeb },
    };
    quote! {
        /// The ConnectRPC settings of the per-service clients: the base URL and the wire
        /// protocol.
        pub fn connect_config(&self) -> ::connectrpc::client::ClientConfig {
            let base_uri = self
                .base_url
                .as_str()
                .trim_end_matches('/')
                .parse()
                .expect("a URL is a URI");
            ::connectrpc::client::ClientConfig::new(base_uri)
                .with_protocol(::connectrpc::Protocol::#protocol)
        }
    }
}

/// Emit `use` statements the aggregate needs: cloud client + url, per-service low-level clients,
/// builder types, models (for enum/message param types), and hand-written scoped clients.
fn generate_imports(
    services: &[ServiceHandler<'_>],
    transport_import: &TokenStream,
) -> TokenStream {
    // Per-service low-level clients and their builders both live under `crate::codegen::<base>`.
    let codegen_imports = services.iter().map(|s| {
        let module = format_ident!("{}", s.plan.base_path);
        let cfg = s.client_feature_cfg();
        quote! {
            #cfg
            use crate::codegen::#module::*;
        }
    });

    // Models, for enum/message parameter types that appear in builder `::new` signatures.
    // Services sharing a models path share its feature too, so deduping keeps the right gate.
    let model_imports = services
        .iter()
        .map(|s| (s.models_path(), s.client_feature_cfg()))
        .unique_by(|(p, _)| quote! { #p }.to_string())
        .map(|(mod_path, cfg)| quote! { #cfg use #mod_path::*; });

    // The generated scoped clients (`CatalogClient`, …) live alongside the low-level clients and
    // builders under `crate::codegen::<base>`, so the `codegen_imports` globs above already bring
    // them into scope — no separate import needed.
    quote! {
        #transport_import
        use url::Url;
        #(#codegen_imports)*
        #(#model_imports)*
    }
}

/// Emit all aggregate methods contributed by a single service.
fn service_methods(service: &ServiceHandler<'_>) -> Vec<TokenStream> {
    // Its methods are on its own client; see `service_client`.
    if service.has_service_client() {
        return Vec::new();
    }
    service_builder_methods(service)
}

/// The builder constructors and the resource accessor of a single service.
fn service_builder_methods(service: &ServiceHandler<'_>) -> Vec<TokenStream> {
    let mode = service.binding_mode();

    // A REST aggregate surfaces only routed methods. Scoped services contribute
    // only collection-style methods (list/create/factory); their instance methods live on the
    // generated scoped client. Resource-less services contribute every method, lowered flat (all
    // params passed, including path params).
    let connect = service.config.aggregate_protocol() == ClientProtocol::Connect;
    service
        .methods()
        .filter(|method| connect || method.plan.has_http_route)
        .filter(|method| mode == BindingMode::Flat || method.is_collection_method())
        .map(|method| builder_constructor_method(service, &method))
        .chain(resource_accessor_method(service))
        .collect()
}

/// Build a doc-comment token stream for an aggregate method: the proto method documentation,
/// followed by a `# Arguments` section listing each required param that has a field comment.
///
/// Falls back to just the method doc (or nothing) when no params carry documentation, so methods
/// with documented protos still get useful rustdoc on the aggregate surface.
fn doc_with_arguments(method: &MethodHandler<'_>) -> TokenStream {
    let mut doc = method
        .plan
        .metadata
        .documentation
        .as_deref()
        .map(|d| d.trim_end().to_string())
        .unwrap_or_default();

    let arg_lines: Vec<String> = method
        .required_parameters()
        .filter_map(|p| {
            p.documentation()
                .map(|d| format!("* `{}` - {}", p.name(), d.trim()))
        })
        .collect();

    if !arg_lines.is_empty() {
        if !doc.is_empty() {
            doc.push('\n');
        }
        doc.push_str("\n# Arguments\n\n");
        doc.push_str(&arg_lines.join("\n"));
    }

    if doc.is_empty() {
        quote! {}
    } else {
        doc_tokens(Some(&doc))
    }
}

/// Render the constructor parameter list (name: type) and the forwarding arg list for a builder
/// constructor, given the params to forward (in `Builder::new` order).
fn builder_params(
    method: &MethodHandler<'_>,
    params: &[&RequestParam],
) -> (Vec<TokenStream>, Vec<TokenStream>) {
    let param_defs = params
        .iter()
        .map(|p| {
            let ident = crate::utils::arg_ident(p.name());
            // Match the builder's `::new` param types (RenderContext::Constructor) so the forward
            // call type-checks: `impl Into<String>` for required strings, concrete types otherwise.
            let ty = method.field_type(p.field_type(), RenderContext::Constructor);
            quote! { #ident: #ty }
        })
        .collect();
    let args = params
        .iter()
        .map(|p| {
            let ident = crate::utils::arg_ident(p.name());
            quote! { #ident }
        })
        .collect();
    (param_defs, args)
}

/// An aggregate builder-constructor method: forward all required params (in
/// `required_parameters()` order, incl. path params) to the builder's `::new`, which takes exactly
/// those params, constructing the per-service low-level client on demand. The binding method name
/// mirrors what the Python aggregate calls.
fn builder_constructor_method(
    service: &ServiceHandler<'_>,
    method: &MethodHandler<'_>,
) -> TokenStream {
    let doc = doc_with_arguments(method);
    let method_name = method.binding_method_name();
    let params: Vec<&RequestParam> = method.required_parameters().collect();
    let (param_defs, args) = builder_params(method, &params);
    // A service client holds its low-level client, and names the builder by its module: two
    // services may have a builder of the same name, and the glob imports can't tell them apart.
    let (builder_ty, ctor) = if service.has_service_client() {
        let module = format_ident!("{}", service.plan.base_path);
        let builder = method.builder_type();
        (
            quote! { crate::codegen::#module::#builder },
            quote! { self.client.clone() },
        )
    } else {
        let builder = method.builder_type();
        (quote! { #builder }, low_level_client_ctor(service))
    };

    quote! {
        #doc
        pub fn #method_name(&self, #(#param_defs),*) -> #builder_ty {
            #builder_ty::new(#ctor, #(#args),*)
        }
    }
}

/// The client of one resource-less service ([`ServiceHandler::has_service_client`]): the struct
/// with the service's builder constructors, and its accessor on the aggregate root client.
fn service_client(service: &ServiceHandler<'_>, aggregate_ident: &syn::Ident) -> TokenStream {
    let client_ty = service.service_client_type();
    let accessor = service.service_client_accessor();
    let low_level_ty = low_level_client_path(service);
    let ctor = low_level_client_ctor(service);
    let methods = service_builder_methods(service);
    let cfg = service.client_feature_cfg();
    let doc = format!(
        " The requests of the `{}` service.",
        service.plan.service_name
    );
    quote! {
        #cfg
        #[doc = #doc]
        #[derive(Clone)]
        pub struct #client_ty {
            pub(crate) client: #low_level_ty,
        }

        #cfg
        impl #client_ty {
            #(#methods)*
        }

        #cfg
        impl #aggregate_ident {
            #[doc = #doc]
            pub fn #accessor(&self) -> #client_ty {
                #client_ty { client: #ctor }
            }
        }
    }
}

/// Emit the resource accessor for a resource-scoped service:
/// `<singular>(<components>: impl Into<String>…) -> <Singular>Client`.
///
/// Passes the captured name components **directly** to the generated scoped client's `new` — no
/// dot-join / split round-trip. The components come from the shared [`super::AccessorSpec`] (built
/// from `ServicePlan::resource_accessor_params`): the parent chain plus the leaf name. The
/// per-service low-level client is built on demand from the aggregate's `CloudClient` + `base_url`.
fn resource_accessor_method(service: &ServiceHandler<'_>) -> Option<TokenStream> {
    // The accessor returns the generated scoped client, which only exists when resource-client
    // generation is enabled. Without it there is nothing to hand back.
    if !service.config.output.generate_resource_clients {
        return None;
    }
    // The scoped client is skipped for resources with a non-string path parameter (see
    // `supports_scoped_client`); don't emit an accessor to a client that won't exist.
    if !service.supports_scoped_client() {
        return None;
    }
    let spec = service.accessor_spec()?;
    let client_ty = service.scoped_client_type()?;
    let method_name = crate::utils::field_ident(&spec.singular);
    let ctor = low_level_client_ctor(service);

    let param_idents: Vec<_> = spec
        .params
        .iter()
        .map(|p| crate::utils::field_ident(p))
        .collect();
    let param_defs: Vec<_> = param_idents
        .iter()
        .map(|id| quote! { #id: impl Into<String> })
        .collect();
    let args = param_idents.iter().map(|id| quote! { #id });

    let doc = format!(
        " Access the `{}` resource scoped to the given name.",
        spec.singular
    );

    // For nested resources, also offer a `<singular>_from_full_name(full_name)` convenience that
    // delegates to the scoped client's `from_full_name` (which splits the dot-joined name once).
    let from_full_name = if spec.nested {
        let ffn_method = format_ident!("{}_from_full_name", spec.singular);
        let ffn_doc = format!(
            " Access the `{}` resource from its dot-joined full name.",
            spec.singular
        );
        quote! {
            #[doc = #ffn_doc]
            pub fn #ffn_method(&self, full_name: impl Into<String>) -> #client_ty {
                #client_ty::from_full_name(full_name, #ctor)
            }
        }
    } else {
        quote! {}
    };

    Some(quote! {
        #[doc = #doc]
        pub fn #method_name(&self, #(#param_defs),*) -> #client_ty {
            #client_ty::new(#(#args,)* #ctor)
        }

        #from_full_name
    })
}
