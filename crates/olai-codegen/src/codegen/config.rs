//! Configuration types for code generation.
//!
//! Split out of [`super`] so the parent module focuses on generation orchestration.
//! Re-exported from [`super`] (and `crate`) so the public API path is unchanged.

use std::path::PathBuf;

use crate::error::{Error, Result};

/// Wire protocol a *generated* client speaks.
///
/// A single client layer. The set of layers to emit is [`ClientProtocols`]; a server that exposes
/// both REST and ConnectRPC for the same proto can emit both from one generation run.
///
/// - [`ClientProtocol::Rest`]: the HTTP/JSON low-level client (the `client` module) plus fluent
///   builders. Methods are routed from `google.api.http`; a method without an annotation has no
///   route and is skipped by the REST emitter.
/// - [`ClientProtocol::Connect`]: fluent builders over the **connect-rust** (BSR plugin) generated
///   `{Service}Client<T>`, dispatched via [`connectrpc`](https://docs.rs/connectrpc). No
///   `google.api.http` annotation is required — the whole request message is the body, and
///   required-vs-optional partitioning comes purely from `google.api.field_behavior`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ClientProtocol {
    /// HTTP/JSON client routed from `google.api.http` (the historical default).
    #[default]
    Rest,
    /// ConnectRPC client layered over the connect-rust generated service client.
    Connect,
}

impl ClientProtocol {
    /// The convention subdirectory name for this protocol's client when both are emitted side by
    /// side (`<service>/rest/`, `<service>/connect/`).
    pub(crate) fn subdir(self) -> &'static str {
        match self {
            ClientProtocol::Rest => "rest",
            ClientProtocol::Connect => "connect",
        }
    }
}

/// Which client protocol layer(s) to emit.
///
/// Analysis is protocol-agnostic (REST analysis is a superset of what ConnectRPC needs), so this is
/// purely an *emit-time* selection. Emitting both is supported: a server fronting the same proto
/// over REST and ConnectRPC can hand out either client.
///
/// File layout:
/// - exactly one protocol: emitted **flat** under `<service>/` (`<service>/client.rs`,
///   `<service>/builders.rs`) — unchanged from single-protocol output.
/// - both: each protocol gets its own convention subdir (`<service>/rest/`, `<service>/connect/`),
///   re-exported from `<service>/mod.rs`.
///
/// Defaults to REST only, so existing output is unchanged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClientProtocols {
    /// Emit the REST (HTTP/JSON) client.
    pub rest: bool,
    /// Emit the ConnectRPC client.
    pub connect: bool,
}

impl Default for ClientProtocols {
    fn default() -> Self {
        Self {
            rest: true,
            connect: false,
        }
    }
}

impl ClientProtocols {
    /// Whether more than one protocol is selected (drives the subdir-vs-flat layout decision).
    pub(crate) fn is_multi(self) -> bool {
        self.rest && self.connect
    }

    /// The selected protocols, in deterministic order (REST before Connect).
    pub(crate) fn selected(self) -> Vec<ClientProtocol> {
        let mut v = Vec::new();
        if self.rest {
            v.push(ClientProtocol::Rest);
        }
        if self.connect {
            v.push(ClientProtocol::Connect);
        }
        v
    }
}

/// Protobuf runtime that the *generated* code is expected to consume.
///
/// This selects the ABI that emitted clients, handlers, and builders are shaped for —
/// i.e. how generated code reads and writes the consuming project's model types. It does
/// **not** affect how `olai-codegen` itself parses descriptors.
///
/// - [`Runtime::Prost`] (default): models are [prost](https://docs.rs/prost)-generated —
///   open enums are bare `i32`, singular message fields are `Option<Box<T>>`.
/// - [`Runtime::Buffa`]: models are [buffa](https://github.com/anthropics/buffa)-generated —
///   open enums are `EnumValue<E>`, singular message fields are `MessageField<T>`, and the
///   runtime provides native serde JSON (no separate `pbjson` layer).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Runtime {
    /// prost-generated models (the historical default).
    #[default]
    Prost,
    /// buffa-generated models.
    Buffa,
}

/// Validated model import path derived from a `{service}` template string.
///
/// Constructed once from [`CodeGenConfig`] template fields. `resolve` performs the
/// `{service}` substitution and parses the result as a [`syn::Path`], catching
/// malformed templates at construction time rather than at code-generation time.
#[derive(Debug, Clone)]
pub struct ModelsPath {
    template: String,
}

impl ModelsPath {
    /// Build a `ModelsPath` from a template string containing `{service}` and,
    /// optionally, `{version}`.
    ///
    /// Performs a test substitution at construction to validate the template.
    pub fn new(template: &str) -> Result<Self> {
        let test = template
            .replace("{service}", "test")
            .replace("{version}", "v1");
        syn::parse_str::<syn::Path>(&test).map_err(|e| Error::InvalidModelsPathTemplate {
            template: template.to_string(),
            source: e,
        })?;
        Ok(Self::from_template(template))
    }

    /// Wrap a template without the construction-time validation done by [`ModelsPath::new`].
    ///
    /// For callers that already validated the template (e.g. `generate_code` validates both
    /// templates up front, so per-service handlers needn't re-parse on every `models_path()`
    /// call). `resolve`/`try_resolve` still parse the final substituted path.
    pub(crate) fn from_template(template: &str) -> Self {
        Self {
            template: template.to_string(),
        }
    }

