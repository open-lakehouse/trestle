//! End-to-end generation-path tests driven by the committed `example.bin`
//! `FileDescriptorSet`.
//!
//! These exercise generators that previously had no integration coverage:
//! - HTTP client method generation (URL building, query params, error handling)
//! - Handler trait generation
//! - Resource-enum + conversion generation (`Resource`/`ObjectLabel`, `TryFrom`,
//!   `RESOURCE_DESCRIPTORS`)
//! - Node TypeScript bindings

use std::path::{Path, PathBuf};

use olai_codegen::parsing::parse_file_descriptor_set;
use olai_codegen::{BindingsConfig, CodeGenConfig, CodeGenMetadata, CodeGenOutput, generate_code};
use protobuf::Message;
use protobuf::descriptor::FileDescriptorSet;
use tempfile::TempDir;

mod support;

fn metadata() -> CodeGenMetadata {
    let bytes = include_bytes!("../proto/example.bin");
    let fds = FileDescriptorSet::parse_from_bytes(bytes).expect("valid descriptor");
    parse_file_descriptor_set(&fds).expect("parse succeeds")
}

fn walk(dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                files.extend(walk(&p));
            } else {
                files.push(p);
            }
        }
    }
    files
}

fn read_all(dir: &Path) -> String {
    walk(dir)
        .iter()
        .filter_map(|p| std::fs::read_to_string(p).ok())
        .collect::<Vec<_>>()
        .join("\n")
}

/// Build a config that drives the Rust server/client/models generators.
fn rust_config(tmp: &Path) -> CodeGenConfig {
    let common = tmp.join("common");
    let models = tmp.join("models");
    let server = tmp.join("server");
    let client = tmp.join("client");
    for d in [&common, &models, &server, &client] {
        std::fs::create_dir_all(d).expect("create dir");
    }
    CodeGenConfig {
        context_type_path: "crate::Context".into(),
        result_type_path: "crate::Result".into(),
        models_path_template: "example_common::models::{service}::v1".into(),
        models_path_crate_template: "crate::models::{service}::v1".into(),
        resource_store_crate_name: "olai_store".into(),
        runtime: olai_codegen::Runtime::Prost,
        transport_type_path: olai_codegen::DEFAULT_TRANSPORT_TYPE_PATH.into(),
        dual_transport: false,
        client_protocols: olai_codegen::ClientProtocols::default(),
        connect_client_path: None,
        connect_client: Default::default(),
        models_layout: Default::default(),
        required_fields: Default::default(),
        idiomatic_field_names: false,
        authz: None,
        rest_client: Default::default(),
        output: CodeGenOutput {
            common: Some(common),
            models: Some(models),
            models_subdir: "_gen".into(),
            server: Some(server),
            client: Some(client),
            python: None,
            node: None,
            node_ts: None,
            wasm: None,
            generate_resource_clients: false,
        },
        generate_resource_enum: true,
        generate_store_integration: true,
        error_type_path: Some("crate::Error".into()),
        generate_object_conversions: false,
        bindings: None,
    }
}

// ── WASM transport seam ──────────────────────────────────────────────────────

/// With a custom (WASM) transport configured, generated clients store and import that transport
/// instead of `CloudClient`, and the aggregate omits the cloud-only constructors — while the
/// output still parses as valid Rust.
#[test]
fn wasm_transport_is_substituted_into_generated_clients() {
    let tmp = TempDir::new().unwrap();
    let mut config = rust_config(tmp.path());
    config.transport_type_path = "olai_http_wasm::WasmClient".into();
    // The aggregate client (which carries the cloud-only ctors) is only emitted when bindings
    // are configured, so set them to exercise the ctor-gating path too.
    config.bindings = Some(BindingsConfig {
        aggregate_client_name: "ExampleClient".into(),
        client_crate_name: "example_client".into(),
        py_error_type: "PyExampleError".into(),
        py_result_type: "PyExampleResult".into(),
        napi_error_ext_trait: "NapiErrorExt".into(),
        ts_error_base_class: "ExampleError".into(),
        ts_error_code_prefix: "EX".into(),
        python: Default::default(),
    });
    generate_code(&metadata(), &config).expect("generation succeeds");

    let client_src = read_all(&tmp.path().join("client"));

    assert!(
        client_src.contains("olai_http_wasm :: WasmClient")
            || client_src.contains("olai_http_wasm::WasmClient"),
        "expected the WASM transport to be imported into generated client code"
    );
    assert!(
        !client_src.contains("use olai_http :: CloudClient")
            && !client_src.contains("use olai_http::CloudClient"),
        "CloudClient must not be imported when a WASM transport is configured"
    );
    // Cloud-only convenience ctors are meaningless for the browser transport.
    assert!(
        !client_src.contains("new_unauthenticated") && !client_src.contains("new_with_token"),
        "cloud-only aggregate ctors must not be emitted for a non-CloudClient transport"
    );

    // Every emitted client file must still parse.
    for path in walk(&tmp.path().join("client"))
        .into_iter()
        .filter(|p| p.extension().is_some_and(|e| e == "rs"))
    {
        let src = std::fs::read_to_string(&path).expect("read generated file");
        syn::parse_file(&src)
            .unwrap_or_else(|e| panic!("generated {} is invalid Rust: {e}", path.display()));
    }
}

/// The default config leaves `CloudClient` exactly as before (guards against the seam leaking
/// the new transport path into default output — the golden tests cover bytes, this covers intent).
#[test]
fn default_transport_still_uses_cloud_client() {
    let tmp = TempDir::new().unwrap();
    let config = rust_config(tmp.path());
    assert_eq!(config.transport_type_path, "olai_http::CloudClient");
    generate_code(&metadata(), &config).expect("generation succeeds");

    let client_src = read_all(&tmp.path().join("client"));
    assert!(
        client_src.contains("CloudClient"),
        "default transport must still emit CloudClient"
    );
    assert!(
        !client_src.contains("WasmClient"),
        "default transport must not mention the WASM transport"
    );
}

// ── WASM bindings (#[wasm_bindgen] + .d.ts) ───────────────────────────────────

