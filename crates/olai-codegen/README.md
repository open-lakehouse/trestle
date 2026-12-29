# olai-codegen

Proto-driven code generator: turns a compiled protobuf descriptor into idiomatic
Rust server and client code, resource registries, and optional
Python/Node.js/TypeScript bindings. The single source of truth is your annotated
`.proto` files.

It's the engine behind [`olai-trestle`](https://crates.io/crates/olai-trestle)'s
`trestle generate`; this crate is the library you embed if you need codegen in
your own build tool. For how it fits the wider Trestle pipeline, see the
[architecture overview](https://github.com/open-lakehouse/trestle/blob/main/docs/architecture.md).

## What it generates

| Output | Contents |
|---|---|
| `common/` | Axum extractors, shared request/response types |
| `models/` | `labels.rs` — resource enums and `olai_store::Label` impls |
| `server/` | Handler traits (one async method per RPC) + Axum route handlers |
| `client/` | HTTP client struct with typed request builders |
| `python/` `node/` `node_ts/` | PyO3 / NAPI-RS / TypeScript bindings |
| `wasm/` | `#[wasm_bindgen]` browser bindings and a `client.d.ts` (buffa only) |

```text
proto/  ──────────────── trestle generate ────────────────▶  Rust / Python / TS
         (buf generate models · buf build descriptor · codegen)
```

## Proto annotations

The generator reads the standard [Google API extensions](https://github.com/googleapis/googleapis/tree/master/google/api), plus a few trestle field options:

| Annotation | Effect |
|---|---|
| `google.api.resource` | Registers a managed resource type; drives resource enums and labels |
| `google.api.http` | Maps each RPC to an HTTP method/URI; drives routes and client methods. Required for REST output (server, REST client); a Connect-only client needs none |
| `google.api.field_behavior` | `IDENTIFIER`/`REQUIRED`/`OUTPUT_ONLY`/`OPTIONAL`/`INPUT_ONLY`/`IMMUTABLE`/`UNORDERED_LIST`/`NON_EMPTY_DEFAULT`; shapes extractors, builders, and store field roles |
| `google.api.resource_reference` | Parent-child relationships; drives hierarchical names |
| `debug_redact` | Marks a secret field: a `Sensitive` field role in the resource registry, sealed by `olai-store`'s envelope encryptor and left out of the Python `repr()` |
| `gnostic.openapi.v3.operation` | Optional OpenAPI operation metadata (operation id) for an RPC |
| `olai.trestle.v1` field options | `response_header`, `request_header`, `emit_unpopulated` and `raw_body`: carry a field in an HTTP header instead of JSON, send it even when unpopulated, or send or read a `bytes` field as the raw HTTP body. Copy [`proto/olai/trestle/v1/annotations.proto`](https://github.com/open-lakehouse/trestle/blob/main/crates/olai-codegen/proto/olai/trestle/v1/annotations.proto) next to your protos. |
| `olai.trestle.v1.authz` method option | Names the resource a request acts on when codegen can't infer it (see [Authorization vocabulary](#authorization-vocabulary)). Same file. |

```proto
message Catalog {
  option (google.api.resource) = {
    type: "example.io/Catalog"
    pattern: "catalogs/{catalog}"
    plural: "catalogs"
    singular: "catalog"
  };
  string name = 1 [(google.api.field_behavior) = IDENTIFIER];   // maps to the store's Object.id
  string comment = 2 [(google.api.field_behavior) = OPTIONAL];
}
service CatalogService {
  rpc GetCatalog(GetCatalogRequest) returns (Catalog) {
    option (google.api.http) = { get: "/catalogs/{name}" };
  }
}
```

### Routing & hierarchy model

Unlike Google AIP's nested collections (`/catalogs/{c}/schemas/{s}/tables`),
Trestle follows the **Databricks Unity Catalog** design: every resource gets a
**flat, top-level route** (`/catalogs`, `/schemas`, `/tables`) and the parent is
named by a request field, not a URL segment. This keeps resources directly
addressable and avoids the N+1 navigation of resolving every ancestor just to
build a URL.

The logical hierarchy (`Catalog → Schema → Table`) is still encoded, but it is
**discovered** from annotations rather than the URL: each child's `List` (and
`Create`) request carries a parent-scoping field annotated
`google.api.resource_reference = { child_type: "<this service's resource>" }`.
The generator collects those edges across services and reconstructs the
depth-ordered chain, driving `parent_label`/`path_names` in the resource registry
and resource-scoped client navigation. See `docs/codegen-design.md` for the
binding-mode details.

## Authorization vocabulary

With `generate.server.authz` set, the server output also gets what a policy
decision needs from each request:

- `codegen/authz.rs`: an `Operation` enum with one variant per RPC, named after
  it (`Operation::GetTable`, `as_str()` = `"GetTable"`), the `Securable` a
  request acts on (an `ObjectLabel`, or none for the service root, plus its name
  parts), and the `Authorizable` trait;
- `codegen/<service>/authz.rs`: `impl Authorizable` for each request;
- `codegen/authz.cedarschema`: a Cedar schema fragment with one action per
  operation, on the entity type of its securable.

```yaml
generate:
  server:
    resource_enum: true          # the ObjectLabel enum the securables use
    authz:
      module_path: crate::authz  # where authz.rs is mounted; default crate::codegen::authz
      feature: authz             # optional: mount the authz modules behind this cargo feature
      cedar:
        namespace: Example       # also holds the entity types, named after the labels
        principals: [Accounts::User]
        context: RequestContext  # optional
        root: Service            # the entity type of the service root
```

Operation names must be unique across the API, and codegen fails when two RPCs
share one. The securable of a request is found from the service's resource: a
`List` (or a collection-style custom method) names the container from the
parent fields on the request (the root without any), a `Create` names the new
resource from its parent fields and its `name`, and other methods name the
resource from their path parameters. Otherwise the one field annotated
`google.api.resource_reference { type }` names it. Codegen fails on a request it
can't place, and on one whose name would leave out a field annotated as a parent
(`child_type`), so no request goes without a securable by accident. Set the
method option then:

```proto
rpc CreateTable(CreateTableRequest) returns (Table) {
  option (olai.trestle.v1.authz) = {
    securable_type: "example.io/Table"
    securable_fields: ["table_info.catalog_name", "table_info.schema_name", "table_info.name"]
  };
}
// The server authorizes it by hand: no impl. Without a securable_type, the
// Cedar action applies to every resource type.
rpc GetPermissions(GetPermissionsRequest) returns (GetPermissionsResponse) {
  option (olai.trestle.v1.authz) = {skip: true};
}
```

Each name field is split on `.`, so a full-name field gives every part.

## Usage

Codegen is driven by the `trestle` CLI. `trestle generate` runs the **whole
pipeline** — it invokes `buf generate` (model plugins), `buf build` (the proto
descriptor), then trestle's own codegen — so you only need one command:

```bash
cargo install olai-trestle              # installs the `trestle` binary
trestle generate --config trestle.yaml  # buf generate + buf build + codegen
```

This requires `buf` on your `PATH`. For environments where `buf` isn't available
(e.g. a central/Bazel build produces the descriptor upstream), pass a pre-built
`FileDescriptorSet` and the `buf` steps are skipped:

```bash
trestle generate --config trestle.yaml --descriptors path/to/api.bin
```

The config is `trestle.yaml`, a **nested** schema (proto library × servers ×
clients). See `trestle config --help` to author it, or the `TrestleConfig`
documentation in the `olai-trestle` crate for the full field reference — this
README intentionally does not duplicate the schema. `trestle new
<name> --app databricks-app-rust` scaffolds a project already wired in the
recommended layout (`common` / `server` / `client` crates + `proto/`) with a ready
`trestle.yaml`, so you rarely author it by hand.

## What you write vs. generate

You hand-write (once, then stable): `RequestContext` (impl
`FromRequestParts`), your `Error`/`Result` types, and `parse_error_response`.
Everything under a `gen/`/`_gen/` directory is overwritten each run — don't edit
it. The generator emits one Axum handler fn per RPC but does **not** build the
`Router`: you wire routes by hand, since only your app knows the URL prefixes and
which routes mix in hand-written handlers.

## Library API

If you embed generation directly, the pipeline is parse → configure → generate:

```rust,ignore
use olai_codegen::{parse_file_descriptor_set, generate_code, CodeGenConfig, CodeGenOutput};

let fds = /* protobuf::descriptor::FileDescriptorSet parsed from api.bin */;
let metadata = parse_file_descriptor_set(&fds)?;
// Neither type implements `Default`: set every field (see the rustdoc).
let config = CodeGenConfig {
    context_type_path: "crate::RequestContext".into(),
    result_type_path: "crate::Result".into(),
    output: CodeGenOutput { common: Some("src/gen/common".into()), /* … */ },
    /* … */
};
generate_code(&metadata, &config)?;
```

See the rustdoc for the full `CodeGenConfig` / `CodeGenOutput` field reference. A client-only
crate sets `common` to `None` to skip the Axum extractors; the `server` output needs them.

## WASM / browser clients

Generated clients are decoupled from their HTTP transport via
`transport_type_path` (default [`olai_http::CloudClient`]). Set it to
[`olai-http-wasm`](https://crates.io/crates/olai-http-wasm)'s `WasmClient` (or
`transport: wasm` in `trestle.yaml`) to emit a `wasm32`-buildable browser client;
add `output.wasm` (`clients.node.wasm`) with the buffa runtime to also emit
`#[wasm_bindgen]` JS bindings and a `client.d.ts`. See the `olai-http-wasm` README
for details.

## Runtime and protocols

`CodeGenConfig::runtime` picks the protobuf runtime the generated code consumes:
`Runtime::Prost` or `Runtime::Buffa` (`generate.proto_lib` in `trestle.yaml`).
Buffa is required for the WASM client, the Connect protocol and the buffa-only
options below. `client_protocols` (`ClientProtocols { rest, connect }`,
`clients.rust.protocols`) emits a REST client (the default), a Connect client, or
both side by side; a Connect client also needs `connect_client_path`.

With `CloudClient` (the default, or the native half of `dual_transport`), the aggregate client
also has `new_with_bearer(base_url, provider)`, which takes any bearer provider of
`olai_http::bearer::BearerAuth` (OAuth clients, cloud identities, token files, token exchange),
and `new_with_signer(base_url, signer)`, which takes any `olai_http::RequestSigner`. Both build
the `CloudClient` from `client_options()`. The generated requests use
`CloudRequestBuilder::send_unchecked`, so that an error status comes back with its body.

## REST client options

`CodeGenConfig::rest_client` (`clients.rust` in `trestle.yaml`) shapes the REST client, together
with the top-level `transport_type_path` (default `olai_http::CloudClient`). Every option below is
off by default.

| Option | `trestle.yaml` | Effect |
|---|---|---|
| `transport_type_path = REQWEST_TRANSPORT_TYPE_PATH` | `transport: reqwest` | Emit `transport.rs`: an `HttpClient` over `reqwest::Client` with an optional bearer token. No cloud credential providers, no retries; builds for native and `wasm32`. |
| `error_module` | `error_module: { code_field, message_field, details_field, code_enum }` | Emit `error.rs`: `Error`, `Result`, `ApiError` (HTTP status, code, message, details of the JSON error body) and `parse_error_response`. The clients return this `Result`; `result_type` stays the server's. A code not in `code_enum` is kept as a string. The Python bindings need it, unless the binding crate implements `ApiErrorAnswer` itself. |
| `json_int64_as_number` | `json_int64: number` (under `generate`) | 64-bit integers are JSON numbers, not proto3-JSON strings, and the whole numbers of `google.protobuf.Value`/`Struct`/`ListValue` fields are integers (`1`, not `1.0`). Reading accepts both. Buffa only. |
| `ignore_unknown_enum_values` | `ignore_unknown_enum_values: true` | An unknown enum name in a response becomes the zero value instead of failing the response. Buffa only. |
| `form_encoded_methods` | `form_encoded_methods: [pkg.Service.Method]` | Send the request body of these RPCs form-encoded. |
| `path_fields_in_body_methods` | `path_fields_in_body_methods: [pkg.Service.Method]` | Keep the path values in the request body of these RPCs too, for APIs that check that both match. |
| `json_query_packages` | `json_field_names_by_package: {pkg: json}` | Send the query parameters of these packages by their JSON name (`startIndex`), as their bodies. Elsewhere a query key is the proto name, or a `json_name` that differs from the default. |
| `user_agent` | `user_agent: <product>` | Send `<product>/<client crate version>` as the `User-Agent`, from the `reqwest` transport or the aggregate client's `client_options()`; not in the browser. |

Path values are percent-encoded (`/` too, except in multi-segment patterns such as
`{name=catalogs/*}`) and left out of the request body, as `google.api.http` specifies. With
`json_field_names: proto`, an explicit `json_name` is kept, and `json_field_names_by_package`
overrides the style per proto package.

## Python API

`BindingsConfig::python` (`clients.python` in `trestle.yaml`) shapes the PyO3 API. The bindings
crate and the models crate depend on `pyo3` 0.30 with the `experimental-inspect` feature, the
bindings crate also on `tokio`. The Python exception classes raise the errors of the
`error_module` above, or of a binding crate that implements `ApiErrorAnswer`.

The generated API:

- Model classes are frozen, `eq`, with a `repr()` of `Name(field=value, …)` without the `None`
  fields. Only the models that a request takes get a keyword constructor.
- Enums are `enum.StrEnum` classes (Python 3.11+) in `<package>/_enums.py`; parameters take a
  member or a name. The zero `*_UNSPECIFIED` value is not a member; a field that holds it reads
  as `None`.
- The extension module is a declarative `#[pymodule]`, `codegen::extension_module`, with the
  proto comments as docstrings. PyO3's introspection writes the `.pyi` from the built library:
  `maturin generate-stubs` (maturin 1.16+), or the `pyo3-introspection` crate. The module
  also has `__version__`, the version of the bindings crate. Its init puts the
  submodules in `sys.modules`; for a module made with `wrap_pymodule!`, call
  `codegen::add_submodules_to_sys_modules`.
- `codegen/error.rs` holds the PyO3 exception classes: a base class (`error_base_class`;
  `bindings.error_base_class` in `trestle.yaml`) with `message`, `code`, `status` and `details`,
  and one subclass per kind of HTTP error status.
- The methods block on the Tokio runtime of `codegen/runtime.rs` (`rt()`, made on first use; it
  panics in a forked child). With `async_methods`, the module installs it in
  `pyo3-async-runtimes`.

| Option | Effect |
|---|---|
| `package` | Where `_enums.py` and the public modules go: `{ dir, name }`. Required. |
| `module` | The extension module (e.g. `my_pkg._core`). Classes go in `<module>.<service>`, the root client and the exceptions in `<module>`. Request messages get no class. Required. |
| `async_methods` | Each method gets a `<name>_async` twin that returns an `asyncio.Future` (needs `pyo3-async-runtimes`). |
| `keyword_only` | Optional parameters are keyword-only. |
| `public_modules` | A module `<package>/<service>.py` per submodule of `module`, re-exporting its classes and enums. |
| `user_agent` | The `User-Agent` product of the Python client, `<product>/<binding crate version>`. Needs the `reqwest` transport or `CloudClient`. |
| `exports` | The Rust paths of hand-written classes and functions of the binding crate that the extension module also exports. |
| `default_signer` | The Rust path of an `async fn(&Url) -> olai_http::Result<Option<Arc<dyn olai_http::RequestSigner>>>` that the client calls when it gets neither `token` nor `token_provider`, such as one that reads the identity of the environment. Needs `CloudClient`. |
| `submodules` | The Rust paths of hand-written `#[pymodule]` modules of the binding crate, such as `crate::identity::identity`, exported as submodules of `module` under their last segment: in the stubs, and in `sys.modules`. |

With `CloudClient`, the root client also takes `token_provider=`: a Python callable that returns
the token or a `(token, expires_at)` pair, or a `TokenProvider` that the binding crate makes in
Rust from any `olai_http::RequestSigner` (`RustTokenProvider::new(signer)`). The binding crate
then depends on `olai-http` and `futures` too.

In `trestle.yaml`, `package` and `module` sit under `clients.python` and the rest under
`clients.python.options`. `tests/rest_client_e2e` runs a client and Python bindings with all of
these against a server. `tests/python_e2e`, a root workspace member, compiles the bindings of
`example.bin` and `example_edge_cases.bin` in every CI build.

## Examples

The `proto/` directory has fully-annotated example definitions and a compiled
descriptor; integration tests in `tests/` run the full pipeline against them and
serve as executable documentation.

## License

Apache-2.0