    /// Replace `{service}` with `service` and return the parsed [`syn::Path`], erroring if the
    /// substitution does not parse.
    ///
    /// `new` only proves the template parses for the literal `test`; a real service segment that
    /// isn't a valid path component (leading digit, hyphen, reserved word) can still fail here.
    /// Call this once per service up front (see [`ModelsPath::validate_for`]) so failures surface
    /// as a clean [`Error::InvalidModelsPathTemplate`] before generation rather than panicking.
    pub fn try_resolve(&self, service: &str, version: &str) -> Result<syn::Path> {
        let path = self.substitute(service, version);
        syn::parse_str(&path).map_err(|source| Error::InvalidModelsPathTemplate {
            template: path,
            source,
        })
    }

    /// The template prefix before `{service}`, without the trailing `::` (`crate::models` for
    /// `crate::models::{service}::v1`). `None` when there is none.
    pub(crate) fn root(&self) -> Option<&str> {
        let (prefix, _) = self.template.split_once("{service}")?;
        let root = prefix.trim_end_matches(':');
        (!root.is_empty()).then_some(root)
    }

    /// Validate that `service` substitutes into a parseable path. Used up front, per service.
    ///
    /// Validates against the conventional `v1` version; the actual version segment is a plain
    /// path component derived from the proto package, so it cannot make a `{service}`-valid
    /// template fail to parse.
    pub fn validate_for(&self, service: &str) -> Result<()> {
        self.try_resolve(service, "v1").map(|_| ())
    }

    /// Replace `{service}`/`{version}` and return the parsed [`syn::Path`].
    ///
    /// # Panics
    ///
    /// Panics if the substituted path doesn't parse. Generation validates every service segment
    /// up front via [`ModelsPath::validate_for`], so this is unreachable on the generation path;
    /// prefer [`ModelsPath::try_resolve`] anywhere that hasn't already validated.
    pub fn resolve(&self, service: &str, version: &str) -> syn::Path {
        let path = self.substitute(service, version);
        syn::parse_str(&path)
            .unwrap_or_else(|e| panic!("Invalid models path `{path}` after substitution: {e}"))
    }

    /// Substitute the `{service}` and `{version}` placeholders. A template without `{version}`
    /// is left as-is for that placeholder, preserving any literal version it already encodes.
    fn substitute(&self, service: &str, version: &str) -> String {
        self.template
            .replace("{service}", service)
            .replace("{version}", version)
    }
}

impl BindingsConfig {
    /// [`client_crate_name`](Self::client_crate_name) as Rust code names the crate: a package
    /// name such as `my-service-client` is `my_service_client` there.
    pub(crate) fn client_crate_ident(&self) -> proc_macro2::Ident {
        quote::format_ident!("{}", self.client_crate_name.replace('-', "_"))
    }
}

/// The wire protocol of a ConnectRPC client: what the server speaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ConnectProtocol {
    /// The Connect protocol (the default of connect-rust).
    #[default]
    Connect,
    /// gRPC, for a gRPC server. Needs HTTP/2.
    Grpc,
    /// gRPC-Web.
    GrpcWeb,
}

/// Options of the generated ConnectRPC client.
#[derive(Debug, Clone, Default)]
pub struct ConnectClientOptions {
    /// Build the aggregate root client, and so the language bindings, on the Connect clients
    /// when the REST clients are generated too. With the Connect protocol alone it always is.
    pub aggregate: bool,
    /// The wire protocol of the aggregate root client.
    pub protocol: ConnectProtocol,
}

/// Configuration for language-binding code generation (Python / Node.js).
#[derive(Debug, Clone)]
pub struct BindingsConfig {
    /// Name of the aggregate client struct (e.g. `"MyServiceClient"`).
    pub aggregate_client_name: String,
    /// Rust crate name used in `use` statements for the client crate
    /// (e.g. `"my_service_client"`).
    ///
    /// This must be set explicitly because the crate name may not match the
    /// snake_case form of `aggregate_client_name` (e.g. `"MyServiceClient"`
    /// snake_cases to `"my_service_client"`).
    pub client_crate_name: String,
    /// Fully-qualified Python error type (e.g. `"PyMyServiceError"`).
    pub py_error_type: String,
    /// Fully-qualified Python result alias (e.g. `"PyMyServiceResult"`).
    pub py_result_type: String,
    /// Name of the NAPI error extension trait (e.g. `"NapiErrorExt"`).
    pub napi_error_ext_trait: String,
    /// Base class name for TypeScript errors (e.g. `"MyServiceError"`).
    pub ts_error_base_class: String,
    /// Prefix used in native NAPI error messages (e.g. `"UC"`).
    pub ts_error_code_prefix: String,
    /// The Python API. Required with the `python` output; see [`PythonOptions`].
    pub python: Option<PythonOptions>,
}

