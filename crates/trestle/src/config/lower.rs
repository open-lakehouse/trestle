//! Lower a validated [`TrestleConfig`] to [`olai_codegen::CodeGenConfig`].
//!
//! This is the bridge between the user-facing nested config and the flat config
//! the generator consumes. Config supplies each crate's `src` root; this layer
//! appends the fixed convention subdirectory (`codegen` for handler/client glue,
//! `wasm` for browser bindings, `_gen` for the co-located model tree) and resolves
//! the result on disk (creating dirs if needed, since the generator owns
//! everything under them).

use std::fs;
use std::path::{Path, PathBuf};

use olai_codegen::{
    BindingsConfig, CodeGenConfig, CodeGenOutput, DEFAULT_TRANSPORT_TYPE_PATH, ErrorModuleConfig,
    REQWEST_TRANSPORT_TYPE_PATH, RestClientOptions,
};

use super::{GenerateConfig, JsonInt64, MODELS_GEN_SUBDIR, Transport, TrestleConfig};
use crate::error::{Error, Result};

/// Convention subdir for handler/client/binding glue (mounted `mod codegen;`).
const CODEGEN_SUBDIR: &str = "codegen";
/// Convention subdir for the browser `#[wasm_bindgen]` bindings (mounted `mod wasm;`).
const WASM_SUBDIR: &str = "wasm";

impl TrestleConfig {
    /// Resolve output directories and lower to [`CodeGenConfig`].
    ///
    /// Call [`derive_defaults`](TrestleConfig::derive_defaults) and
    /// [`validate`](TrestleConfig::validate) first.
    pub fn to_codegen_config(&self) -> Result<CodeGenConfig> {
        self.generate.lower()
    }
}

impl GenerateConfig {
    fn lower(&self) -> Result<CodeGenConfig> {
        let models = Some(resolve_dir(&self.models.dir)?);

        let server = self
            .servers
            .rest
            .then_some(self.server.output.as_deref())
            .flatten()
            .map(|src| resolve_dir_joined(src, CODEGEN_SUBDIR))
            .transpose()?;
        // Models + Axum extractors are co-located in `<models.dir>/_gen`. The
        // generator's `common` (extractor) output and the models `_gen` subdir are
        // the same directory, so `mod.rs` includes the buf-written model files as
        // plain siblings (`./<pkg>.rs`). Only a server mounts the extractors, so a
        // client-only config doesn't generate them.
        let common = server
            .is_some()
            .then(|| resolve_dir_joined(&self.models.dir, MODELS_GEN_SUBDIR))
            .transpose()?;
        let client = self
            .clients
            .rust
            .as_ref()
            .map(|r| resolve_dir_joined(&r.output, CODEGEN_SUBDIR))
            .transpose()?;
        let python = self
            .clients
            .python
            .as_ref()
            .map(|p| resolve_dir_joined(&p.output, CODEGEN_SUBDIR))
            .transpose()?;
        let (node, node_ts, wasm) = match &self.clients.node {
            Some(n) => (
                n.napi
                    .as_ref()
                    .map(|b| resolve_dir_joined(&b.output, CODEGEN_SUBDIR))
                    .transpose()?,
                n.ts.as_ref()
                    .map(|b| resolve_dir_joined(&b.output, CODEGEN_SUBDIR))
                    .transpose()?,
                n.wasm
                    .as_ref()
                    .map(|b| resolve_dir_joined(&b.output, WASM_SUBDIR))
                    .transpose()?,
            ),
            None => (None, None, None),
        };

        let output = CodeGenOutput {
            common,
            models,
            models_subdir: MODELS_GEN_SUBDIR.to_string(),
            server,
            client,
            generate_resource_clients: self.server.resource_clients,
            python,
            node,
            node_ts,
            wasm,
        };

        let bindings = self.lower_bindings(&output)?;
        let transport_type_path = self.transport_type_path();

        Ok(CodeGenConfig {
            context_type_path: self
                .server
                .context_type
                .clone()
                .unwrap_or_else(|| "crate::api::RequestContext".to_string()),
            result_type_path: self
                .server
                .result_type
                .clone()
                .unwrap_or_else(|| "crate::Result".to_string()),
            models_path_template: self.models.path_template.clone().unwrap_or_default(),
            models_path_crate_template: self.models.path_crate_template.clone().unwrap_or_default(),
            output,
            generate_resource_enum: self.server.resource_enum,
            generate_store_integration: self.server.store_integration,
            error_type_path: self.server.error_type_path.clone(),
            generate_object_conversions: self.server.object_conversions,
            bindings,
            resource_store_crate_name: self
                .server
                .resource_store_crate_name
                .clone()
                .unwrap_or_else(|| "olai_store".to_string()),
            runtime: self.proto_lib.to_runtime(),
            transport_type_path,
            dual_transport: self.clients.rust.as_ref().is_some_and(|r| r.dual_transport),
            client_protocols: self.client_protocols(),
            connect_client_path: self
                .clients
                .rust
                .as_ref()
                .and_then(|r| r.connect_client_path.clone()),
            connect_client: self.connect_client_options(),
            models_layout: self.models_layout(),
            required_fields: match self.clients.rust.as_ref().map(|r| r.required_fields) {
                Some(super::RequiredFields::Annotated) => olai_codegen::RequiredFields::Annotated,
                _ => olai_codegen::RequiredFields::Implicit,
            },
            idiomatic_field_names: self.models.idiomatic_field_names,
            rest_client: self.rest_client_options(),
            authz: self
                .server
                .authz
                .as_ref()
                .map(|a| olai_codegen::AuthzConfig {
                    module_path: a
                        .module_path
                        .clone()
                        .unwrap_or_else(|| olai_codegen::DEFAULT_AUTHZ_MODULE_PATH.to_string()),
                    label_type_path: a.label_type.clone(),
                    cedar_namespace: a.cedar.namespace.clone(),
                    principal_types: a.cedar.principals.clone(),
                    context_type: a.cedar.context.clone(),
                    root_entity: a.cedar.root.clone(),
                    feature: a.feature.clone(),
                }),
        })
    }

