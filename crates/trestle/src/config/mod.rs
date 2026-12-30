//! Structured trestle project configuration (`trestle.yaml`).
//!
//! This is the canonical, *nested* config schema that replaced the historical
//! flat `generate:` block. It models the real shape of the codegen problem as a
//! small matrix —
//!
//! - **proto library**: [`ProtoLib::Prost`] | [`ProtoLib::Buffa`]
//! - **servers**: REST (Axum) and/or Connect RPC
//! - **clients**: Rust, Node (NAPI + TS, optionally WASM-browser), Python
//!
//! — and makes the cross-cell constraints explicit (Connect RPC and the WASM
//! browser client both require buffa). It is the single source of truth: it
//! lowers to [`olai_codegen::CodeGenConfig`] for `trestle generate` *and* emits
//! the project's `buf.gen.yaml` (see the `buf_gen` module).
//!
//! The file also carries project identity ([`ProjectMeta`]) — a stable root
//! `name` that most crate names derive from, plus a generated `id` used to
//! correlate CLI state across runs — and a schema [`version`](TrestleConfig::version).

mod buf_gen;
mod derive;
mod lower;
mod validate;

pub use buf_gen::{emit_buf_gen, merge_buf_gen};

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};

/// Current config schema version. Bumped on breaking schema changes so the
/// loader can detect (and eventually migrate) older shapes.
pub const CONFIG_VERSION: u32 = 1;

/// Top-level `trestle.yaml` document.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TrestleConfig {
    /// Schema version. See [`CONFIG_VERSION`].
    #[serde(default = "default_version")]
    pub version: u32,

    /// Project identity + metadata.
    pub project: ProjectMeta,

    /// Code-generation configuration.
    pub generate: GenerateConfig,

    /// OpenAPI enrichment configuration (independent of codegen). Passed through
    /// untouched — `trestle enrich-openapi` owns this section.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enrich_openapi: Option<crate::cli::enrich_openapi::FileEnrichOpenApiConfig>,
}

fn default_version() -> u32 {
    CONFIG_VERSION
}

/// Project identity and free-form metadata.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectMeta {
    /// The project's **root name** — most crate/binding names derive from this
    /// (see [`derive`]). Required.
    pub name: String,

    /// Stable project identifier, generated once on first write (see
    /// [`TrestleConfig::ensure_id`]) and never hand-edited. Used to correlate
    /// CLI state / telemetry across invocations.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,

    /// Optional human-readable description.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// The protobuf runtime the *generated* code consumes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProtoLib {
    /// prost-generated models (historical default).
    #[default]
    Prost,
    /// buffa-generated models. Required for Connect RPC and the WASM browser client.
    Buffa,
}

impl ProtoLib {
    /// Lower to the codegen crate's [`Runtime`](olai_codegen::Runtime).
    pub fn to_runtime(self) -> olai_codegen::Runtime {
        match self {
            ProtoLib::Prost => olai_codegen::Runtime::Prost,
            ProtoLib::Buffa => olai_codegen::Runtime::Buffa,
        }
    }
}

/// How JSON field names are serialized for [`ProtoLib::Buffa`] models.
///
/// buffa emits per-field `#[serde(rename = "camelCase", alias = "snake_case")]`,
/// so by default (`Json`) it serializes lowerCamelCase field names per the proto3
/// JSON spec while still accepting snake_case on read. Some REST APIs — notably
/// Unity Catalog — require snake_case *on the wire*. Setting `Proto` post-processes
/// the buffa output to swap the `rename`/`alias` values so serialization emits
/// snake_case (still accepting camelCase on read).
///
/// No effect under [`ProtoLib::Prost`]: the prost-serde plugin controls casing via
/// its own `preserve_proto_field_names` buf option.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JsonFieldNames {
    /// lowerCamelCase field names (buffa's native proto3-JSON default).
    #[default]
    Json,
    /// snake_case (proto) field names — required for Unity Catalog wire-compat.
    Proto,
}

impl JsonFieldNames {
    /// Lower to the codegen crate's [`JsonFieldNames`](olai_codegen::postprocess::JsonFieldNames).
    pub fn lower(self) -> olai_codegen::postprocess::JsonFieldNames {
        match self {
            JsonFieldNames::Json => olai_codegen::postprocess::JsonFieldNames::Json,
            JsonFieldNames::Proto => olai_codegen::postprocess::JsonFieldNames::Proto,
        }
    }
}