/// Shape of the generated Python (PyO3) API.
///
/// The model classes are frozen, `eq`, with a Python-style `repr`, and only the models that a
/// request takes get a keyword constructor. Enums are `enum.StrEnum` classes (Python 3.11+) in
/// `<package>/_enums.py`, without the zero `*_UNSPECIFIED` member. The extension module is a
/// declarative `#[pymodule]` with the proto comments as docs, so PyO3's introspection
/// (`experimental-inspect`) writes the `.pyi`. The methods block on the Tokio runtime of the
/// generated `codegen/runtime.rs` (needs `tokio`), which the module also installs for the
/// `_async` methods. Client errors raise the PyO3 exception classes of the generated
/// `codegen/error.rs`, which read them through its `ApiErrorAnswer` trait: implemented there for
/// the error of [`RestClientOptions::error_module`], else by the binding crate.
#[derive(Debug, Clone)]
pub struct PythonOptions {
    /// The pure-Python package that gets `_enums.py` and the public modules.
    pub package: PyPackageConfig,
    /// Name of the base exception class (e.g. `MyServiceError`): the class with `message`,
    /// `code`, `status` and `details` that the subclasses per kind of HTTP error status extend.
    pub error_base_class: String,
    /// The extension module (e.g. `my_pkg._core`): the generated `#[pymodule]`. Classes of a
    /// package `a.<service>.v1` go in the submodule `<module>.<service>`, the root client and
    /// the exceptions in `<module>`.
    pub module: String,
    /// Every client method also gets a `<name>_async` twin returning an `asyncio.Future`. Needs
    /// `pyo3-async-runtimes` with `tokio-runtime`.
    pub async_methods: bool,
    /// Optional parameters are keyword-only; constructors take `REQUIRED` fields positionally.
    pub keyword_only: bool,
    /// Write `<package>/<service>.py` per submodule of [`module`](Self::module), re-exporting
    /// its classes and enums.
    pub public_modules: bool,
    /// The `User-Agent` product of the Python client (`<product>/<binding crate version>`).
    /// Needs the generated `reqwest` transport or `olai_http::CloudClient`.
    pub user_agent: Option<String>,
    /// Hand-written classes and functions of the binding crate (Rust paths, e.g.
    /// `crate::extras::PyHelper`) that the extension module also exports.
    pub exports: Vec<String>,
    /// The Rust path of an
    /// `async fn(&Url) -> olai_http::Result<Option<Arc<dyn olai_http::RequestSigner>>>` that the
    /// Python client calls for its signer when it gets neither `token` nor `token_provider`,
    /// such as one that reads the identity of the environment. Needs `olai_http::CloudClient`.
    pub default_signer: Option<String>,
    /// The Rust paths of hand-written `#[pymodule]` modules of the binding crate, such as
    /// `crate::identity::identity`, exported as submodules of [`module`](Self::module) under
    /// their last segment, so that they are in the stubs and in `sys.modules`.
    pub submodules: Vec<String>,
    /// The Python submodule of a proto package, by package (`api` → `models`), for the packages
    /// whose default is not wanted: the segment before the version, else the last
    /// (`my.catalogs.v1` → `catalogs`). Packages with the same name share a submodule.
    pub module_names: std::collections::BTreeMap<String, String>,
    /// The messages that Python sees as a plain value and not as a class, by message
    /// (`k8s.io.apimachinery.pkg.api.resource.Quantity`): a message that only wraps a scalar.
    pub value_types: std::collections::BTreeMap<String, ValueType>,
}

/// A message that Python sees as the value of one of its scalar fields (see
/// [`PythonOptions::value_types`]): a `str` for a message with one string field, `int | str`
/// for one that holds either.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ValueType {
    /// The scalar fields that hold the value. Python passes a value of the type of one of them,
    /// which sets the first field that takes it.
    pub fields: Vec<String>,
    /// The integer field that says which of [`fields`](Self::fields) holds the value, by its
    /// position in the list. Without one, the value read is the first field that is set.
    pub tag: Option<String>,
}

/// Where the generated pure-Python files go.
#[derive(Debug, Clone)]
pub struct PyPackageConfig {
    /// Directory of the Python package (e.g. `python/my_pkg`).
    pub dir: PathBuf,
    /// Import name of the package (e.g. `my_pkg`).
    pub name: String,
}

/// Configuration for code generation, including import paths and output directories.
///
/// Construct this struct directly and set the fields you need.
#[derive(Debug, Clone)]
pub struct CodeGenConfig {
    /// Fully-qualified path to the request context type used in handler methods.
    ///
    /// No library default; `trestle generate` uses `"crate::api::RequestContext"` unless
    /// `generate.server.context_type` is set.
    pub context_type_path: String,

    /// Fully-qualified path to the `Result` alias used in generated handler and client code.
    /// The clients use the `Result` of the generated error module instead when
    /// [`RestClientOptions::error_module`] is set.
    ///
    /// No library default; `trestle generate` uses `"crate::Result"` unless
    /// `generate.server.result_type` is set.
    pub result_type_path: String,

    /// Template for the external model import path. `{service}` is replaced with the service's
    /// base path (e.g. `"catalogs"`).
    ///
    /// Example: `"my_common::models::{service}::v1"`
    pub models_path_template: String,

    /// Template for crate-local model import path. `{service}` is replaced with the service's
    /// base path.
    ///
    /// Default: `"crate::models::{service}::v1"`
    pub models_path_crate_template: String,

    /// Output directory configuration.
    pub output: CodeGenOutput,

    /// When `true`, generate `labels.rs` with `Resource` / `ObjectLabel` enums derived
    /// from `google.api.resource` annotations. Requires `output.models` to be `Some`.
    ///
    /// Store-specific output (`Label` impl, `RESOURCE_DESCRIPTORS`) is only emitted when
    /// `generate_store_integration` is also `true`.
    pub generate_resource_enum: bool,

    /// When `true` (and `generate_resource_enum` is set), emit the `olai_store` integration
    /// code in `labels.rs`:
    /// - `impl olai_store::Label for ObjectLabel`
    /// - `pub static RESOURCE_DESCRIPTORS: &[olai_store::ResourceTypeDescriptor<ObjectLabel>]`
    ///
    /// Set to `false` for crates that use the enums without a store dependency.
    pub generate_store_integration: bool,

    /// Fully-qualified path to the `Error` type used in generated `TryFrom<Resource>` impls.
    ///
    /// E.g. `"crate::Error"`. When `None`, `TryFrom` impls are not generated.
    pub error_type_path: Option<String>,

    /// When `true` and `generate_resource_enum` is set, emit `TryFrom<Object>`/`TryFrom<T>`
    /// and `ResourceExt` impl blocks in `labels.rs` for all resource types that have an
    /// `IDENTIFIER`-annotated field, plus a `qualified_name()` inherent method on each
    /// resource type.
    pub generate_object_conversions: bool,

    /// Configuration for language-binding generation. Required when `output.python`,
    /// `output.node`, or `output.node_ts` is `Some`.
    pub bindings: Option<BindingsConfig>,