    /// The REST client options: the `json_int64` setting plus the `clients.rust` knobs.
    fn rest_client_options(&self) -> RestClientOptions {
        let rust = self.clients.rust.as_ref();
        RestClientOptions {
            json_int64_as_number: self.json_int64 == JsonInt64::Number,
            ignore_unknown_enum_values: rust.is_some_and(|r| r.ignore_unknown_enum_values),
            error_module: rust
                .and_then(|r| r.error_module.as_ref())
                .map(|e| ErrorModuleConfig {
                    code_field: e.code_field.clone(),
                    message_field: e.message_field.clone(),
                    details_field: e.details_field.clone(),
                    code_enum: e.code_enum.clone(),
                    more_code_fields: e.more_code_fields.clone(),
                    more_message_fields: e.more_message_fields.clone(),
                    envelope_fields: e.envelope_fields.clone(),
                }),
            form_encoded_methods: rust
                .map(|r| r.form_encoded_methods.clone())
                .unwrap_or_default(),
            path_fields_in_body_methods: rust
                .map(|r| r.path_fields_in_body_methods.clone())
                .unwrap_or_default(),
            // A lowerCamelCase package sends its query keys in lowerCamelCase too.
            json_query_packages: self
                .json_field_names_by_package
                .iter()
                .filter(|(_, names)| **names == super::JsonFieldNames::Json)
                .map(|(package, _)| package.clone())
                .collect(),
            user_agent: rust.and_then(|r| r.user_agent.clone()),
            resource_features: rust.is_some_and(|r| r.resource_features),
            service_clients: rust.is_some_and(|r| r.service_clients),
            handler_impls: rust.and_then(|r| r.handler_impls.as_ref()).map(|h| {
                olai_codegen::ClientHandlerImpls {
                    crate_path: h.crate_path.clone(),
                    feature: h.feature.clone(),
                    skip: h.skip.clone(),
                }
            }),
        }
    }

    /// `models.layout`.
    fn models_layout(&self) -> olai_codegen::ModelsLayout {
        match self.models.layout {
            super::ModelsLayout::Service => olai_codegen::ModelsLayout::Service,
            super::ModelsLayout::Package => olai_codegen::ModelsLayout::Package,
        }
    }

    /// The Connect client options: `clients.rust.aggregate_protocol` and `connect_protocol`.
    fn connect_client_options(&self) -> olai_codegen::ConnectClientOptions {
        let rust = self.clients.rust.as_ref();
        olai_codegen::ConnectClientOptions {
            aggregate: rust.and_then(|r| r.aggregate_protocol)
                == Some(crate::config::ClientProtocol::Connect),
            protocol: match rust.map(|r| r.connect_protocol).unwrap_or_default() {
                super::ConnectProtocol::Connect => olai_codegen::ConnectProtocol::Connect,
                super::ConnectProtocol::Grpc => olai_codegen::ConnectProtocol::Grpc,
                super::ConnectProtocol::GrpcWeb => olai_codegen::ConnectProtocol::GrpcWeb,
            },
        }
    }

    /// Which client protocol layer(s) to emit for the generated Rust client.
    ///
    /// Maps the TOML `clients.rust.protocols` selection (defaulting to REST only) to the codegen
    /// [`ClientProtocols`](olai_codegen::ClientProtocols) set.
    fn client_protocols(&self) -> olai_codegen::ClientProtocols {
        match self.clients.rust.as_ref() {
            Some(rust) => olai_codegen::ClientProtocols {
                rest: rust
                    .protocols
                    .iter()
                    .any(|p| matches!(p, crate::config::ClientProtocol::Rest)),
                connect: rust
                    .protocols
                    .iter()
                    .any(|p| matches!(p, crate::config::ClientProtocol::Connect)),
            },
            None => olai_codegen::ClientProtocols::default(),
        }
    }