/// The `wasm` output emits a `#[wasm_bindgen]` wrapper layer (valid Rust, wired to the WASM
/// transport + serde-wasm-bindgen) and a `client.d.ts` describing the JS surface.
#[test]
fn wasm_bindings_and_dts_are_emitted() {
    let tmp = TempDir::new().unwrap();
    let common = tmp.path().join("common");
    let client = tmp.path().join("client");
    let wasm = tmp.path().join("wasm");
    for d in [&common, &client, &wasm] {
        std::fs::create_dir_all(d).expect("create dir");
    }
    let config = CodeGenConfig {
        context_type_path: "crate::Context".into(),
        result_type_path: "crate::Result".into(),
        models_path_template: "example_common::models::{service}::v1".into(),
        models_path_crate_template: "crate::models::{service}::v1".into(),
        resource_store_crate_name: "olai_store".into(),
        // serde-native models + the browser transport are the intended pairing for wasm output.
        runtime: olai_codegen::Runtime::Buffa,
        transport_type_path: "olai_http_wasm::WasmClient".into(),
        dual_transport: false,
        client_protocols: olai_codegen::ClientProtocols::default(),
        connect_client_path: None,
        connect_client: Default::default(),
        models_layout: Default::default(),
        required_fields: Default::default(),
        idiomatic_field_names: false,
        authz: None,
        rest_client: Default::default(),
        output: CodeGenOutput {
            common: Some(common),
            models: None,
            models_subdir: "_gen".into(),
            server: None,
            client: Some(client),
            python: None,
            node: None,
            node_ts: None,
            wasm: Some(wasm.clone()),
            generate_resource_clients: false,
        },
        generate_resource_enum: false,
        generate_store_integration: false,
        error_type_path: None,
        generate_object_conversions: false,
        bindings: Some(BindingsConfig {
            aggregate_client_name: "ExampleClient".into(),
            client_crate_name: "example_client".into(),
            py_error_type: "PyExampleError".into(),
            py_result_type: "PyExampleResult".into(),
            napi_error_ext_trait: "NapiErrorExt".into(),
            ts_error_base_class: "ExampleError".into(),
            ts_error_code_prefix: "EX".into(),
            python: Default::default(),
        }),
    };
    generate_code(&metadata(), &config).expect("generation succeeds");

    // mod.rs: valid Rust, wasm-bindgen-annotated, wired to the wasm transport + serde bridge.
    // Emitted as `mod.rs` so the client crate mounts it with a plain `mod wasm;`.
    let bindings_rs = std::fs::read_to_string(wasm.join("mod.rs")).expect("wasm mod.rs written");
    syn::parse_file(&bindings_rs).expect("generated wasm mod.rs is valid Rust");
    assert!(
        bindings_rs.contains("wasm_bindgen"),
        "missing #[wasm_bindgen]"
    );
    assert!(
        bindings_rs.contains("olai_http_wasm") && bindings_rs.contains("WasmClient"),
        "wasm bindings must use the WasmClient transport"
    );
    assert!(
        bindings_rs.contains("serde_wasm_bindgen"),
        "wasm bindings must marshal via serde-wasm-bindgen"
    );
    // The aggregate wrapper is constructed from a base URL (browser-session model).
    assert!(
        bindings_rs.contains("WasmExampleClient")
            && bindings_rs.contains("js_class = \"ExampleClient\""),
        "expected the aggregate wasm wrapper exposed to JS as ExampleClient"
    );
    // The constructor takes optional options and wires bearer-token auth / credentials mode onto
    // the transport without forcing cookie mode off when no token is supplied.
    assert!(
        bindings_rs.contains("options: Option<JsValue>")
            && bindings_rs.contains("auth_token")
            && bindings_rs.contains("with_auth")
            && bindings_rs.contains("with_credentials"),
        "wasm bindings constructor must support an optional auth-token / credentials options object"
    );

    // client.d.ts: declares the aggregate class with a string-URL constructor.
    let dts = std::fs::read_to_string(wasm.join("client.d.ts")).expect("client.d.ts written");
    assert!(
        dts.contains("export class ExampleClient"),
        "d.ts must declare the aggregate class"
    );
    assert!(
        dts.contains("constructor(baseUrl: string"),
        "d.ts aggregate must take a base URL"
    );
    // The constructor accepts optional auth/session options (bearer token + credentials mode)
    // while keeping the base-URL-only call working.
    assert!(
        dts.contains("options?:") && dts.contains("authToken?:"),
        "d.ts aggregate constructor must document the optional auth options"
    );
    assert!(
        dts.contains("): Promise<"),
        "d.ts methods must return Promises"
    );
}

/// When WASM output is enabled, the generated client crate is built to compile
/// BOTH natively (`CloudClient`) and for the browser (`WasmClient`), selected by
/// `cfg(target_arch = "wasm32")` — so one crate serves server-side Rust consumers
/// and the frontend. The cloud-only ctors are gated to native; a browser ctor is
/// gated to wasm.
#[test]
fn wasm_output_emits_dual_cfg_gated_transport() {
    let tmp = TempDir::new().unwrap();
    let common = tmp.path().join("common");
    let client = tmp.path().join("client");
    let wasm = tmp.path().join("wasm");
    for d in [&common, &client, &wasm] {
        std::fs::create_dir_all(d).expect("create dir");
    }
    let mut config = rust_config(tmp.path());
    // Enabling wasm output flips the client into dual-transport mode.
    config.output.wasm = Some(wasm);
    config.bindings = Some(BindingsConfig {
        aggregate_client_name: "ExampleClient".into(),
        client_crate_name: "example_client".into(),
        py_error_type: "PyExampleError".into(),
        py_result_type: "PyExampleResult".into(),
        napi_error_ext_trait: "NapiErrorExt".into(),
        ts_error_base_class: "ExampleError".into(),
        ts_error_code_prefix: "EX".into(),
        python: Default::default(),
    });
    generate_code(&metadata(), &config).expect("generation succeeds");

    let client_src = read_all(&tmp.path().join("client"));

    // Both transports present, each gated by target arch.
    assert!(
        client_src.contains("cfg(target_arch = \"wasm32\")")
            || client_src.contains("cfg(target_arch = \"wasm32\")"),
        "dual-transport client must gate on target_arch"
    );
    assert!(
        client_src.contains("CloudClient") && client_src.contains("WasmClient"),
        "dual-transport client must reference both CloudClient and WasmClient"
    );
    // Cloud ctors gated to native; browser ctor gated to wasm.
    assert!(
        client_src.contains("new_with_token") && client_src.contains("new_in_browser"),
        "expected native cloud ctors + the browser ctor"
    );

    // Every emitted client file must still parse as valid Rust.
    for path in walk(&tmp.path().join("client"))
        .into_iter()
        .filter(|p| p.extension().is_some_and(|e| e == "rs"))
    {
        let src = std::fs::read_to_string(&path).expect("read generated file");
        syn::parse_file(&src)
            .unwrap_or_else(|e| panic!("generated {} is invalid Rust: {e}", path.display()));
    }
}

/// `dual_transport = true` (without any `output.wasm`) emits the same cfg-gated
/// `CloudClient`/`WasmClient` `Transport` alias as WASM output does, but WITHOUT
/// the `#[wasm_bindgen]` JS binding layer. This lets a project build one client
/// crate for native + `wasm32` while keeping the crate free of a JS ABI.
#[test]
fn dual_transport_flag_emits_alias_without_wasm_bindings() {
    let tmp = TempDir::new().unwrap();
    let mut config = rust_config(tmp.path());
    // The wasm transport requires the buffa runtime; no `output.wasm` is set.
    config.runtime = olai_codegen::Runtime::Buffa;
    config.dual_transport = true;
    assert!(
        config.output.wasm.is_none(),
        "no JS bindings output configured"
    );
    generate_code(&metadata(), &config).expect("generation succeeds");

    let client_src = read_all(&tmp.path().join("client"));

    // The cfg-gated dual alias is present…
    assert!(
        client_src.contains("cfg(target_arch = \"wasm32\")")
            && client_src.contains("CloudClient")
            && client_src.contains("WasmClient"),
        "dual_transport must emit the cfg-gated CloudClient/WasmClient alias"
    );
    // …but NOT the wasm-bindgen JS layer.
    assert!(
        !client_src.contains("wasm_bindgen"),
        "dual_transport alone must not emit #[wasm_bindgen] bindings"
    );

    // Every emitted client file must still parse as valid Rust.
    for path in walk(&tmp.path().join("client"))
        .into_iter()
        .filter(|p| p.extension().is_some_and(|e| e == "rs"))
    {
        let src = std::fs::read_to_string(&path).expect("read generated file");
        syn::parse_file(&src)
            .unwrap_or_else(|e| panic!("generated {} is invalid Rust: {e}", path.display()));
    }
}

// ── Generated code is syntactically valid Rust ───────────────────────────────

/// Every emitted `.rs` file must parse as a Rust source file.
///
/// The substring assertions elsewhere in this suite can't catch structural defects like
/// duplicate `pub mod` blocks (E0428) or stray tokens — only a real parse can. This is the
/// cheap guard that keeps the generator's core invariant ("the output is valid Rust") honest
/// without standing up a full `cargo check` fixture crate.
#[test]
fn all_generated_rust_files_parse() {
    let tmp = TempDir::new().unwrap();
    let mut config = rust_config(tmp.path());
    config.generate_object_conversions = true;
    generate_code(&metadata(), &config).expect("generation succeeds");

    let rust_files: Vec<PathBuf> = ["common", "models", "server", "client"]
        .iter()
        .flat_map(|d| walk(&tmp.path().join(d)))
        .filter(|p| p.extension().is_some_and(|e| e == "rs"))
        .collect();

    assert!(
        !rust_files.is_empty(),
        "expected generated .rs files, found none"
    );

    for path in &rust_files {
        let src = std::fs::read_to_string(path).expect("read generated file");
        if let Err(err) = syn::parse_file(&src) {
            panic!(
                "generated file {} is not valid Rust: {err}\n---\n{src}",
                path.display()
            );
        }
    }
}