    /// Crate name for the resource store types used in generated `RESOURCE_DESCRIPTORS`.
    ///
    /// Default: `"olai_store"`
    pub resource_store_crate_name: String,

    /// Protobuf runtime the generated code is shaped for. See [`Runtime`].
    ///
    /// Defaults to [`Runtime::Prost`] for backward compatibility.
    pub runtime: Runtime,

    /// Fully-qualified path to the HTTP transport type that generated clients store and call.
    ///
    /// The transport must expose the surface generated client bodies use: per-verb builder
    /// methods (`get`/`post`/`patch`/`delete`/`put`) returning a request builder with
    /// `.json(..)`/`.query(..)`/`.send()`, whose response has `.status()`/`.bytes()`.
    /// [`olai_http::CloudClient`](https://docs.rs/olai-http) satisfies this.
    ///
    /// Defaults to `"olai_http::CloudClient"`, so native output is unchanged. A WASM/browser
    /// client points this at a lightweight reqwest-Fetch transport that has no `ring`/`tokio`
    /// dependency and lets the browser attach the session.
    pub transport_type_path: String,

    /// Force dual-transport client emission (the `cfg`-gated `CloudClient`/`WasmClient`
    /// `Transport` alias) even when no WASM `#[wasm_bindgen]` bindings output is
    /// configured. See [`dual_transport`](Self::dual_transport).
    ///
    /// Defaults to `false`. Setting `output.wasm` also turns dual-transport on;
    /// this flag exists so a project can build the same client crate for native
    /// and `wasm32` *without* pulling in the JS binding layer.
    pub dual_transport: bool,

    /// Which client protocol layer(s) to emit. See [`ClientProtocols`].
    ///
    /// Defaults to REST only, so existing HTTP/JSON output is unchanged.
    pub client_protocols: ClientProtocols,

    /// Import path of the **connect-rust** (BSR plugin) generated client module, used only when
    /// [`client_protocols`](Self::client_protocols) includes Connect.
    ///
    /// The generated Connect builder layer references the connect-rust client type as
    /// `<connect_client_path>::{Service}Client`. The path should resolve to the module that
    /// holds the per-service `{Service}Client<T>` structs (e.g.
    /// `"headwaters_proto::connect_gen::headwaters::read::v1"`).
    ///
    /// Required (non-`None`) whenever Connect is selected and client output is enabled; ignored for
    /// REST-only output.
    pub connect_client_path: Option<String>,

    /// Options of the ConnectRPC client. See [`ConnectClientOptions`].
    pub connect_client: ConnectClientOptions,

    /// The module tree of the models `mod.rs`. See [`ModelsLayout`].
    pub models_layout: ModelsLayout,

    /// Which request fields are required arguments of a client method. See [`RequiredFields`].
    pub required_fields: RequiredFields,

    /// The buffa models were generated with `idiomatic_field_names=true` (buffa 0.9 or later):
    /// a field `errorIfMissing` of a proto is `error_if_missing` in its model.
    pub idiomatic_field_names: bool,

    /// Wire-format and error options of the REST client. See [`RestClientOptions`].
    pub rest_client: RestClientOptions,

    /// Emit the authorization vocabulary into the server output: an `Operation` per RPC, an
    /// `Authorizable` impl per request, and the Cedar actions. See [`AuthzConfig`]. `None` (the
    /// default for existing configs) emits none of it.
    pub authz: Option<AuthzConfig>,
}

/// The authorization vocabulary emitted with the server code.
///
/// With it, the server output gets:
///
/// - `authz.rs`: an `Operation` enum with one variant per RPC (named after it, unique across
///   the API), the `Securable` a request acts on (a resource kind, the generated `ObjectLabel`,
///   and its name parts), and the `Authorizable` trait;
/// - `<service>/authz.rs`: `impl Authorizable` for each request of the service;
/// - `authz.cedarschema`: a Cedar schema fragment declaring one action per operation, on the
///   entity type of its securable.
///
/// It needs `output.server`, and the `ObjectLabel` enum (`generate_resource_enum`). How the
/// securable of each request is found is described in [`crate::analysis::plan_authz`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthzConfig {
    /// The module path the root `authz.rs` is mounted at, which the per-service impls import
    /// from. Default `crate::codegen::authz`; a crate that mounts the generated modules
    /// elsewhere sets it.
    pub module_path: String,
    /// The path of the generated `ObjectLabel` enum. `None` for `<models root>::ObjectLabel`,
    /// from [`CodeGenConfig::models_path_template`].
    pub label_type_path: Option<String>,
    /// The Cedar namespace the actions are declared in, which also holds the entity types of
    /// the securables (named after the `ObjectLabel` variants).
    pub cedar_namespace: String,
    /// The Cedar principal types each action applies to (e.g. `Accounts::User`).
    pub principal_types: Vec<String>,
    /// The Cedar context type of every action, if any (e.g. `RequestContext`).
    pub context_type: Option<String>,
    /// The Cedar entity type of the service root, the securable of an operation on no resource
    /// (such as a list of top-level resources), e.g. `Service`.
    pub root_entity: String,
    /// The cargo feature the generated `authz` modules are mounted behind, if any. Lets a
    /// crate whose `ObjectLabel` needs extra features (e.g. every resource) keep building
    /// without them.
    pub feature: Option<String>,
}

impl Default for AuthzConfig {
    fn default() -> Self {
        Self {
            module_path: DEFAULT_AUTHZ_MODULE_PATH.to_string(),
            label_type_path: None,
            cedar_namespace: String::new(),
            principal_types: Vec::new(),
            context_type: None,
            root_entity: String::new(),
            feature: None,
        }
    }
}

/// The default [`AuthzConfig::module_path`].
pub const DEFAULT_AUTHZ_MODULE_PATH: &str = "crate::codegen::authz";