/// How 64-bit integers (`int64`, `uint64` and their variants) are written in JSON, for
/// [`ProtoLib::Buffa`] models.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JsonInt64 {
    /// Quoted decimal strings, per the proto3 JSON spec (buffa's default).
    #[default]
    String,
    /// JSON numbers, as most REST APIs send them. Reading still accepts strings.
    Number,
}

/// Code-generation configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GenerateConfig {
    /// Protobuf runtime the generated code consumes.
    #[serde(default)]
    pub proto_lib: ProtoLib,

    /// How JSON field names are serialized (buffa only). Defaults to `json`
    /// (lowerCamelCase); set `proto` for snake_case wire-compat (e.g. Unity Catalog).
    #[serde(default)]
    pub json_field_names: JsonFieldNames,

    /// Per-package overrides of `json_field_names`, keyed by proto package (e.g. a camelCase
    /// package in a snake_case project). Buffa only.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub json_field_names_by_package: BTreeMap<String, JsonFieldNames>,

    /// How 64-bit integers are written in JSON (buffa only): `string` (default) or `number`.
    #[serde(default)]
    pub json_int64: JsonInt64,

    /// Path to the compiled `FileDescriptorSet` — the foundational codegen input.
    /// Defaults to `api.bin`.
    #[serde(default = "default_descriptors")]
    pub descriptors: String,

    /// Which servers to emit.
    #[serde(default)]
    pub servers: Servers,

    /// Which clients to emit.
    #[serde(default)]
    pub clients: Clients,

    /// Shared TS/JS binding identity (used by `clients.node.ts` + `clients.node.wasm`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bindings: Option<Bindings>,

    /// Generated model layout.
    pub models: Models,

    /// Server-side codegen knobs.
    #[serde(default)]
    pub server: Server,
}

fn default_descriptors() -> String {
    "api.bin".to_string()
}

/// Which servers to emit.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Servers {
    /// Emit Axum REST handlers (via olai-codegen).
    #[serde(default)]
    pub rest: bool,
    /// Emit the Connect RPC facade (via buf plugins). Requires buffa.
    #[serde(default)]
    pub connect: bool,
}

/// Which clients to emit. Each field, when present, requests that client.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Clients {
    /// Rust client (olai-codegen).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rust: Option<RustClient>,
    /// Python (PyO3) client.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub python: Option<PythonClient>,
    /// Node.js clients (NAPI / TypeScript / WASM browser).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<NodeClient>,
}

/// The HTTP transport a generated Rust client stores and calls.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Transport {
    /// `olai_http::CloudClient` — cloud/server transport (default).
    #[default]
    Cloud,
    /// `olai_http_wasm::WasmClient` — browser-buildable transport. Requires buffa.
    Wasm,
    /// A generated plain `reqwest` transport (`codegen/transport.rs`) with an optional bearer
    /// token; builds for native and `wasm32`.
    Reqwest,
}

/// Wire protocol a generated Rust client speaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClientProtocol {
    /// HTTP/JSON, routed from `google.api.http` annotations (default).
    #[default]
    Rest,
    /// ConnectRPC, layered over the connect-rust generated service client.
    Connect,
}

/// The wire protocol of a Connect client: what the server speaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConnectProtocol {
    /// The Connect protocol.
    #[default]
    Connect,
    /// gRPC (over HTTP/2).
    Grpc,
    /// gRPC-Web.
    GrpcWeb,
}

fn is_default<T: Default + PartialEq>(value: &T) -> bool {
    *value == T::default()
}