// ── HTTP client method generation ───────────────────────────────────────────

#[test]
fn client_methods_build_urls_query_and_error_handling() {
    let tmp = TempDir::new().unwrap();
    let config = rust_config(tmp.path());
    generate_code(&metadata(), &config).expect("generation succeeds");

    let client = read_all(&tmp.path().join("client"));

    // GET-by-name builds a templated path from the percent-encoded request field.
    assert!(
        client.contains("\"catalogs/{}\", encode_path_value(& request.name, false)"),
        "GET path templating missing:\n{client}"
    );
    assert!(
        client.contains("fn encode_path_value("),
        "path encoding helper missing"
    );
    // Collection POST hits the bare collection URL.
    assert!(
        client.contains("self.base_url.join(\"catalogs\")"),
        "collection URL join missing"
    );
    // List method appends query params.
    assert!(
        client.contains("append_pair(\"max_results\"")
            && client.contains("append_pair(\"page_token\""),
        "list query-param appends missing"
    );
    // Non-success responses are converted to errors, not unwrapped.
    assert!(
        client.contains("if !response.status().is_success()")
            && client.contains("parse_error_response(response)"),
        "client error-handling missing"
    );
    // HTTP verbs are dispatched correctly per RPC.
    assert!(client.contains(".post(url)"), "POST verb missing");
    assert!(client.contains(".patch(url)"), "PATCH verb missing");
    assert!(client.contains(".delete(url)"), "DELETE verb missing");
}

// ── Per-resource client features + client handler impls ──────────────────────

/// A client config that also emits the aggregate and resource-scoped clients, so every gated
/// site (service modules, aggregate accessors, child navigators) is exercised.
fn full_client_config(tmp: &Path) -> CodeGenConfig {
    let mut config = rust_config(tmp);
    config.output.generate_resource_clients = true;
    config.bindings = Some(BindingsConfig {
        aggregate_client_name: "ExampleClient".into(),
        client_crate_name: "example_client".into(),
        py_error_type: "PyExampleError".into(),
        py_result_type: "PyExampleResult".into(),
        napi_error_ext_trait: "NapiErrorExt".into(),
        ts_error_base_class: "ExampleError".into(),
        ts_error_code_prefix: "EX".into(),
        python: Default::default(),
    });
    config
}

fn assert_client_files_parse(client_dir: &Path) {
    for path in walk(client_dir)
        .into_iter()
        .filter(|p| p.extension().is_some_and(|e| e == "rs"))
    {
        let src = std::fs::read_to_string(&path).expect("read generated file");
        syn::parse_file(&src)
            .unwrap_or_else(|e| panic!("generated {} is invalid Rust: {e}", path.display()));
    }
}

#[test]
fn client_resource_features_gate_services_on_model_package() {
    let tmp = TempDir::new().unwrap();
    let mut config = full_client_config(tmp.path());
    config.rest_client.resource_features = true;
    generate_code(&metadata(), &config).expect("generation succeeds");

    let codegen = tmp.path().join("client");
    let root = std::fs::read_to_string(codegen.join("mod.rs")).unwrap();
    // Features are named after the model package, not the service: both catalog-package services
    // share `catalog`.
    for (feature, module) in [
        ("catalog", "catalog"),
        ("catalog", "query"),
        ("schemas", "schema"),
        ("tags", "tag_assignments"),
    ] {
        let gated = format!("#[cfg(feature = \"{feature}\")]\npub mod {module};");
        assert!(root.contains(&gated), "missing `{gated}` in:\n{root}");
    }

    // Each service's aggregate accessors live in their own gated impl block.
    let aggregate = std::fs::read_to_string(codegen.join("client.rs")).unwrap();
    assert!(
        aggregate.contains("#[cfg(feature = \"schemas\")]\nimpl ExampleClient"),
        "aggregate accessors are not gated per service:\n{aggregate}"
    );

    // A parent's child navigators carry the child's gate.
    let catalog_resource = std::fs::read_to_string(codegen.join("catalog/resource.rs")).unwrap();
    assert!(
        catalog_resource.contains("#[cfg(feature = \"schemas\")]"),
        "child navigators are not gated on the child's feature:\n{catalog_resource}"
    );

    assert_client_files_parse(&tmp.path().join("client"));
}

#[test]
fn client_output_is_ungated_by_default() {
    let tmp = TempDir::new().unwrap();
    generate_code(&metadata(), &full_client_config(tmp.path())).expect("generation succeeds");

    let client_src = read_all(&tmp.path().join("client"));
    assert!(
        !client_src.contains("cfg(feature"),
        "default client output must not carry feature gates"
    );
    assert!(
        !walk(&tmp.path().join("client"))
            .iter()
            .any(|p| p.ends_with("handler.rs")),
        "handler impls must be opt-in"
    );
}

#[test]
fn client_handler_impls_forward_to_service_clients() {
    let tmp = TempDir::new().unwrap();
    let mut config = full_client_config(tmp.path());
    config.rest_client.handler_impls = Some(olai_codegen::ClientHandlerImpls {
        crate_path: "example_handlers".into(),
        feature: "handlers".into(),
        skip: vec!["tag_assignments".into()],
    });
    generate_code(&metadata(), &config).expect("generation succeeds");

    let catalogs = tmp.path().join("client/catalog");
    let module = std::fs::read_to_string(catalogs.join("mod.rs")).unwrap();
    assert!(
        module.contains(
            "#[cfg(all(feature = \"handlers\", not(target_arch = \"wasm32\")))]\nmod handler;"
        ),
        "handler module is not mounted behind the feature:\n{module}"
    );

    let handler = std::fs::read_to_string(catalogs.join("handler.rs")).unwrap();
    assert!(
        handler.contains("example_handlers::catalog::CatalogHandler<Cx>")
            && handler.contains("for CatalogServiceClient"),
        "missing handler impl for the service client:\n{handler}"
    );
    assert!(
        handler.contains("CatalogServiceClient::get_catalog(self, &request)")
            && handler.contains("-> example_handlers::Result<"),
        "trait methods must forward to the inherent client method:\n{handler}"
    );

    assert!(
        !tmp.path()
            .join("client/tag_assignments/handler.rs")
            .exists(),
        "skipped services must not get a generated impl"
    );
    assert_client_files_parse(&tmp.path().join("client"));
}

// ── Handler trait generation ─────────────────────────────────────────────────

#[test]
fn handler_trait_has_async_methods_per_rpc() {
    let tmp = TempDir::new().unwrap();
    let config = rust_config(tmp.path());
    generate_code(&metadata(), &config).expect("generation succeeds");

    let server = read_all(&tmp.path().join("server"));

    assert!(
        server.contains("pub trait CatalogHandler"),
        "handler trait missing:\n{server}"
    );
    assert!(
        server.contains("#[async_trait]"),
        "async_trait attr missing"
    );
    // One async fn per RPC, taking the request + context and returning the result type.
    for method in [
        "async fn create_catalog",
        "async fn get_catalog",
        "async fn list_catalogs",
        "async fn update_catalog",
        "async fn delete_catalog",
    ] {
        assert!(server.contains(method), "handler missing `{method}`");
    }
    assert!(
        server.contains("context: Cx") && server.contains("-> Result<Catalog>"),
        "handler method signature shape unexpected"
    );
}