/// The module tree that the models `mod.rs` mounts the model files in.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ModelsLayout {
    /// A module per package with a service, named by the last two package segments
    /// (`my.catalogs.v1` → `catalogs::v1`). For packages of one depth under one root.
    #[default]
    Service,
    /// A module per package segment (`k8s.io.api.core.v1` → `k8s::io::api::core::v1`), which is
    /// where the model plugins look for the types of another package. Mounts the packages with
    /// a service and every package their messages refer to, `google.protobuf` aside; the
    /// Python bindings get the classes of all of them.
    Package,
}

/// Which fields of a request body are required arguments of the client method (and positional
/// arguments in the bindings). A field marked `(google.api.field_behavior) = REQUIRED` always is.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum RequiredFields {
    /// Also every scalar and enum field without presence (a plain proto3 field).
    #[default]
    Implicit,
    /// Only the fields marked `REQUIRED`. A field without presence gets a `with_*` setter and is
    /// left at its default when not set: for protos without `google.api.field_behavior`.
    Annotated,
}

/// Wire-format and error options of the generated REST client. Every option is off by default.
#[derive(Debug, Clone, Default)]
pub struct RestClientOptions {
    /// Write 64-bit integers as JSON numbers instead of proto3-JSON strings, and whole numbers
    /// of `google.protobuf.Value`/`Struct`/`ListValue` as integers (`1`, not `1.0`). Emits a
    /// `json_int64` module into the models `mod.rs` that the `trestle` CLI points buffa's helpers
    /// at (see [`CodeGenConfig::json_int64_module_path`]). Reading accepts both forms. Buffa only.
    pub json_int64_as_number: bool,

    /// Parse responses with buffa's `ignore_unknown_enum_values`: an unknown enum name becomes
    /// the zero value instead of failing the response. Buffa only.
    pub ignore_unknown_enum_values: bool,

    /// Generate the client error module (`error.rs`); the clients then return its `Result`
    /// instead of [`CodeGenConfig::result_type_path`]. When `None`, the crate supplies
    /// `crate::error::parse_error_response`.
    pub error_module: Option<ErrorModuleConfig>,

    /// RPCs (`package.Service.Method`) whose request body is sent form-encoded.
    pub form_encoded_methods: Vec<String>,

    /// RPCs (`package.Service.Method`) whose request body keeps the path fields, for APIs that
    /// want them in both places.
    pub path_fields_in_body_methods: Vec<String>,

    /// Proto packages whose query keys are the JSON (lowerCamelCase) names. Elsewhere a query
    /// key is the proto name, or the field's explicit `json_name`.
    pub json_query_packages: Vec<String>,

    /// The `User-Agent` product of the client (`<product>/<client crate version>`), of the
    /// generated `reqwest` transport or of the aggregate client's `olai_http::CloudClient`; not
    /// sent in the browser.
    pub user_agent: Option<String>,

    /// Gate each service behind a cargo feature named after its model package
    /// (`my.catalogs.v1` → `catalogs`): the service modules, the aggregate client's accessors
    /// and imports, and the child navigators of resource clients (on the child's feature). The
    /// client crate declares the features.
    pub resource_features: bool,

    /// Give each resource-less service a client of its own on the aggregate root client
    /// (`client.<service>().<method>(…)`, a `<Service>Service` struct), instead of putting the
    /// methods of all of them on the root client. For an API whose services share method names.
    /// The language bindings follow: a class per service, behind a property of the root client.
    pub service_clients: bool,

    /// Implement the server handler traits for the per-service clients. See
    /// [`ClientHandlerImpls`].
    pub handler_impls: Option<ClientHandlerImpls>,
}

/// `impl <Handler> for <ServiceClient>` per service, forwarding each trait method to the client
/// method of the same name, so a client serves its service from an upstream server. The impls
/// go in `<service>/handler.rs`, gated on [`feature`](Self::feature) and left out on `wasm32`
/// (the client futures are not `Send` there). The client error must convert into the handler
/// error (`impl From<client::Error> for handlers::Error`). The request context is ignored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientHandlerImpls {
    /// The crate with the handler traits (e.g. `my_handlers`). A service's trait is
    /// `<crate_path>::<service base path>::<Handler>`, the result type `<crate_path>::Result`.
    pub crate_path: String,
    /// The client crate feature that enables the impls.
    pub feature: String,
    /// Services (by base path, e.g. `temporary_credentials`) whose impl the crate writes by hand.
    pub skip: Vec<String>,
}

/// Shape of the JSON error body that the generated error module reads, such as
/// `{"error_code": "NOT_FOUND", "message": "…", "details": […]}`. A body that is not such an
/// object becomes the message.
#[derive(Debug, Clone)]
pub struct ErrorModuleConfig {
    /// Key of the error code; its lowerCamelCase form is also read. Default `error_code`.
    pub code_field: String,
    /// Key of the message. Default `message`.
    pub message_field: String,
    /// Key of the details array. Default `details`.
    pub details_field: Option<String>,
    /// Fully-qualified proto enum (e.g. `.my.errors.v1.ErrorCode`) of the error codes. The
    /// error exposes the code as that enum; an unknown code stays a string.
    pub code_enum: Option<String>,
    /// More keys of the code, tried in order (e.g. OAuth's `error`).
    pub more_code_fields: Vec<String>,
    /// More keys of the message, tried in order (e.g. OAuth's `error_description`).
    pub more_message_fields: Vec<String>,
    /// Keys under which some answers nest the error object (`{"error": {"message": …}}`).
    pub envelope_fields: Vec<String>,
}