/// Rust client config.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RustClient {
    /// Client crate `src` root. The generated client lands in the `codegen/`
    /// subdirectory beneath it.
    pub output: String,
    /// HTTP transport selector. Ignored if `transport_type_path` is set, or when
    /// `protocols` is `connect`-only (Connect dispatch owns its own transport).
    #[serde(default)]
    pub transport: Transport,
    /// Fully-qualified custom transport type path; overrides `transport`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transport_type_path: Option<String>,
    /// Emit a dual-transport client: a `cfg`-gated `Transport` alias resolving to
    /// `olai_http::CloudClient` on native and `olai_http_wasm::WasmClient` on
    /// `wasm32`, so the same client crate builds for both targets. This is the
    /// transport-alias half of WASM support *without* the `#[wasm_bindgen]` JS
    /// bindings — those are still emitted only when a `node.wasm` output is
    /// configured. Requires the `buffa` proto runtime.
    #[serde(default)]
    pub dual_transport: bool,
    /// Which wire protocol layer(s) the generated client speaks. Defaults to `["rest"]`. List both
    /// (`["rest", "connect"]`) to emit a REST client and a ConnectRPC client side by side.
    #[serde(default = "default_protocols")]
    pub protocols: Vec<ClientProtocol>,
    /// Import path of the connect-rust generated client module (e.g.
    /// `"my_proto::connect_gen::my::pkg::v1"`). Required when `protocols` includes `connect`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connect_client_path: Option<String>,
    /// Which protocol's clients the aggregate root client, and so the language bindings, are
    /// built on. Defaults to `rest` when `protocols` has it, else `connect`. With `connect`,
    /// only the Python bindings are supported, over the `cloud` transport.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aggregate_protocol: Option<ClientProtocol>,
    /// The wire protocol of the Connect aggregate root client: `connect` (default), `grpc` for
    /// a gRPC server, or `grpc_web`.
    #[serde(default, skip_serializing_if = "is_default")]
    pub connect_protocol: ConnectProtocol,
    /// An unknown enum name in a response becomes the zero value instead of failing. Buffa only.
    #[serde(default)]
    pub ignore_unknown_enum_values: bool,
    /// Generate the client error module (`codegen/error.rs`). Without it, the crate supplies
    /// `crate::error::parse_error_response`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_module: Option<ErrorModule>,
    /// RPCs (`package.Service.Method`) whose request body is sent form-encoded.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub form_encoded_methods: Vec<String>,
    /// RPCs (`package.Service.Method`) whose request body keeps the path fields.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub path_fields_in_body_methods: Vec<String>,
    /// The `User-Agent` product of the client (`<product>/<client crate version>`), with the
    /// `reqwest` or `cloud` transport.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_agent: Option<String>,
    /// Gate each service behind a cargo feature named after its model package
    /// (`my.catalogs.v1` → `catalogs`). The client crate declares the features.
    #[serde(default)]
    pub resource_features: bool,
    /// Give each resource-less service a client of its own on the aggregate root client
    /// (`client.<service>().<method>(…)`), instead of putting the methods of all of them on
    /// the root client. For an API whose services share method names.
    #[serde(default)]
    pub service_clients: bool,
    /// Which request fields are required arguments of a client method: `implicit` (those marked
    /// `REQUIRED`, and every plain scalar and enum field) or `annotated` (only those marked
    /// `REQUIRED`: for protos without `google.api.field_behavior`).
    #[serde(default, skip_serializing_if = "is_default")]
    pub required_fields: RequiredFields,
    /// Implement the server handler traits for the per-service clients.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handler_impls: Option<RustClientHandlerImpls>,
}

/// `impl <Handler> for <ServiceClient>` per service (`clients.rust.handler_impls`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RustClientHandlerImpls {
    /// The crate with the handler traits, as the client crate names it. A service's trait is
    /// `<crate>::<service base path>::<Handler>`, the result type `<crate>::Result`.
    #[serde(rename = "crate")]
    pub crate_path: String,
    /// The client crate feature that enables the impls.
    pub feature: String,
    /// Services (by base path, e.g. `temporary_credentials`) whose impl the crate writes by hand.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skip: Vec<String>,
}

/// The JSON error body that the generated error module reads.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ErrorModule {
    /// Key of the error code; its lowerCamelCase form is also read.
    #[serde(default = "default_code_field")]
    pub code_field: String,
    /// Key of the message.
    #[serde(default = "default_message_field")]
    pub message_field: String,
    /// Key of the details array, or `null`.
    #[serde(default = "default_details_field")]
    pub details_field: Option<String>,
    /// Fully-qualified proto enum of the error codes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code_enum: Option<String>,
    /// More keys of the code, tried in order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub more_code_fields: Vec<String>,
    /// More keys of the message, tried in order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub more_message_fields: Vec<String>,
    /// Keys under which some answers nest the error object (`{"error": {...}}`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub envelope_fields: Vec<String>,
}

impl Default for ErrorModule {
    fn default() -> Self {
        Self {
            code_field: default_code_field(),
            message_field: default_message_field(),
            details_field: default_details_field(),
            code_enum: None,
            more_code_fields: Vec::new(),
            more_message_fields: Vec::new(),
            envelope_fields: Vec::new(),
        }
    }
}