/// Query-param extractors must only mark optional/repeated fields `#[serde(default)]`.
///
/// Required query params (proto3 fields not marked `optional`) must have NO default, so omitting
/// one is a deserialization error rather than silently defaulting — regression guard for the
/// extractor `serde(default)` policy.
#[test]
fn required_query_params_have_no_serde_default() {
    let tmp = TempDir::new().unwrap();
    let config = rust_config(tmp.path());
    generate_code(&metadata(), &config).expect("generation succeeds");

    let common = read_all(&tmp.path().join("common"));

    // `max_results`/`page_token` on ListCatalogs are required scalars → emitted with no default.
    assert!(
        common.contains("max_results: i32,") && common.contains("page_token: String,"),
        "required query params should be plain fields:\n{common}"
    );
    assert!(
        !common.contains("#[serde(default)]\n            max_results")
            && !common.contains("#[serde(default)] max_results"),
        "required query param `max_results` must NOT carry #[serde(default)]:\n{common}"
    );
    // Repeated `tags` (Vec) still gets a default so an absent key → empty Vec.
    assert!(
        common.contains("tags: Vec<String>"),
        "repeated query param `tags` missing:\n{common}"
    );
}

// ── Resource-enum + conversions ──────────────────────────────────────────────

#[test]
fn resource_enum_and_conversions_generated() {
    let tmp = TempDir::new().unwrap();
    let config = rust_config(tmp.path());
    generate_code(&metadata(), &config).expect("generation succeeds");

    let labels = read_all(&tmp.path().join("models"));

    // Resource enum variant wraps the fully-qualified model path.
    assert!(
        labels.contains("pub enum Resource")
            && labels.contains("Catalog(super::catalog::v1::Catalog)"),
        "Resource enum variant missing:\n{labels}"
    );
    // ObjectLabel discriminant enum.
    assert!(
        labels.contains("pub enum ObjectLabel") && labels.contains("Catalog,"),
        "ObjectLabel enum missing"
    );
    // From + TryFrom<Resource> conversions (gated on error_type_path).
    assert!(
        labels.contains("impl From<super::catalog::v1::Catalog> for Resource"),
        "From<Catalog> for Resource missing"
    );
    assert!(
        labels.contains("impl TryFrom<Resource> for super::catalog::v1::Catalog"),
        "TryFrom<Resource> missing"
    );
    // resource_label() discriminant accessor.
    assert!(
        labels.contains("fn resource_label(&self) -> &ObjectLabel"),
        "resource_label accessor missing"
    );
}

#[test]
fn resource_registry_descriptors_generated() {
    let tmp = TempDir::new().unwrap();
    let config = rust_config(tmp.path());
    generate_code(&metadata(), &config).expect("generation succeeds");

    let labels = read_all(&tmp.path().join("models"));

    assert!(
        labels.contains("impl ::olai_store::Label for ObjectLabel"),
        "Label impl missing:\n{labels}"
    );
    assert!(
        labels.contains("pub static RESOURCE_DESCRIPTORS"),
        "RESOURCE_DESCRIPTORS static missing"
    );
    assert!(
        labels.contains("ObjectLabel::Catalog") && labels.contains("FieldRole::"),
        "descriptor entry contents missing"
    );
    // A flat resource's name decomposes to just `["name"]` — standard List fields like
    // `page_token` must not leak into the path components (regression guard for the
    // proto3-presence heuristic).
    assert!(
        labels.contains("path_names: &[\"name\"]"),
        "Catalog path_names should be [\"name\"], not include pagination fields:\n{labels}"
    );
    assert!(
        !labels.contains("page_token\", \"name"),
        "pagination field leaked into path_names:\n{labels}"
    );
}

#[test]
fn resource_enum_skipped_when_disabled() {
    let tmp = TempDir::new().unwrap();
    let mut config = rust_config(tmp.path());
    config.generate_resource_enum = false;
    config.generate_store_integration = false;
    config.error_type_path = None;
    generate_code(&metadata(), &config).expect("generation succeeds");

    // labels.rs should not be written when the resource enum is disabled.
    let labels_path = tmp.path().join("models").join("_gen").join("labels.rs");
    assert!(
        !labels_path.exists(),
        "labels.rs should not be generated when generate_resource_enum is false"
    );
}

// ── Node TypeScript bindings ──────────────────────────────────────────────────

#[test]
fn node_ts_bindings_generated() {
    let tmp = TempDir::new().unwrap();
    let common = tmp.path().join("common");
    let node_ts = tmp.path().join("node_ts");
    for d in [&common, &node_ts] {
        std::fs::create_dir_all(d).expect("create dir");
    }
    let config = CodeGenConfig {
        context_type_path: "crate::Context".into(),
        result_type_path: "crate::Result".into(),
        models_path_template: "example_common::models::{service}::v1".into(),
        models_path_crate_template: "crate::models::{service}::v1".into(),
        resource_store_crate_name: "olai_store".into(),
        runtime: olai_codegen::Runtime::Prost,
        transport_type_path: olai_codegen::DEFAULT_TRANSPORT_TYPE_PATH.into(),
        dual_transport: false,
        client_protocols: olai_codegen::ClientProtocols::default(),
        connect_client_path: None,
        connect_client: Default::default(),
        models_layout: Default::default(),
        required_fields: Default::default(),
        idiomatic_field_names: false,
        authz: None,
        rest_client: Default::default(),
        output: CodeGenOutput {
            common: Some(common),
            models: None,
            models_subdir: "_gen".into(),
            server: None,
            client: None,
            python: None,
            node: None,
            node_ts: Some(node_ts.clone()),
            wasm: None,
            generate_resource_clients: false,
        },
        generate_resource_enum: false,
        generate_store_integration: false,
        error_type_path: None,
        generate_object_conversions: false,
        bindings: Some(BindingsConfig {
            aggregate_client_name: "ExampleClient".into(),
            client_crate_name: "example_client".into(),
            py_error_type: "PyExampleError".into(),
            py_result_type: "PyExampleResult".into(),
            napi_error_ext_trait: "NapiErrorExt".into(),
            ts_error_base_class: "ExampleError".into(),
            ts_error_code_prefix: "EX".into(),
            python: Default::default(),
        }),
    };
    generate_code(&metadata(), &config).expect("generation succeeds");

    let ts = std::fs::read_to_string(node_ts.join("client.ts")).expect("client.ts written");
    assert!(
        ts.contains("ExampleClient"),
        "aggregate client name missing"
    );
    assert!(ts.contains("ExampleError"), "error base class missing");
}

// ── REST client and Python options ───────────────────────────────────────────