impl Default for ErrorModuleConfig {
    fn default() -> Self {
        Self {
            code_field: "error_code".into(),
            message_field: "message".into(),
            details_field: Some("details".into()),
            code_enum: None,
            more_code_fields: Vec::new(),
            more_message_fields: Vec::new(),
            envelope_fields: Vec::new(),
        }
    }
}

/// Default transport type path: the cloud client used by native (non-WASM) generated code.
pub const DEFAULT_TRANSPORT_TYPE_PATH: &str = "olai_http::CloudClient";

impl CodeGenConfig {
    /// Whether generated clients use the default cloud transport (`olai_http::CloudClient`).
    ///
    /// Controls emission of cloud-specific aggregate constructors (`new_unauthenticated`,
    /// `new_with_token`), which only make sense for `CloudClient`. A custom transport (e.g. the
    /// WASM/browser one) gets only the generic `new(transport, base_url)`.
    /// The protocol of the per-service clients that the aggregate root client, and so the
    /// language bindings, are built on: REST, unless only the Connect clients are generated or
    /// [`ConnectClientOptions::aggregate`] asks for them.
    pub fn aggregate_protocol(&self) -> ClientProtocol {
        let protocols = self.client_protocols;
        if protocols.connect && (!protocols.rest || self.connect_client.aggregate) {
            ClientProtocol::Connect
        } else {
            ClientProtocol::Rest
        }
    }

    pub fn uses_default_transport(&self) -> bool {
        self.transport_type_path == DEFAULT_TRANSPORT_TYPE_PATH
    }

    /// Whether the native client is an `olai_http::CloudClient`: the default transport, or the
    /// native half of [`dual_transport`](Self::dual_transport). Its aggregate client then has
    /// the constructors that take olai-http's signers and bearer providers.
    pub fn uses_cloud_client(&self) -> bool {
        self.uses_default_transport() || self.dual_transport()
    }

    /// Whether generated clients use the generated `reqwest` transport
    /// ([`REQWEST_TRANSPORT_TYPE_PATH`](super::REQWEST_TRANSPORT_TYPE_PATH)).
    pub fn uses_reqwest_transport(&self) -> bool {
        !self.dual_transport() && self.transport_type_path == super::REQWEST_TRANSPORT_TYPE_PATH
    }

    /// Whether the generated client also builds for `wasm32`, where the transport's futures are
    /// not `Send`, so the builders box them as `Local*` there.
    pub fn builds_for_wasm(&self) -> bool {
        self.dual_transport() || self.uses_reqwest_transport()
    }

    /// Whether the generated client should carry **both** transports, selected at
    /// compile time by `cfg(target_arch = "wasm32")` — `CloudClient` for native
    /// targets, `olai_http_wasm::WasmClient` for the browser.
    ///
    /// Enabled when WASM bindings output is requested (`output.wasm`), or when
    /// [`dual_transport`](Self::dual_transport) is set explicitly: a project that
    /// wants a browser client needs the same client crate to build both ways
    /// (native for server-side/tests, wasm32 for the frontend). Native-only
    /// projects leave both unset and keep the single
    /// [`transport_type_path`](Self::transport_type_path) transport with no WASM
    /// dependency.
    ///
    /// The explicit flag decouples the transport alias from the JS binding layer:
    /// `output.wasm` additionally emits `#[wasm_bindgen]` bindings, whereas
    /// `dual_transport = true` alone emits only the `cfg`-gated `Transport` alias.
    pub fn dual_transport(&self) -> bool {
        self.output.wasm.is_some() || self.dual_transport
    }

    /// The crate-local path of the `json_int64` module (e.g. `crate::models::json_int64`), for
    /// [`ModelRewrites::int64_module`](crate::postprocess::ModelRewrites::int64_module). `None`
    /// unless [`RestClientOptions::json_int64_as_number`] is set.
    pub fn json_int64_module_path(&self) -> Option<String> {
        self.json_number_module_path("json_int64")
    }

    /// The crate-local path of the `json_value` module (e.g. `crate::models::json_value`), for
    /// [`ModelRewrites::json_value_module`](crate::postprocess::ModelRewrites::json_value_module).
    /// `None` unless [`RestClientOptions::json_int64_as_number`] is set.
    pub fn json_value_module_path(&self) -> Option<String> {
        self.json_number_module_path("json_value")
    }

    /// `<models root>::<module>`, unless [`RestClientOptions::json_int64_as_number`] is off.
    fn json_number_module_path(&self, module: &str) -> Option<String> {
        if !self.rest_client.json_int64_as_number {
            return None;
        }
        let models_path = ModelsPath::from_template(&self.models_path_crate_template);
        Some(format!("{}::{module}", models_path.root()?))
    }

    /// The `Result` type of the generated clients: the generated error module's with
    /// [`RestClientOptions::error_module`], else [`result_type_path`](Self::result_type_path).
    pub(crate) fn client_result_path(&self) -> syn::Path {
        let path = match self.rest_client.error_module {
            Some(_) => format!("{}::Result", super::error_module::CLIENT_ERROR_MODULE),
            None => self.result_type_path.clone(),
        };
        syn::parse_str(&path).expect("valid result_type_path")
    }

    /// The module of `parse_error_response`: the generated error module with
    /// [`RestClientOptions::error_module`], else `crate::error`.
    pub(crate) fn client_error_module(&self) -> syn::Path {
        let path = match self.rest_client.error_module {
            Some(_) => super::error_module::CLIENT_ERROR_MODULE,
            None => "crate::error",
        };
        syn::parse_str(path).expect("valid module path")
    }

    /// Whether the generated error module is the one of the Connect clients:
    /// [`RestClientOptions::error_module`] is set and no REST client is generated.
    pub(crate) fn connect_error_module(&self) -> bool {
        self.rest_client.error_module.is_some()
            && self.client_protocols.connect
            && !self.client_protocols.rest
    }