fn default_code_field() -> String {
    "error_code".to_string()
}

fn default_message_field() -> String {
    "message".to_string()
}

fn default_details_field() -> Option<String> {
    Some("details".to_string())
}

fn default_protocols() -> Vec<ClientProtocol> {
    vec![ClientProtocol::Rest]
}

/// Python (PyO3) client config.
///
/// The generated API is frozen model classes with a Python-style `repr`, keyword constructors on
/// the input models, `enum.StrEnum` enums (Python 3.11+) in `<package>/_enums.py`, a declarative
/// `#[pymodule]` that PyO3's introspection writes the `.pyi` from, a Tokio runtime that the
/// methods block on, and PyO3 exception classes for the client errors, which need
/// `clients.rust.error_module`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PythonClient {
    /// Python client crate `src` root. The generated client lands in the
    /// `codegen/` subdirectory beneath it.
    pub output: String,
    /// Fully-qualified Python error type. Required.
    pub error_type: String,
    /// Fully-qualified Python result type. Required.
    pub result_type: String,
    /// The pure-Python package that gets `_enums.py` and the `public_modules`. Required.
    pub package: PythonPackage,
    /// The extension module (e.g. `my_pkg._core`); classes go in `<module>.<service>`.
    /// Required.
    pub module: String,
    /// Shape of the generated Python API. Every option is off by default.
    #[serde(default)]
    pub options: PythonOptions,
}

/// Shape of the generated Python API (see `olai_codegen::PythonOptions`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PythonOptions {
    /// Every client method also gets an `_async` twin that returns an `asyncio.Future`.
    #[serde(default)]
    pub async_methods: bool,
    /// Optional parameters are keyword-only.
    #[serde(default)]
    pub keyword_only: bool,
    /// A public module `<package>/<service>.py` per submodule of `module`, re-exporting its
    /// classes and enums.
    #[serde(default)]
    pub public_modules: bool,
    /// The `User-Agent` product of the Python client (`<product>/<binding crate version>`).
    /// Needs the `reqwest` or `cloud` transport.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_agent: Option<String>,
    /// Hand-written classes and functions of the binding crate (Rust paths) that the
    /// extension module also exports.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exports: Vec<String>,
    /// The Rust path of an
    /// `async fn(&Url) -> olai_http::Result<Option<Arc<dyn olai_http::RequestSigner>>>` that
    /// the Python client calls for its signer when it gets neither `token` nor
    /// `token_provider`. Needs the `cloud` transport.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_signer: Option<String>,
    /// The Rust paths of hand-written `#[pymodule]` modules of the binding crate, such as
    /// `crate::identity::identity`, exported as submodules of `module` under their last
    /// segment.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub submodules: Vec<String>,
    /// The Python submodule of a proto package, by package (`api: models`). The default is the
    /// package's segment before the version, else its last.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub module_names: BTreeMap<String, String>,
    /// The messages that Python sees as a plain value and not as a class, by message: a
    /// message that only wraps a scalar, such as the Kubernetes `Quantity`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub value_types: BTreeMap<String, ValueType>,
}

/// A message that Python sees as the value of one of its scalar fields.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ValueType {
    /// The scalar fields that hold the value: a `str` for one string field, `int | str` for
    /// an integer field and a string field.
    pub fields: Vec<String>,
    /// The integer field that says which of `fields` holds the value, by its position in
    /// the list.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tag: Option<String>,
}

/// The pure-Python package of the generated files.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PythonPackage {
    /// Directory of the package (e.g. `python/my_pkg`).
    pub dir: String,
    /// Import name of the package (e.g. `my_pkg`).
    pub name: String,
}

/// Node.js client config (NAPI / TypeScript / WASM browser variants).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NodeClient {
    /// NAPI-RS native bindings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub napi: Option<NapiBindings>,
    /// NAPI TypeScript client.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ts: Option<TsBindings>,
    /// WASM `#[wasm_bindgen]` browser bindings + `client.d.ts`. Requires buffa.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wasm: Option<WasmBindings>,
}

/// NAPI-RS native binding config.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NapiBindings {
    /// NAPI crate `src` root. Generated bindings land in the `codegen/`
    /// subdirectory beneath it.
    pub output: String,
    /// Fully-qualified error extension trait. Required.
    pub error_ext_trait: String,
}