    /// The HTTP transport path for generated Rust clients. An explicit
    /// `transport_type_path` wins; otherwise the `transport` alias selects a
    /// built-in. Enabling the WASM browser client flips the default to the WASM
    /// transport so the generated client is dual-transport.
    fn transport_type_path(&self) -> String {
        if let Some(rust) = &self.clients.rust {
            if let Some(path) = &rust.transport_type_path {
                return path.clone();
            }
            match rust.transport {
                Transport::Wasm => return "olai_http_wasm::WasmClient".to_string(),
                Transport::Reqwest => return REQWEST_TRANSPORT_TYPE_PATH.to_string(),
                Transport::Cloud => {}
            }
        }
        // A WASM browser client implies the wasm transport even without an
        // explicit Rust client transport selection.
        if self.clients.node.as_ref().is_some_and(|n| n.wasm.is_some()) {
            return "olai_http_wasm::WasmClient".to_string();
        }
        DEFAULT_TRANSPORT_TYPE_PATH.to_string()
    }

    fn lower_bindings(&self, output: &CodeGenOutput) -> Result<Option<BindingsConfig>> {
        let has_bindings_output = output.python.is_some()
            || output.node.is_some()
            || output.node_ts.is_some()
            || output.wasm.is_some();
        if !has_bindings_output {
            return Ok(None);
        }

        let b = self.bindings.as_ref();
        let py = self.clients.python.as_ref();
        let node = self.clients.node.as_ref();

        let require = |value: Option<String>, what: &str| -> Result<String> {
            match value {
                Some(v) if !v.trim().is_empty() => Ok(v),
                _ => Err(Error::other(format!(
                    "language bindings were requested but `{what}` is not set"
                ))),
            }
        };

        let (aggregate_client_name, client_crate_name, ts_error_base_class) = if has_bindings_output
        {
            (
                require(
                    b.and_then(|b| b.aggregate_client_name.clone()),
                    "bindings.aggregate_client_name",
                )?,
                require(
                    b.and_then(|b| b.client_crate_name.clone()),
                    "bindings.client_crate_name",
                )?,
                require(
                    b.and_then(|b| b.error_base_class.clone()),
                    "bindings.error_base_class",
                )?,
            )
        } else {
            Default::default()
        };

        let (py_error_type, py_result_type) = if output.python.is_some() {
            (
                require(py.map(|c| c.error_type.clone()), "python.error_type")?,
                require(py.map(|c| c.result_type.clone()), "python.result_type")?,
            )
        } else {
            Default::default()
        };

        let napi_error_ext_trait = if output.node.is_some() {
            require(
                node.and_then(|n| n.napi.as_ref().map(|b| b.error_ext_trait.clone())),
                "node.napi.error_ext_trait",
            )?
        } else {
            String::new()
        };

        let python = py
            .map(|py| lower_python(py, b.and_then(|b| b.error_base_class.as_deref())))
            .transpose()?;

        Ok(Some(BindingsConfig {
            aggregate_client_name,
            client_crate_name,
            py_error_type,
            py_result_type,
            napi_error_ext_trait,
            ts_error_base_class,
            ts_error_code_prefix: b
                .and_then(|b| b.error_code_prefix.clone())
                .unwrap_or_default(),
            python,
        }))
    }
}

/// Lower the Python client config. The package directory is resolved like the outputs; the base
/// exception class is `bindings.error_base_class`.
fn lower_python(
    python: &super::PythonClient,
    error_base_class: Option<&str>,
) -> Result<olai_codegen::PythonOptions> {
    let error_base_class = error_base_class.ok_or_else(|| {
        Error::other(
            "`clients.python` needs `bindings.error_base_class`, the base exception class \
             (it derives from project.name — call derive_defaults first)",
        )
    })?;
    let options = &python.options;
    Ok(olai_codegen::PythonOptions {
        package: olai_codegen::PyPackageConfig {
            dir: resolve_dir(&python.package.dir)?,
            name: python.package.name.clone(),
        },
        error_base_class: error_base_class.to_string(),
        module: python.module.clone(),
        async_methods: options.async_methods,
        keyword_only: options.keyword_only,
        public_modules: options.public_modules,
        user_agent: options.user_agent.clone(),
        exports: options.exports.clone(),
        default_signer: options.default_signer.clone(),
        submodules: options.submodules.clone(),
        module_names: options.module_names.clone(),
        value_types: (options.value_types.iter())
            .map(|(message, value)| {
                let value = olai_codegen::ValueType {
                    fields: value.fields.clone(),
                    tag: value.tag.clone(),
                };
                (message.clone(), value)
            })
            .collect(),
    })
}

/// Create the directory if missing (the generator owns everything under it) and
/// canonicalize it — `fs::canonicalize` errors on a missing path.
fn resolve_dir(p: &str) -> Result<PathBuf> {
    fs::create_dir_all(p).map_err(|e| Error::io_at(p, e))?;
    fs::canonicalize(PathBuf::from(p)).map_err(|e| Error::io_at(p, e))
}

/// Resolve `<root>/<subdir>` — the crate `src` root joined with its convention
/// subdirectory, creating it if missing and canonicalizing.
fn resolve_dir_joined(root: &str, subdir: &str) -> Result<PathBuf> {
    let joined = Path::new(root).join(subdir);
    let joined = joined.to_string_lossy();
    resolve_dir(&joined)
}