/// Every REST client and Python option at once: the output parses and has the expected parts.
/// The opt-in `tests/rest_client_e2e` fixture compiles and runs it against a server.
#[test]
fn rest_client_and_python_options_generate_valid_code() {
    let tmp = TempDir::new().unwrap();
    let mut config = rust_config(tmp.path());
    config.runtime = olai_codegen::Runtime::Buffa;
    config.transport_type_path = olai_codegen::REQWEST_TRANSPORT_TYPE_PATH.into();
    config.output.generate_resource_clients = true;
    let python = tmp.path().join("python");
    let package = tmp.path().join("pkg");
    config.output.python = Some(python.clone());
    config.rest_client = olai_codegen::RestClientOptions {
        json_int64_as_number: true,
        ignore_unknown_enum_values: true,
        error_module: Some(Default::default()),
        form_encoded_methods: vec![],
        path_fields_in_body_methods: vec![],
        json_query_packages: vec![],
        user_agent: Some("example-client".into()),
        ..Default::default()
    };
    config.bindings = Some(BindingsConfig {
        aggregate_client_name: "ExampleClient".into(),
        client_crate_name: "example_client".into(),
        py_error_type: "PyExampleError".into(),
        py_result_type: "PyExampleResult".into(),
        napi_error_ext_trait: "NapiErrorExt".into(),
        ts_error_base_class: "ExampleError".into(),
        ts_error_code_prefix: "EX".into(),
        python: Some(olai_codegen::PythonOptions {
            package: olai_codegen::PyPackageConfig {
                dir: package.clone(),
                name: "example".into(),
            },
            error_base_class: "ExampleError".into(),
            module: "example._core".into(),
            async_methods: true,
            keyword_only: true,
            public_modules: true,
            user_agent: Some("example-python".into()),
            exports: vec![
                "crate::extras::PyHelper".into(),
                "crate::extras::helper_fn".into(),
            ],
            default_signer: None,
            submodules: vec!["crate::extra".into()],
            module_names: Default::default(),
            value_types: Default::default(),
        }),
    });
    generate_code(&metadata(), &config).expect("generation succeeds");

    for dir in ["client", "python", "models"] {
        for path in walk(&tmp.path().join(dir))
            .into_iter()
            .filter(|p| p.extension().is_some_and(|e| e == "rs"))
        {
            let src = std::fs::read_to_string(&path).unwrap();
            syn::parse_file(&src)
                .unwrap_or_else(|e| panic!("generated {} is invalid Rust: {e}", path.display()));
        }
    }

    let client = read_all(&tmp.path().join("client"));
    assert!(
        client.contains("pub struct HttpClient"),
        "reqwest transport missing"
    );
    assert!(
        client.contains("pub struct ApiError"),
        "error module missing"
    );
    assert!(client.contains("ignore_unknown_enum_values(true)"));
    assert!(
        client.contains("\"example-client/\"") && client.contains("not(target_arch = \"wasm32\")"),
        "default User-Agent missing"
    );
    assert!(client.contains("pub fn with_user_agent("));

    let models = read_all(&tmp.path().join("models"));
    assert!(
        models.contains("pub mod json_int64"),
        "int64 helpers missing"
    );
    assert!(models.contains("frozen"), "frozen models missing");
    assert!(
        models.contains("const INPUT_TYPE"),
        "enum type hints missing"
    );
    assert!(models.contains("__python_repr"), "Python repr missing");

    let bindings = read_all(&python);
    assert!(bindings.contains("_async"), "async twins missing");
    assert!(
        bindings.contains("#[pymodule_export]\n    use crate::extras::PyHelper;")
            && bindings.contains("use crate::extras::helper_fn;"),
        "hand-written exports missing from the extension module"
    );
    assert!(
        bindings.contains("trait ApiErrorAnswer")
            && bindings.contains("impl ApiErrorAnswer for ClientError"),
        "client error mapping missing"
    );
    assert!(
        bindings.contains("#[pyo3(name = \"_core\", module = \"example\")]")
            && bindings.contains("pub mod extension_module"),
        "extension module missing"
    );
    assert!(bindings.contains("PyFuture"), "PyFuture helper missing");
    assert!(
        bindings.contains("\"example-python/\""),
        "Python User-Agent missing"
    );
    assert!(bindings.contains("pub fn rt()"), "runtime missing");
    assert!(
        bindings.contains("use crate::extra;") && bindings.contains("\"extra\""),
        "hand-written submodule missing"
    );
    assert!(
        !bindings.contains("token_provider"),
        "token providers need `CloudClient`"
    );

    let enums = std::fs::read_to_string(package.join("_enums.py")).unwrap();
    assert!(enums.contains("(enum.StrEnum):"), "{enums}");
    assert!(
        !enums.contains("_UNSPECIFIED ="),
        "hidden zero values: {enums}"
    );
    let schemas = std::fs::read_to_string(package.join("schemas.py")).unwrap();
    assert!(
        schemas.contains("from example._core.schemas import (\n    DeleteSchemaResponse,")
            && schemas.contains("    SchemaClient,\n)")
            && schemas.contains("from example._enums import (\n    GetSchemaRequestView,")
            && schemas.contains("    \"SchemaType\",\n]"),
        "{schemas}"
    );
    assert!(
        bindings.contains("extends = ExampleError")
            && bindings.contains("use crate::codegen::error::{\n        ExampleError,"),
        "PyO3 exception classes missing"
    );
}

/// The Python options of a client on `CloudClient` (here dual-transport): the root client
/// takes a token, a `token_provider` or the default signer, and the aggregate client has the
/// constructors that take olai-http's signers and bearer providers.
fn cloud_python_config(tmp: &Path) -> CodeGenConfig {
    let mut config = full_client_config(tmp);
    config.dual_transport = true;
    config.output.python = Some(tmp.join("python"));
    config.rest_client.user_agent = Some("example-client".into());
    config.bindings.as_mut().unwrap().python = Some(olai_codegen::PythonOptions {
        package: olai_codegen::PyPackageConfig {
            dir: tmp.join("pkg"),
            name: "example".into(),
        },
        error_base_class: "ExampleError".into(),
        module: "example._core".into(),
        async_methods: true,
        keyword_only: false,
        public_modules: false,
        user_agent: Some("example-python".into()),
        exports: vec![],
        default_signer: Some("example_client::default_signer".into()),
        submodules: vec![],
        module_names: Default::default(),
        value_types: Default::default(),
    });
    config
}

#[test]
fn cloud_client_takes_signers_and_token_providers() {
    let tmp = TempDir::new().unwrap();
    let config = cloud_python_config(tmp.path());
    generate_code(&metadata(), &config).expect("generation succeeds");
    for dir in ["client", "python"] {
        assert_client_files_parse(&tmp.path().join(dir));
    }

    let client = std::fs::read_to_string(tmp.path().join("client/client.rs")).unwrap();
    for part in [
        "pub fn client_options() -> ::olai_http::ClientOptions",
        "pub fn new_with_bearer(",
        "pub fn new_with_signer(",
        "Transport::new_with_request_signer(",
        "concat!(\"example-client/\", env!(\"CARGO_PKG_VERSION\"))",
        "new_unauthenticated_with_options(",
    ] {
        assert!(client.contains(part), "{part} missing:\n{client}");
    }
    // Native only: the browser's `WasmClient` takes none of them.
    let before = |name: &str| {
        let at = client.find(name).unwrap();
        client[..at]
            .rfind("#[cfg(")
            .map(|cfg| &client[cfg..at])
            .unwrap_or_default()
            .to_string()
    };
    for name in [
        "pub fn client_options",
        "pub fn new_with_bearer",
        "pub fn new_with_signer",
    ] {
        assert!(
            before(name).contains("not(target_arch = \"wasm32\")"),
            "{name} is not native-only:\n{client}"
        );
    }

    let bindings = read_all(&tmp.path().join("python"));
    for part in [
        "token_provider = None",
        "pub struct RustTokenProvider",
        "#[pyclass(name = \"TokenProvider\"",
        "use super::RustTokenProvider;",
        "impl ::olai_http::RequestSigner for PyTokenProvider",
        "example_client::default_signer(&base_url)",
        "concat!(\"example-python/\", env!(\"CARGO_PKG_VERSION\"))",
    ] {
        assert!(bindings.contains(part), "{part} missing");
    }
}

#[test]
fn a_default_signer_needs_cloud_client() {
    let tmp = TempDir::new().unwrap();
    let mut config = cloud_python_config(tmp.path());
    config.dual_transport = false;
    config.transport_type_path = olai_codegen::REQWEST_TRANSPORT_TYPE_PATH.into();
    let err = generate_code(&metadata(), &config).expect_err("no signer without CloudClient");
    assert!(
        err.to_string().contains("PythonOptions::default_signer"),
        "{err}"
    );

    let mut config = cloud_python_config(tmp.path());
    config
        .bindings
        .as_mut()
        .unwrap()
        .python
        .as_mut()
        .unwrap()
        .default_signer = Some("not a path".into());
    let err = generate_code(&metadata(), &config).expect_err("an invalid path passed");
    assert!(err.to_string().contains("not a path"), "{err}");
}

// ── Without the common (extractor) output ────────────────────────────────────