/// NAPI TypeScript client config.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TsBindings {
    /// TypeScript client `src` root. The generated client lands in the `codegen/`
    /// subdirectory beneath it.
    pub output: String,
}

/// WASM browser binding config.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WasmBindings {
    /// Client crate `src` root. The generated `#[wasm_bindgen]` bindings land in
    /// the `wasm/` subdirectory beneath it.
    pub output: String,
}

/// Shared TS/JS binding identity. Derived from [`ProjectMeta::name`] when unset
/// (see [`derive`]).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Bindings {
    /// Aggregate client class name (`<Pascal>Client`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aggregate_client_name: Option<String>,
    /// Client crate name (`<kebab>-client`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_crate_name: Option<String>,
    /// JS/TS error base class.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_base_class: Option<String>,
    /// JS/TS error-code prefix (`<SCREAMING_SNAKE>_`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_code_prefix: Option<String>,
}

/// Generated model layout.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Models {
    /// Models module directory (e.g. `crates/common/src/models`). Trestle writes
    /// the generated tree into the fixed `_gen` subdirectory beneath this, and the
    /// buf proto plugin co-locates the compiled model files there too. The
    /// hand-owned `<dir>/mod.rs` re-exports `_gen`.
    pub dir: String,
    /// Models crate name. Derived from project name (`<snake>_common`) when unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub crate_name: Option<String>,
    /// External model import path template (`{service}`/`{version}` placeholders).
    /// Derived from `crate_name` when unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path_template: Option<String>,
    /// Crate-local model import path template. Defaults to
    /// `crate::models::{service}::{version}`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path_crate_template: Option<String>,
    /// The module tree of the generated models `mod.rs`: `service` (a module per package with
    /// a service, named by its last two segments) or `package` (a module per package segment,
    /// for every package the services' messages refer to).
    #[serde(default, skip_serializing_if = "is_default")]
    pub layout: ModelsLayout,
    /// The buffa models are generated with `idiomatic_field_names=true` (buffa 0.9 or later),
    /// which names a field `errorIfMissing` of a proto `error_if_missing`. It says how the
    /// models were made: the `buf.gen.yaml` that trestle writes pins plugins without the option,
    /// so it goes with a template of your own.
    #[serde(default, skip_serializing_if = "is_default")]
    pub idiomatic_field_names: bool,
}

/// Which request fields are required arguments of a client method.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequiredFields {
    /// The fields marked `REQUIRED`, and every scalar and enum field without presence.
    #[default]
    Implicit,
    /// Only the fields marked `REQUIRED`.
    Annotated,
}

/// The module tree of the generated models `mod.rs`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelsLayout {
    /// `my.catalogs.v1` → `catalogs::v1`, for the packages with a service.
    #[default]
    Service,
    /// `k8s.io.api.core.v1` → `k8s::io::api::core::v1`, for every package in use.
    Package,
}

/// Fixed subdirectory name for the generated model tree (under [`Models::dir`]).
/// Hidden-dir convention, not user-configurable.
pub(crate) const MODELS_GEN_SUBDIR: &str = "_gen";

/// Server-side codegen knobs.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Server {
    /// Server crate `src` root (required when `servers.rest` is set). Generated
    /// handler traits + routes land in the `codegen/` subdirectory beneath it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
    /// Request context type path. Defaults to `crate::api::RequestContext`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_type: Option<String>,
    /// Result alias path. Defaults to `crate::Result`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_type: Option<String>,
    /// Emit the `Resource` / `ObjectLabel` enums.
    #[serde(default)]
    pub resource_enum: bool,
    /// Emit `olai_store::Label` integration.
    #[serde(default)]
    pub store_integration: bool,
    /// Emit `TryFrom<Resource>` conversions + `qualified_name()`.
    #[serde(default)]
    pub object_conversions: bool,
    /// Emit resource-scoped clients in addition to per-service clients.
    #[serde(default)]
    pub resource_clients: bool,
    /// Fully-qualified error type path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_type_path: Option<String>,
    /// Resource store crate name. Defaults to `olai_store`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource_store_crate_name: Option<String>,
    /// Emit the authorization vocabulary: an `Operation` per RPC, `Authorizable` per request,
    /// and the Cedar actions (`codegen/authz.cedarschema`). Needs `resource_enum`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authz: Option<ServerAuthz>,
}