    /// The module of `from_connect_error`: the generated error module when it is the one of the
    /// Connect clients ([`connect_error_module`](Self::connect_error_module)), else `crate::error`.
    pub(crate) fn connect_error_module_path(&self) -> syn::Path {
        let path = match self.connect_error_module() {
            true => super::error_module::CLIENT_ERROR_MODULE,
            false => "crate::error",
        };
        syn::parse_str(path).expect("valid module path")
    }

    /// The Python options of the bindings config. Only for the `python` output, which
    /// [`validate_options`](Self::validate_options) checks has them.
    pub(crate) fn python_options(&self) -> &PythonOptions {
        self.bindings_python()
            .expect("validated: the python output has `BindingsConfig::python`")
    }

    /// The bindings config. Only for the language-binding outputs, which [`validate`](Self::validate)
    /// checks have it.
    pub(crate) fn bindings_config(&self) -> &BindingsConfig {
        self.bindings
            .as_ref()
            .expect("validated: language-binding output has a bindings config")
    }

    fn bindings_python(&self) -> Option<&PythonOptions> {
        self.bindings.as_ref()?.python.as_ref()
    }

    /// The path of the `ObjectLabel` enum the authz code uses, if [`authz`](Self::authz) is set
    /// and the path is known.
    pub(crate) fn authz_label_path(&self) -> Option<String> {
        let authz = self.authz.as_ref()?;
        match &authz.label_type_path {
            Some(path) => Some(path.clone()),
            None => {
                let models_path = ModelsPath::from_template(&self.models_path_template);
                Some(format!("{}::ObjectLabel", models_path.root()?))
            }
        }
    }

    /// Check the [`authz`](Self::authz) options.
    fn validate_authz(&self) -> Result<()> {
        let Some(authz) = &self.authz else {
            return Ok(());
        };
        let needs = |what: &str, requirement: &str| {
            Err(Error::Build(format!("`{what}` needs {requirement}")))
        };
        if self.output.server.is_none() {
            return needs("CodeGenConfig::authz", "`CodeGenOutput::server`");
        }
        if !self.generate_resource_enum {
            return needs(
                "CodeGenConfig::authz",
                "`generate_resource_enum` (the `ObjectLabel` enum)",
            );
        }
        let Some(label_path) = self.authz_label_path() else {
            return needs(
                "CodeGenConfig::authz",
                "`AuthzConfig::label_type_path`, or a `models_path_template` of the form \
                 `<models root>::{service}::...`",
            );
        };
        for (field, path) in [
            ("authz.module_path", &authz.module_path),
            ("authz.label_type_path", &label_path),
        ] {
            syn::parse_str::<syn::Path>(path).map_err(|source| Error::InvalidConfigPath {
                field,
                path: path.clone(),
                source,
            })?;
        }
        let cedar_name = regex::Regex::new(r"^[A-Za-z_][A-Za-z0-9_]*(::[A-Za-z_][A-Za-z0-9_]*)*$")
            .expect("valid regex");
        let names = [
            ("cedar_namespace", Some(&authz.cedar_namespace)),
            ("root_entity", Some(&authz.root_entity)),
            ("context_type", authz.context_type.as_ref()),
        ];
        for (field, name) in names {
            if let Some(name) = name
                && !cedar_name.is_match(name)
            {
                return Err(Error::Build(format!(
                    "`AuthzConfig::{field}` `{name}` is not a Cedar name"
                )));
            }
        }
        if authz.principal_types.is_empty() {
            return needs(
                "CodeGenConfig::authz",
                "at least one `principal_types` entry",
            );
        }
        if let Some(bad) = authz
            .principal_types
            .iter()
            .find(|p| !cedar_name.is_match(p))
        {
            return Err(Error::Build(format!(
                "`AuthzConfig::principal_types` entry `{bad}` is not a Cedar type"
            )));
        }
        Ok(())
    }

    /// Check the options that need other options.
    pub(crate) fn validate_options(&self) -> Result<()> {
        self.validate_authz()?;
        let needs = |what: &str, requirement: &str| {
            Err(Error::Build(format!("`{what}` needs {requirement}")))
        };
        if self.output.server.is_some() && self.output.common.is_none() {
            return needs(
                "CodeGenOutput::server",
                "`CodeGenOutput::common` (the Axum extractors)",
            );
        }
        let user_agent_transport = self.uses_reqwest_transport() || self.uses_cloud_client();
        if self.rest_client.user_agent.is_some() && !user_agent_transport {
            return needs(
                "RestClientOptions::user_agent",
                "the generated `reqwest` transport or `olai_http::CloudClient`",
            );
        }
        if self.output.python.is_some() {
            let Some(python) = self.bindings_python() else {
                return needs("CodeGenOutput::python", "`BindingsConfig::python`");
            };
            let paths = (python.exports.iter().map(|p| (p, "PythonOptions::exports")))
                .chain((python.default_signer.iter()).map(|p| (p, "PythonOptions::default_signer")))
                .chain((python.submodules.iter()).map(|p| (p, "PythonOptions::submodules")));
            for (path, option) in paths {
                syn::parse_str::<syn::Path>(path).map_err(|source| Error::InvalidRustPath {
                    path: path.clone(),
                    message: option.to_string(),
                    source,
                })?;
            }
            if python.user_agent.is_some() && !user_agent_transport {
                return needs(
                    "PythonOptions::user_agent",
                    "the generated `reqwest` transport or `olai_http::CloudClient`",
                );
            }
            if python.default_signer.is_some() && !self.uses_cloud_client() {
                return needs("PythonOptions::default_signer", "`olai_http::CloudClient`");
            }
        }
        if self.rest_client.json_int64_as_number
            && ModelsPath::from_template(&self.models_path_crate_template)
                .root()
                .is_none()
        {
            return needs(
                "RestClientOptions::json_int64_as_number",
                "a `models_path_crate_template` of the form `<models root>::{service}::...`",
            );
        }
        Ok(())
    }