#[test]
fn no_common_output_leaves_out_the_extractors() {
    let tmp = TempDir::new().unwrap();
    let mut config = rust_config(tmp.path());
    config.output.common = None;
    config.output.server = None;
    generate_code(&metadata(), &config).expect("generation succeeds");

    let models = tmp.path().join("models/_gen");
    assert!(
        !models.join("extractors").exists(),
        "no extractors without `common`"
    );
    let models_mod = std::fs::read_to_string(models.join("mod.rs")).expect("models mod.rs");
    assert!(
        !models_mod.contains("extractors"),
        "the models mod.rs must not declare the extractors"
    );
    syn::parse_file(&models_mod).expect("the models mod.rs is valid Rust");
}

#[test]
fn server_output_needs_the_common_output() {
    let tmp = TempDir::new().unwrap();
    let mut config = rust_config(tmp.path());
    config.output.common = None;
    let err = generate_code(&metadata(), &config).expect_err("a server needs `common`");
    assert!(err.to_string().contains("CodeGenOutput::common"), "{err}");
}

// ── JSON-named query keys ────────────────────────────────────────────────────

/// Methods whose input is in a `json_query_packages` package send (client) and read (server)
/// lowerCamelCase query keys; a package matches only at a `.` boundary, so `example.schema`
/// leaves `example.schemas.v1` on the proto names.
#[test]
fn json_query_packages_select_lower_camel_query_keys() {
    let tmp = TempDir::new().unwrap();
    let mut config = rust_config(tmp.path());
    config.rest_client.json_query_packages =
        vec!["example.catalog.v1".into(), "example.schema".into()];
    generate_code(&metadata(), &config).expect("generation succeeds");

    let catalog = read_all(&tmp.path().join("client/catalog"));
    let schemas = read_all(&tmp.path().join("client/schema"));
    assert!(
        catalog.contains("append_pair(\"maxResults\""),
        "the catalog client must send the JSON name:\n{catalog}"
    );
    assert!(
        schemas.contains("append_pair(\"max_results\"") && !schemas.contains("\"maxResults\""),
        "`example.schema` must not match `example.schemas.v1`:\n{schemas}"
    );

    // The server's query extractors are emitted with the models, per service.
    let extractor = |service: &str| {
        walk(&tmp.path().join("common"))
            .into_iter()
            .find(|p| p.ends_with(format!("extractors/{service}/server.rs")))
            .map(|p| std::fs::read_to_string(p).unwrap())
            .unwrap_or_else(|| panic!("no query extractor for {service}"))
    };
    let catalog_server = extractor("catalog");
    assert!(
        catalog_server.contains("#[serde(rename = \"maxResults\")]"),
        "the server extractor must read the key the client sends:\n{catalog_server}"
    );
    let schemas_server = extractor("schema");
    assert!(
        schemas_server.contains("max_results") && !schemas_server.contains("\"maxResults\""),
        "{schemas_server}"
    );
}

/// Without the generated client error module, the Python bindings still build on the client's
/// `error::Error`, but the client crate implements `ApiErrorAnswer` for it by hand: `error.rs`
/// declares the trait and leaves the impl out.
#[test]
fn python_bindings_without_error_module_leave_api_error_answer_to_the_crate() {
    let tmp = TempDir::new().unwrap();
    let mut config = full_client_config(tmp.path());
    let python = tmp.path().join("python");
    config.output.python = Some(python.clone());
    config.rest_client.error_module = None;
    config.bindings.as_mut().unwrap().python = Some(olai_codegen::PythonOptions {
        package: olai_codegen::PyPackageConfig {
            dir: tmp.path().join("pkg"),
            name: "example".into(),
        },
        error_base_class: "ExampleError".into(),
        module: "example._core".into(),
        async_methods: false,
        keyword_only: false,
        public_modules: false,
        user_agent: None,
        exports: vec![],
        default_signer: None,
        submodules: vec![],
        module_names: Default::default(),
        value_types: Default::default(),
    });
    generate_code(&metadata(), &config).expect("generation succeeds");

    let errors = walk(&python)
        .into_iter()
        .find(|p| p.ends_with("error.rs"))
        .map(|p| std::fs::read_to_string(p).unwrap())
        .expect("python error.rs generated");
    syn::parse_file(&errors).expect("error.rs is valid Rust");
    assert!(
        errors.contains("pub trait ApiErrorAnswer")
            && !errors.contains("impl ApiErrorAnswer for ClientError")
            && !errors.contains("ClientError::Api"),
        "the ApiErrorAnswer impl is the client crate's without the error module:\n{errors}"
    );
}

// ── Config validation (one path for `validate` and `generate_code`) ─────────

/// Wasm output needs a bindings config; `generate_code` reports it instead of panicking later in
/// the wasm emitter.
#[test]
fn generate_code_rejects_wasm_output_without_bindings() {
    let tmp = TempDir::new().unwrap();
    let mut config = rust_config(tmp.path());
    config.output.wasm = Some(tmp.path().join("wasm"));
    let err = generate_code(&metadata(), &config).unwrap_err();
    assert!(
        matches!(err, olai_codegen::Error::MissingBindingsConfig),
        "{err:?}"
    );
    assert!(matches!(
        config.validate(),
        Err(olai_codegen::Error::MissingBindingsConfig)
    ));
}

/// Bindings call the REST aggregate client, so `generate_code` refuses them with REST disabled
/// rather than emitting bindings against a client that isn't generated.
#[test]
fn generate_code_rejects_bindings_without_rest() {
    let tmp = TempDir::new().unwrap();
    let mut config = full_client_config(tmp.path());
    config.output.node_ts = Some(tmp.path().join("node_ts"));
    config.client_protocols = olai_codegen::ClientProtocols {
        rest: false,
        connect: true,
    };
    config.connect_client_path = Some("crate::connect".into());
    let err = generate_code(&metadata(), &config).unwrap_err();
    assert!(
        matches!(err, olai_codegen::Error::BindingsRequireRest),
        "{err:?}"
    );
}

/// `validate` rejects an unparsable context/result type path, the same as `generate_code`.
#[test]
fn validate_rejects_invalid_context_and_result_paths() {
    let tmp = TempDir::new().unwrap();
    for (field, set) in [
        (
            "context_type",
            (|c: &mut CodeGenConfig| c.context_type_path = "not a path".into())
                as fn(&mut CodeGenConfig),
        ),
        ("result_type", |c: &mut CodeGenConfig| {
            c.result_type_path = "crate::".into()
        }),
    ] {
        let mut config = rust_config(tmp.path());
        set(&mut config);
        match config.validate() {
            Err(olai_codegen::Error::InvalidConfigPath { field: f, .. }) => assert_eq!(f, field),
            other => panic!("expected InvalidConfigPath for {field}, got {other:?}"),
        }
        assert!(matches!(
            generate_code(&metadata(), &config),
            Err(olai_codegen::Error::InvalidConfigPath { .. })
        ));
    }
}

// ── Edge-case fixture: keyword names and multiple oneofs ────────────────────

/// `proto/example_edge_cases.bin`, compiled from `proto/example_edge_cases.proto`. Regenerate it
/// from the crate root with:
///
/// ```sh
/// protoc -I proto -I tests/rest_client_e2e/proto --include_imports --include_source_info \
///   -o proto/example_edge_cases.bin proto/example_edge_cases.proto
/// ```
fn edge_case_metadata() -> CodeGenMetadata {
    let bytes = include_bytes!("../proto/example_edge_cases.bin");
    let fds = FileDescriptorSet::parse_from_bytes(bytes).expect("valid descriptor");
    parse_file_descriptor_set(&fds).expect("parse succeeds")
}

/// A message's oneof fields keep their declaration order, not hash order: it drives the order of
/// builder setters and binding constructor arguments.
#[test]
fn oneof_fields_keep_declaration_order() {
    for _ in 0..8 {
        let metadata = edge_case_metadata();
        let route = &metadata.messages[".example.edge.v1.Route"];
        let oneofs: Vec<&str> = route
            .fields
            .iter()
            .filter(|f| f.oneof_variants.is_some())
            .map(|f| f.name.as_str())
            .collect();
        assert_eq!(oneofs, ["target", "source"]);
    }
}