/// The authorization vocabulary (`generate.server.authz`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServerAuthz {
    /// Where the generated `codegen/authz.rs` is mounted. Defaults to `crate::codegen::authz`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub module_path: Option<String>,
    /// Path of the `ObjectLabel` enum. Defaults to `<models root>::ObjectLabel`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label_type: Option<String>,
    /// The cargo feature the generated `authz` modules are mounted behind, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub feature: Option<String>,
    /// The Cedar actions.
    pub cedar: CedarActions,
}

/// The Cedar actions of [`ServerAuthz`].
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CedarActions {
    /// The namespace of the actions and of the resource entity types.
    pub namespace: String,
    /// The principal types every action applies to (e.g. `Accounts::User`).
    pub principals: Vec<String>,
    /// The context type of every action, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<String>,
    /// The entity type of the service root (the resource of e.g. a top-level list).
    pub root: String,
}

impl TrestleConfig {
    /// Load and parse a `trestle.yaml`, rejecting unknown future schema versions.
    pub fn load(path: &Path) -> Result<Self> {
        let text = fs::read_to_string(path).map_err(|e| Error::io_at(path, e))?;
        let cfg: TrestleConfig =
            serde_yaml::from_str(&text).map_err(|e| Error::yaml_at(path, e))?;
        if cfg.version > CONFIG_VERSION {
            return Err(Error::other(format!(
                "trestle.yaml declares version {} but this CLI only understands up to {}; \
                 upgrade trestle",
                cfg.version, CONFIG_VERSION
            )));
        }
        Ok(cfg)
    }

    /// Generate [`ProjectMeta::id`] iff absent. Only the write path calls this —
    /// `generate` never mutates the file.
    pub fn ensure_id(&mut self) {
        if self.project.id.is_none() {
            self.project.id = Some(uuid::Uuid::new_v4().to_string());
        }
    }

    /// Serialize to `path`. Refuses to overwrite an existing file unless `force`.
    pub fn write(&self, path: &Path, force: bool) -> Result<()> {
        if path.exists() && !force {
            return Err(Error::other(format!(
                "{} already exists (use --force to overwrite)",
                path.display()
            )));
        }
        let body = serde_yaml::to_string(self).map_err(Error::PlainYaml)?;
        let doc = format!(
            "# Trestle project config. Generated/edited by `trestle config`.\n\
             # `trestle generate -c trestle.yaml` reads this; `buf.gen.yaml` is derived from it.\n\n\
             {body}"
        );
        fs::write(path, doc).map_err(|e| Error::io_at(path, e))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn minimal_yaml() -> &'static str {
        "version: 1\n\
         project:\n  name: demo\n\
         generate:\n  models:\n    dir: crates/common/src/models\n"
    }

    #[test]
    fn parses_minimal_and_applies_defaults() {
        let cfg: TrestleConfig = serde_yaml::from_str(minimal_yaml()).unwrap();
        assert_eq!(cfg.version, 1);
        assert_eq!(cfg.project.name, "demo");
        assert_eq!(cfg.generate.descriptors, "api.bin");
        assert_eq!(cfg.generate.proto_lib, ProtoLib::Prost);
        assert_eq!(cfg.generate.models.dir, "crates/common/src/models");
        assert!(!cfg.generate.servers.rest);
    }

    /// Only a config with a REST server generates the Axum extractors (`common`); a client-only
    /// config gets the models and the client, not server-side code (#390).
    #[test]
    fn extractors_follow_the_server_output() {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path().display();
        let client_only = format!(
            "version: 1\nproject:\n  name: demo\n\
             generate:\n  models:\n    dir: {root}/common/src/models\n  \
             clients:\n    rust:\n      output: {root}/client/src\n"
        );
        let mut cfg: TrestleConfig = serde_yaml::from_str(&client_only).unwrap();
        cfg.derive_defaults();
        let output = cfg.to_codegen_config().unwrap().output;
        assert!(output.server.is_none() && output.client.is_some());
        assert_eq!(output.common, None);

        let with_server = format!(
            "{client_only}  servers:\n    rest: true\n  server:\n    output: {root}/server/src\n"
        );
        let mut cfg: TrestleConfig = serde_yaml::from_str(&with_server).unwrap();
        cfg.derive_defaults();
        let output = cfg.to_codegen_config().unwrap().output;
        assert!(output.server.is_some());
        assert!(
            output
                .common
                .as_deref()
                .is_some_and(|p| p.ends_with("common/src/models/_gen")),
            "{:?}",
            output.common
        );
    }