    /// Validate this config without running code generation.
    ///
    /// Checks that:
    /// - `models_path_template` and `models_path_crate_template` produce valid Rust paths after
    ///   `{service}` substitution.
    /// - `context_type_path` and `result_type_path` parse as Rust paths.
    /// - `bindings` is `Some` whenever `output.python`, `output.node`, `output.node_ts`, or
    ///   `output.wasm` is `Some`; `output.python` also needs `BindingsConfig::python`.
    /// - language bindings have the REST client protocol enabled.
    /// - the Connect client has a `connect_client_path`.
    /// - the REST client and Python options that need other options have them.
    ///
    /// [`generate_code`](crate::generate_code) runs the same checks, so calling this first only
    /// moves the error to construction time.
    pub fn validate(&self) -> Result<()> {
        ModelsPath::new(&self.models_path_template)?;
        ModelsPath::new(&self.models_path_crate_template)?;
        // The context/result type paths are parsed as `syn::Path` deep in the per-method
        // generators; check them once here so a typo is a clean error, not a panic.
        for (field, path) in [
            ("context_type", &self.context_type_path),
            ("result_type", &self.result_type_path),
        ] {
            syn::parse_str::<syn::Path>(path).map_err(|source| Error::InvalidConfigPath {
                field,
                path: path.clone(),
                source,
            })?;
        }
        let wants_bindings = self.output.python.is_some()
            || self.output.node.is_some()
            || self.output.node_ts.is_some()
            || self.output.wasm.is_some();
        if wants_bindings && self.bindings.is_none() {
            return Err(Error::MissingBindingsConfig);
        }
        // The Connect client layers over the connect-rust generated client, whose import path the
        // emitter needs. Only required when client output is actually requested.
        if self.client_protocols.connect
            && self.output.client.is_some()
            && self.connect_client_path.is_none()
        {
            return Err(Error::MissingConnectClientPath);
        }
        if wants_bindings && self.aggregate_protocol() == ClientProtocol::Connect {
            // Only the Python bindings are built on the Connect aggregate client so far.
            if self.output.node.is_some()
                || self.output.node_ts.is_some()
                || self.output.wasm.is_some()
            {
                return Err(Error::BindingsRequireRest);
            }
            // It sends through `olai_http::connectrpc::CloudTransport`.
            if !self.uses_default_transport() || self.dual_transport() {
                return Err(Error::ConnectAggregateTransport);
            }
        }
        self.validate_options()
    }
}

/// Output directory configuration for code generation.
///
/// All outputs are optional — set to `None` to skip that output entirely. For example, a
/// server-only crate can omit `client`, and a client-only crate can omit `server` and
/// `common`.
#[derive(Debug, Clone)]
pub struct CodeGenOutput {
    /// Output directory for the Axum request extractors. Generation is skipped when `None`; the
    /// `server` output needs it.
    pub common: Option<PathBuf>,
    /// Parent models directory (e.g. `crates/common/src/models`).
    ///
    /// When `Some`, the generator writes `labels.rs`, `pyo3_impls.rs`, and `mod.rs`
    /// into a subdirectory named [`models_subdir`](CodeGenOutput::models_subdir)
    /// inside this path. The buf proto plugin co-locates the compiled model files
    /// (`<pkg>.rs` / `.serde.rs` / `.tonic.rs`) in that same subdirectory, so the
    /// `mod.rs` includes them with `include!("./<pkg>.rs")`.
    pub models: Option<PathBuf>,
    /// Name of the generated subdirectory inside [`models`](CodeGenOutput::models).
    ///
    /// Defaults to `"_gen"`.
    pub models_subdir: String,
    /// Output directory for server-side handler and route code. Generation is skipped when `None`.
    pub server: Option<PathBuf>,
    /// Output directory for HTTP client code. Generation is skipped when `None`.
    pub client: Option<PathBuf>,
    /// Whether to also emit ergonomic resource-scoped clients (`<service>/resource.rs`) alongside
    /// the low-level per-service client and builders.
    ///
    /// A scoped client (e.g. `CatalogClient` bound to a name) captures the resource's name
    /// components and exposes `get`/`update`/`delete` (+ resource-targeted custom RPCs) returning
    /// the matching builder. Only emitted for resource-scoped services, and only when
    /// [`client`](CodeGenOutput::client) is `Some`. Defaults to `false`.
    pub generate_resource_clients: bool,
    /// Output directory for Python bindings. Generation is skipped when `None`.
    pub python: Option<PathBuf>,
    /// Output directory for Node.js NAPI bindings. Generation is skipped when `None`.
    pub node: Option<PathBuf>,
    /// Output directory for Node.js TypeScript client. Generation is skipped when `None`.
    pub node_ts: Option<PathBuf>,
    /// Output directory for WASM/browser `#[wasm_bindgen]` bindings + `.d.ts`. Generation is
    /// skipped when `None`.
    ///
    /// Emits a `#[wasm_bindgen]` wrapper layer over the generated (WASM-transport) clients plus a
    /// `client.d.ts` for JS/TS consumers. Request/response values cross the boundary as plain JS
    /// objects via `serde-wasm-bindgen`, so this pairs with `runtime: Buffa` (serde-native models)
    /// and `transport_type_path = "olai_http_wasm::WasmClient"`.
    pub wasm: Option<PathBuf>,
}

impl CodeGenOutput {
    /// Absolute path of the generated subdirectory (`models/models_subdir`), if `models` is set.
    pub fn models_subdir_path(&self) -> Option<PathBuf> {
        self.models.as_ref().map(|m| m.join(&self.models_subdir))
    }
}