/// Path params, query params and resource name components named after Rust keywords generate
/// as raw identifiers (`r#type`), in every output, for both runtimes.
#[test]
fn keyword_named_params_generate_raw_identifiers() {
    for runtime in [olai_codegen::Runtime::Prost, olai_codegen::Runtime::Buffa] {
        let tmp = TempDir::new().unwrap();
        let mut config = full_client_config(tmp.path());
        config.runtime = runtime;
        // The `ResourceName` / `qualified_name()` accessors come with the object conversions.
        config.generate_object_conversions = true;
        config.output.node = Some(tmp.path().join("node"));
        config.output.node_ts = Some(tmp.path().join("node_ts"));
        config.output.python = Some(tmp.path().join("python"));
        config.bindings.as_mut().unwrap().python = Some(olai_codegen::PythonOptions {
            package: olai_codegen::PyPackageConfig {
                dir: tmp.path().join("pkg"),
                name: "example".into(),
            },
            error_base_class: "ExampleError".into(),
            module: "example._core".into(),
            async_methods: true,
            keyword_only: true,
            public_modules: false,
            user_agent: None,
            exports: vec![],
            default_signer: None,
            submodules: vec![],
            module_names: Default::default(),
            value_types: Default::default(),
        });
        generate_code(&edge_case_metadata(), &config)
            .unwrap_or_else(|e| panic!("{runtime:?}: generation failed: {e:?}"));

        for path in walk(tmp.path())
            .into_iter()
            .filter(|p| p.extension().is_some_and(|e| e == "rs"))
        {
            let src = std::fs::read_to_string(&path).unwrap();
            syn::parse_file(&src)
                .unwrap_or_else(|e| panic!("{runtime:?}: {} does not parse: {e}", path.display()));
        }

        let common = read_all(&tmp.path().join("common"));
        for ident in ["r#type", "r#ref", "r#match"] {
            assert!(
                common.contains(ident),
                "{runtime:?}: extractors bind `{ident}`:\n{common}"
            );
        }
        // Path fields next to keyword-named body fields (#390): one body field binds plainly,
        // several destructure a tuple. Both read the body field as `body.r#type`.
        for binding in [
            "let r#type = body.r#type;",
            "let (r#type, data, payload) = (body.r#type, body.data, body.payload);",
            // A `get` with `body: "*"` reads its body too.
            "impl<S: Send + Sync> axum::extract::FromRequest<S> for FindEventsRequest",
            "let r#match = body.r#match;",
            // Path keywords take a `_` suffix; the query key keeps the proto name.
            "let axum::extract::Path(super_) = parts",
            "#[serde(rename = \"self\")]",
        ] {
            assert!(
                common.contains(binding),
                "{runtime:?}: extractors bind `{binding}`:\n{common}"
            );
        }
        // A service whose only extractor reads path params next to its body (`SetPointer`) still
        // imports the `RequestPartsExt` that `parts.extract` needs.
        let pointer =
            std::fs::read_to_string(tmp.path().join("common/extractors/pointer/server.rs"))
                .unwrap();
        assert!(
            pointer.contains("use axum::{RequestExt, RequestPartsExt};"),
            "{runtime:?}: pointer extractor imports `RequestPartsExt`:\n{pointer}"
        );
        // Python keyword args are suffixed (`from_`, `in_`), never a raw ident that PyO3 would
        // expose as the unusable `from` / `in`.
        let python = read_all(&tmp.path().join("python"));
        for param in ["from_: ", "in_: "] {
            assert!(
                python.contains(param),
                "{runtime:?}: Python binding takes `{param}`:\n{python}"
            );
        }
        assert!(
            !python.contains("r#in") && !python.contains(" from:"),
            "{runtime:?}: Python binding exposes a keyword arg:\n{python}"
        );
        // A request oneof (#395) is one optional keyword argument per variant, at most one set,
        // each handed to the client builder's variant setter.
        for part in [
            "r#ref: Option<String>,",
            "seq: Option<i64>,",
            "route: ::core::option::Option<PyRoute>,",
            "\"at most one of `ref`, `seq`, `route` may be set\"",
            "::core::option::Option::Some(value) => request.with_route(value.into()),",
        ] {
            assert!(
                python.contains(part),
                "{runtime:?}: Python binding has `{part}`:\n{python}"
            );
        }
        // buffa boxes a message variant; prost stores it inline.
        let client_src = read_all(&tmp.path().join("client"));
        let route_variant = match runtime {
            olai_codegen::Runtime::Buffa => {
                "post_event_request::Payload::Route(::std::boxed::Box::new(route))"
            }
            olai_codegen::Runtime::Prost => "post_event_request::Payload::Route(route)",
        };
        assert!(
            client_src.contains(route_variant),
            "{runtime:?}: oneof setter stores `{route_variant}`:\n{client_src}"
        );
        let models = read_all(&tmp.path().join("models"));
        assert!(
            models.contains("self.r#type"),
            "{runtime:?}: resource name accessors read `self.r#type`:\n{models}"
        );
        // A resource singular named after a keyword (#393): the root accessor and the parent's
        // child navigator are raw idents, the binding accessors name the JS/Python method `type`.
        let client = read_all(&tmp.path().join("client"));
        for accessor in [
            "pub fn r#type(",
            "pub fn type_from_full_name(",
            "type_name: impl Into<String>,\n    ) -> crate::codegen::variety::TypeClient",
        ] {
            assert!(
                client.contains(accessor),
                "{runtime:?}: client has `{accessor}`:\n{client}"
            );
        }
        assert!(
            python.contains(
                "pub fn r#type(&self, kind_name: String, type_name: String) -> PyTypeClient"
            ),
            "{runtime:?}: Python accessor is `type`:\n{python}"
        );
        // napi-derive can't take a raw ident: the NAPI accessor is `type_`, named `type` in JS.
        let node = read_all(&tmp.path().join("node"));
        assert!(
            node.contains("#[napi(js_name = \"type\")]\n    pub fn type_("),
            "{runtime:?}: NAPI accessor is named `type` in JS:\n{node}"
        );
        // NAPI params name the `.d.ts` params (camelCased, a `_` suffix dropped): never raw, never
        // a JS reserved word.
        for param in [
            "type_: String",
            "ref_: String",
            "class_param: String",
            "super_param: String",
        ] {
            assert!(
                node.contains(param),
                "{runtime:?}: NAPI binding takes `{param}`:\n{node}"
            );
        }
        assert!(
            !node.contains("r#"),
            "{runtime:?}: NAPI binding has a raw ident:\n{node}"
        );
        // Message params cross NAPI as protobuf bytes (#384): a `Buffer` per message, optional or
        // required, singular or a list; the TS client encodes them with `toBinary`.
        for param in [
            "changes: ::core::option::Option<::std::vec::Vec<napi::bindgen_prelude::Buffer>>",
            "routes: ::std::vec::Vec<napi::bindgen_prelude::Buffer>",
        ] {
            assert!(
                node.contains(param),
                "{runtime:?}: NAPI binding takes `{param}`:\n{node}"
            );
        }
        let ts = read_all(&tmp.path().join("node_ts"));
        for part in [
            "changes?: Kind[];",
            "this.inner.update(changes?.map((m) => Buffer.from(toBinary(KindSchema, m))))",
            "async putRoutes(routes: Route[]): Promise<void>",
            "routes.map((m) => Buffer.from(toBinary(RouteSchema, m)))",
        ] {
            assert!(
                ts.contains(part),
                "{runtime:?}: TS client has `{part}`:\n{ts}"
            );
        }
        // The raw-ident prefix never leaks into a non-Rust output (TS, Python stubs).
        for path in walk(tmp.path())
            .into_iter()
            .filter(|p| p.extension().is_some_and(|e| e != "rs"))
        {
            let src = std::fs::read_to_string(&path).unwrap_or_default();
            assert!(
                !src.contains("r#"),
                "{runtime:?}: {} carries a raw-ident prefix",
                path.display()
            );
            if path.extension().is_some_and(|e| e == "ts") {
                support::assert_ts_parses(&path, &src);
            }
        }
        // JS reserved words (#394) bind under an escaped name; the options key stays the proto
        // name.
        for binding in [
            "const { match, from, in: in_, delete: delete_ } = options || {};",
            "async listRoutes(ref: string, class_: string)",
            "delete?: boolean;",
            "async getScope(super_: string,",
        ] {
            assert!(
                ts.contains(binding),
                "{runtime:?}: TS client has `{binding}`:\n{ts}"
            );
        }
    }
}