    #[test]
    fn rust_client_features_and_handler_impls_parse() {
        let yaml = format!(
            "{}  clients:\n    rust:\n      output: crates/client/src\n      \
             resource_features: true\n      handler_impls:\n        crate: demo_handlers\n        \
             feature: handlers\n        skip: [credentials]\n",
            minimal_yaml()
        );
        let cfg: TrestleConfig = serde_yaml::from_str(&yaml).unwrap();
        let rust = cfg.generate.clients.rust.unwrap();
        assert!(rust.resource_features);
        let impls = rust.handler_impls.unwrap();
        assert_eq!(impls.crate_path, "demo_handlers");
        assert_eq!(impls.feature, "handlers");
        assert_eq!(impls.skip, ["credentials"]);

        let mut lowered: TrestleConfig = serde_yaml::from_str(&yaml).unwrap();
        lowered.derive_defaults();
        let rest = lowered.to_codegen_config().unwrap().rest_client;
        assert!(rest.resource_features);
        assert_eq!(
            rest.handler_impls,
            Some(olai_codegen::ClientHandlerImpls {
                crate_path: "demo_handlers".into(),
                feature: "handlers".into(),
                skip: vec!["credentials".into()],
            })
        );

        // Both default off.
        let cfg: TrestleConfig = serde_yaml::from_str(&format!(
            "{}  clients:\n    rust:\n      output: crates/client/src\n",
            minimal_yaml()
        ))
        .unwrap();
        let rust = cfg.generate.clients.rust.unwrap();
        assert!(!rust.resource_features && rust.handler_impls.is_none());
    }

    #[test]
    fn server_authz_parses_and_lowers() {
        let yaml = format!(
            "{}  server:\n    resource_enum: true\n    authz:\n      module_path: crate::authz\n      \
             feature: authz\n      cedar:\n        namespace: Demo\n        principals: [Accounts::User]\n        \
             root: Service\n",
            minimal_yaml()
        );
        let mut cfg: TrestleConfig = serde_yaml::from_str(&yaml).unwrap();
        cfg.derive_defaults();
        let authz = cfg.to_codegen_config().unwrap().authz.unwrap();
        assert_eq!(
            authz,
            olai_codegen::AuthzConfig {
                module_path: "crate::authz".into(),
                label_type_path: None,
                cedar_namespace: "Demo".into(),
                principal_types: vec!["Accounts::User".into()],
                context_type: None,
                root_entity: "Service".into(),
                feature: Some("authz".into()),
            }
        );

        // The module path defaults; no `authz` emits none.
        let yaml = format!(
            "{}  server:\n    authz:\n      cedar:\n        namespace: Demo\n        \
             principals: [Accounts::User]\n        root: Service\n",
            minimal_yaml()
        );
        let mut cfg: TrestleConfig = serde_yaml::from_str(&yaml).unwrap();
        cfg.derive_defaults();
        let authz = cfg.to_codegen_config().unwrap().authz.unwrap();
        assert_eq!(authz.module_path, olai_codegen::DEFAULT_AUTHZ_MODULE_PATH);
        let mut cfg: TrestleConfig = serde_yaml::from_str(minimal_yaml()).unwrap();
        cfg.derive_defaults();
        assert!(cfg.to_codegen_config().unwrap().authz.is_none());
    }

    #[test]
    fn future_version_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("trestle.yaml");
        fs::write(
            &p,
            "version: 9999\nproject:\n  name: demo\ngenerate:\n  models:\n    dir: x\n",
        )
        .unwrap();
        assert!(TrestleConfig::load(&p).is_err());
    }

    #[test]
    fn ensure_id_is_idempotent() {
        let mut cfg: TrestleConfig = serde_yaml::from_str(minimal_yaml()).unwrap();
        assert!(cfg.project.id.is_none());
        cfg.ensure_id();
        let id = cfg.project.id.clone().unwrap();
        assert!(uuid::Uuid::parse_str(&id).is_ok());
        cfg.ensure_id();
        assert_eq!(cfg.project.id.as_deref(), Some(id.as_str()));
    }

    #[test]
    fn parses_rest_client_and_python_options() {
        let yaml = "version: 1\n\
             project:\n  name: demo\n\
             generate:\n\
             \x20 proto_lib: buffa\n\
             \x20 json_field_names: proto\n\
             \x20 json_field_names_by_package:\n\
             \x20   demo.scim.v2: json\n\
             \x20 json_int64: number\n\
             \x20 models:\n    dir: crates/client/src/models\n\
             \x20 clients:\n\
             \x20   rust:\n\
             \x20     output: crates/client/src\n\
             \x20     transport: reqwest\n\
             \x20     ignore_unknown_enum_values: true\n\
             \x20     error_module:\n\
             \x20       code_enum: demo.v1.ErrorCode\n\
             \x20     form_encoded_methods: [demo.v1.TokenService.ExchangeToken]\n\
             \x20     path_fields_in_body_methods: [demo.v1.UserService.ReplaceUser]\n\
             \x20   python:\n\
             \x20     output: python/client/src\n\
             \x20     error_type: PyDemoError\n\
             \x20     result_type: PyDemoResult\n\
             \x20     package:\n\
             \x20       dir: python/client/demo\n\
             \x20       name: demo\n\
             \x20     module: demo._core\n\
             \x20     options:\n\
             \x20       public_modules: true\n\
             \x20       exports: [crate::extras::helper]\n";
        let mut cfg: TrestleConfig = serde_yaml::from_str(yaml).unwrap();
        let g = &cfg.generate;
        assert_eq!(g.json_int64, JsonInt64::Number);
        assert_eq!(
            g.json_field_names_by_package.get("demo.scim.v2"),
            Some(&JsonFieldNames::Json)
        );
        let rust = g.clients.rust.as_ref().unwrap();
        assert_eq!(rust.transport, Transport::Reqwest);
        assert!(rust.ignore_unknown_enum_values);
        let errors = rust.error_module.as_ref().unwrap();
        assert_eq!(errors.code_field, "error_code");
        assert_eq!(errors.details_field.as_deref(), Some("details"));
        assert_eq!(errors.code_enum.as_deref(), Some("demo.v1.ErrorCode"));
        assert_eq!(
            rust.path_fields_in_body_methods,
            ["demo.v1.UserService.ReplaceUser"]
        );
        let python = g.clients.python.as_ref().unwrap();
        assert_eq!(python.package.name, "demo");
        assert_eq!(python.module, "demo._core");
        assert!(python.options.public_modules);
        assert!(cfg.validate(false).is_ok());

        // The `clients.rust` knobs and the JSON settings reach the codegen config.
        cfg.derive_defaults();
        let lowered = cfg.to_codegen_config().unwrap();
        let rest = &lowered.rest_client;
        assert!(rest.json_int64_as_number && rest.ignore_unknown_enum_values);
        assert_eq!(
            rest.error_module.as_ref().unwrap().code_enum.as_deref(),
            Some("demo.v1.ErrorCode")
        );
        assert_eq!(
            rest.form_encoded_methods,
            ["demo.v1.TokenService.ExchangeToken"]
        );
        assert_eq!(
            rest.path_fields_in_body_methods,
            ["demo.v1.UserService.ReplaceUser"]
        );
        // Only the lowerCamelCase package sends lowerCamelCase query keys.
        assert_eq!(rest.json_query_packages, ["demo.scim.v2"]);
        assert_eq!(
            lowered.transport_type_path,
            olai_codegen::REQWEST_TRANSPORT_TYPE_PATH
        );
        let python = lowered.bindings.as_ref().unwrap().python.as_ref().unwrap();
        assert_eq!(python.exports, ["crate::extras::helper"]);

        // Without the client error module, the binding crate maps its client's errors.
        cfg.generate.clients.rust.as_mut().unwrap().error_module = None;
        assert!(cfg.validate(false).is_ok());
    }

    #[test]
    fn roundtrips_through_yaml() {
        let mut cfg: TrestleConfig = serde_yaml::from_str(minimal_yaml()).unwrap();
        cfg.derive_defaults();
        cfg.ensure_id();
        let body = serde_yaml::to_string(&cfg).unwrap();
        let back: TrestleConfig = serde_yaml::from_str(&body).unwrap();
        assert_eq!(back.project.id, cfg.project.id);
        assert_eq!(
            back.generate.models.crate_name.as_deref(),
            Some("demo_common")
        );
    }
}