/// A client-only config (models + Rust client, no server), the shape that hit #390, generates
/// parseable code for keyword-named body fields next to path fields.
#[test]
fn client_only_config_with_keyword_body_fields_parses() {
    for runtime in [olai_codegen::Runtime::Prost, olai_codegen::Runtime::Buffa] {
        let tmp = TempDir::new().unwrap();
        let mut config = full_client_config(tmp.path());
        config.runtime = runtime;
        config.output.server = None;
        generate_code(&edge_case_metadata(), &config)
            .unwrap_or_else(|e| panic!("{runtime:?}: generation failed: {e:?}"));
        for path in walk(tmp.path())
            .into_iter()
            .filter(|p| p.extension().is_some_and(|e| e == "rs"))
        {
            let src = std::fs::read_to_string(&path).unwrap();
            syn::parse_file(&src)
                .unwrap_or_else(|e| panic!("{runtime:?}: {} does not parse: {e}", path.display()));
        }
        let client = read_all(&tmp.path().join("client"));
        assert!(
            client.contains("post_event"),
            "{runtime:?}: client has post_event:\n{client}"
        );
    }
}

/// A request oneof variant named after a keyword gets a builder setter with a raw-ident parameter.
#[test]
fn keyword_named_oneof_variant_setter_uses_raw_identifier() {
    for runtime in [olai_codegen::Runtime::Prost, olai_codegen::Runtime::Buffa] {
        let tmp = TempDir::new().unwrap();
        let mut config = full_client_config(tmp.path());
        config.runtime = runtime;
        generate_code(&edge_case_metadata(), &config)
            .unwrap_or_else(|e| panic!("{runtime:?}: generation failed: {e:?}"));
        for path in walk(tmp.path())
            .into_iter()
            .filter(|p| p.extension().is_some_and(|e| e == "rs"))
        {
            let src = std::fs::read_to_string(&path).unwrap();
            syn::parse_file(&src)
                .unwrap_or_else(|e| panic!("{runtime:?}: {} does not parse: {e}", path.display()));
        }
        let client = read_all(&tmp.path().join("client"));
        assert!(
            client.contains("pub fn with_ref(mut self, r#ref: "),
            "{runtime:?}: oneof setter takes `r#ref`:\n{client}"
        );
    }
}

/// The TS scoped client surfaces the same instance methods as the native one, including a
/// resource-targeted existence check, which resolves to the native method's `boolean`.
#[test]
fn ts_scoped_client_surfaces_existence_checks() {
    let tmp = TempDir::new().unwrap();
    let mut config = full_client_config(tmp.path());
    let node = tmp.path().join("node");
    let node_ts = tmp.path().join("node_ts");
    config.output.node = Some(node.clone());
    config.output.node_ts = Some(node_ts.clone());
    generate_code(&edge_case_metadata(), &config).expect("generation succeeds");

    let native = read_all(&node);
    assert!(
        native.contains("pub async fn check_kind(&self) -> napi::Result<bool>"),
        "native scoped client exposes check_kind:\n{native}"
    );
    let ts = read_all(&node_ts);
    assert!(
        ts.contains("async checkKind(): Promise<boolean>")
            && ts.contains("return await this.inner.checkKind();"),
        "TS scoped client forwards checkKind's boolean:\n{ts}"
    );
}

/// A delete with a response message (`DeleteKind` returns `DeleteKindResponse`, #428) resolves
/// like get/update: the native method to the message's protobuf bytes, the TS client to the
/// decoded message. An `Empty` delete (`DeleteType`) stays `()` / `Promise<void>`.
/// `tests/node_e2e` compiles these bindings.
#[test]
fn delete_returns_its_response_message() {
    for runtime in [olai_codegen::Runtime::Prost, olai_codegen::Runtime::Buffa] {
        let tmp = TempDir::new().unwrap();
        let mut config = full_client_config(tmp.path());
        config.runtime = runtime;
        let node = tmp.path().join("node");
        let node_ts = tmp.path().join("node_ts");
        config.output.node = Some(node.clone());
        config.output.node_ts = Some(node_ts.clone());
        generate_code(&edge_case_metadata(), &config).expect("generation succeeds");

        let kind = std::fs::read_to_string(node.join("kind.rs")).unwrap();
        assert!(
            kind.contains("pub async fn delete(&self) -> napi::Result<Buffer>")
                && kind.contains(
                    "request.await.map(|item| Buffer::from(item.encode_to_vec())).default_error()"
                ),
            "{runtime:?}: DeleteKind returns its response as a Buffer:\n{kind}"
        );
        let variety = std::fs::read_to_string(node.join("variety.rs")).unwrap();
        assert!(
            variety.contains("pub async fn delete(&self) -> napi::Result<()>"),
            "{runtime:?}: the Empty DeleteType returns ():\n{variety}"
        );

        let ts = read_all(&node_ts);
        for part in [
            "async delete(): Promise<DeleteKindResponse> {",
            "return fromBinary(DeleteKindResponseSchema, await this.inner.delete());",
            "async delete(): Promise<void> {",
        ] {
            assert!(
                ts.contains(part),
                "{runtime:?}: TS client has `{part}`:\n{ts}"
            );
        }
        let client = node_ts.join("client.ts");
        support::assert_ts_parses(&client, &std::fs::read_to_string(&client).unwrap());
    }
}

/// A Python delete with a response message (`DeleteKind` returns `DeleteKindResponse`) returns
/// it like get/update, its `_async` twin a future of it; an `Empty` delete (`DeleteType`)
/// returns `None`. The stubs follow from the Rust types (`experimental-inspect`).
/// `tests/python_e2e` compiles these bindings.
#[test]
fn python_delete_returns_its_response_message() {
    for runtime in [olai_codegen::Runtime::Prost, olai_codegen::Runtime::Buffa] {
        let tmp = TempDir::new().unwrap();
        let mut config = cloud_python_config(tmp.path());
        config.runtime = runtime;
        let python = tmp.path().join("python");
        generate_code(&edge_case_metadata(), &config).expect("generation succeeds");
        assert_client_files_parse(&python);

        let kind = std::fs::read_to_string(python.join("kind.rs")).unwrap();
        for part in [
            "pub fn delete(&self, py: Python) -> PyExampleResult<PyDeleteKindResponse>",
            "Ok(PyDeleteKindResponse::from(result))",
            "PyFuture<'py, PyDeleteKindResponse>",
            // The docstring (and so the stub) documents the return too.
            "/// Returns:\n    ///     The response of the delete.",
        ] {
            assert!(
                kind.contains(part),
                "{runtime:?}: DeleteKind binding has `{part}`:\n{kind}"
            );
        }
        let variety = std::fs::read_to_string(python.join("variety.rs")).unwrap();
        for part in [
            "pub fn delete(&self, py: Python) -> PyExampleResult<()>",
            "PyFuture<'py, crate::codegen::py_future::NoResult>",
        ] {
            assert!(
                variety.contains(part),
                "{runtime:?}: the Empty DeleteType binding has `{part}`:\n{variety}"
            );
        }
    }
}
