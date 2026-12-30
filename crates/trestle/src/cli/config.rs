//! `trestle config` — author or update the structured project config.
//!
//! Produces `trestle.yaml` (the single source of truth) and its derived
//! `buf.gen.yaml`. Flags-first: the full parameter surface lets automation drive
//! it non-interactively; when a TTY is present and `--non-interactive` is not
//! set, prompts fill any gaps. An existing `trestle.yaml` is loaded as the base
//! so the command reconfigures rather than clobbers (preserving `project.id`).

use std::path::PathBuf;

use clap::{Args, ValueEnum};
use convert_case::{Case, Casing};

use crate::config::{
    Bindings, Clients, ErrorModule, GenerateConfig, Models, NapiBindings, NodeClient, ProjectMeta,
    ProtoLib, PythonClient, PythonPackage, RustClient, Server, Servers, Transport, TrestleConfig,
    TsBindings, WasmBindings, emit_buf_gen,
};
use crate::error::{Error, Result};

#[derive(Copy, Clone, PartialEq, Eq, ValueEnum)]
pub enum ProtoLibArg {
    Prost,
    Buffa,
}

#[derive(Copy, Clone, PartialEq, Eq, ValueEnum)]
pub enum ServerArg {
    Rest,
    Connect,
}

#[derive(Copy, Clone, PartialEq, Eq, ValueEnum)]
pub enum ClientArg {
    Rust,
    Python,
    Node,
}

#[derive(Args, Clone)]
pub struct ConfigArgs {
    /// Project root name (most crate / binding names derive from it).
    #[clap(long)]
    pub name: Option<String>,

    /// Optional project description.
    #[clap(long)]
    pub description: Option<String>,

    /// Protobuf library the generated code consumes.
    #[clap(long, value_enum)]
    pub proto_lib: Option<ProtoLibArg>,

    /// Servers to emit (repeatable): `rest`, `connect`.
    #[clap(long = "server", value_enum)]
    pub servers: Vec<ServerArg>,

    /// Clients to emit (repeatable): `rust`, `python`, `node`.
    #[clap(long = "client", value_enum)]
    pub clients: Vec<ClientArg>,

    /// Rust client transport: `cloud` (default) or `wasm`.
    #[clap(long, value_enum)]
    pub rust_transport: Option<TransportArg>,

    /// Emit the NAPI native bindings for the Node client.
    #[clap(long)]
    pub node_napi: bool,

    /// Emit the WASM browser bindings for the Node client.
    #[clap(long)]
    pub node_wasm: bool,

    /// Emit the NAPI TypeScript client for the Node client.
    #[clap(long)]
    pub node_ts: bool,

    /// Output path for the config file.
    #[clap(long, short = 'o', default_value = "trestle.yaml")]
    pub out: PathBuf,

    /// Disable interactive prompts; rely solely on flags + an existing config.
    #[clap(long)]
    pub non_interactive: bool,

    /// Overwrite existing files.
    #[clap(long)]
    pub force: bool,
}

#[derive(Copy, Clone, PartialEq, Eq, ValueEnum)]
pub enum TransportArg {
    Cloud,
    Wasm,
}

pub fn run(args: ConfigArgs) -> Result<()> {
    let interactive = !args.non_interactive;

    // Start from an existing config when present (preserves project.id + overrides).
    let mut cfg = if args.out.exists() {
        TrestleConfig::load(&args.out)?
    } else {
        default_config()
    };

    apply_flags(&mut cfg, &args);

    if interactive {
        prompt_missing(&mut cfg)?;
    }

    if cfg.project.name.trim().is_empty() {
        return Err(Error::other(
            "project name is required (pass --name or run interactively)",
        ));
    }

    cfg.derive_defaults();
    cfg.validate(interactive)?;
    cfg.ensure_id();

    cfg.write(&args.out, args.force)?;

    let buf_gen_path = args
        .out
        .parent()
        .map(|p| p.join("buf.gen.yaml"))
        .unwrap_or_else(|| PathBuf::from("buf.gen.yaml"));
    write_buf_gen(&cfg.generate, &buf_gen_path, args.force)?;

    println!(
        "Wrote {} and {}",
        args.out.display(),
        buf_gen_path.display()
    );
    Ok(())
}

fn default_config() -> TrestleConfig {
    TrestleConfig {
        version: crate::config::CONFIG_VERSION,
        project: ProjectMeta {
            name: String::new(),
            id: None,
            description: None,
        },
        generate: GenerateConfig {
            proto_lib: ProtoLib::default(),
            json_field_names: Default::default(),
            json_field_names_by_package: Default::default(),
            json_int64: Default::default(),
            descriptors: "api.bin".to_string(),
            servers: Servers::default(),
            clients: Clients::default(),
            bindings: None,
            models: Models {
                dir: "crates/common/src/models".to_string(),
                crate_name: None,
                path_template: None,
                path_crate_template: None,
                layout: Default::default(),
                idiomatic_field_names: false,
            },
            server: Server::default(),
        },
        enrich_openapi: None,
    }
}

fn apply_flags(cfg: &mut TrestleConfig, args: &ConfigArgs) {
    if let Some(name) = &args.name {
        cfg.project.name = name.clone();
    }
    if let Some(desc) = &args.description {
        cfg.project.description = Some(desc.clone());
    }
    if let Some(pl) = args.proto_lib {
        cfg.generate.proto_lib = match pl {
            ProtoLibArg::Prost => ProtoLib::Prost,
            ProtoLibArg::Buffa => ProtoLib::Buffa,
        };
    }

    if !args.servers.is_empty() {
        cfg.generate.servers = Servers {
            rest: args.servers.contains(&ServerArg::Rest),
            connect: args.servers.contains(&ServerArg::Connect),
        };
    }

    if !args.clients.is_empty() {
        let project_name = cfg.project.name.clone();
        let g = &mut cfg.generate;
        if args.clients.contains(&ClientArg::Rust) {
            let transport = match args.rust_transport {
                Some(TransportArg::Wasm) => Transport::Wasm,
                _ => Transport::Cloud,
            };
            g.clients.rust = Some(rust_client("crates/client/src", transport));
        }
        if args.clients.contains(&ClientArg::Python) {
            g.clients.python = Some(python_client(&project_name));
        }
        if args.clients.contains(&ClientArg::Node) {
            // Default to NAPI when no specific node variant flag is given, so
            // `--client node` alone still produces a usable native client.
            let any_variant = args.node_napi || args.node_ts || args.node_wasm;
            let napi = args.node_napi || !any_variant;
            g.clients.node = Some(NodeClient {
                napi: napi.then(|| NapiBindings {
                    output: "crates/client/node/src".to_string(),
                    error_ext_trait: String::new(),
                }),
                ts: args.node_ts.then(|| TsBindings {
                    output: "crates/client/ts/src".to_string(),
                }),
                wasm: args.node_wasm.then(|| WasmBindings {
                    output: "crates/client/src".to_string(),
                }),
            });
        }
    } else if let Some(rt) = args.rust_transport {
        // No --client given but a transport was: apply it to an existing rust client.
        if let Some(rust) = &mut cfg.generate.clients.rust {
            rust.transport = match rt {
                TransportArg::Wasm => Transport::Wasm,
                TransportArg::Cloud => Transport::Cloud,
            };
        }
    }

    require_client_error_module(cfg);

    // Ensure a Bindings block exists so derive_defaults can fill it.
    if cfg.generate.bindings.is_none() {
        cfg.generate.bindings = Some(Bindings::default());
    }
}

/// The Python client of a new config: its package is named after the project, and the extension
/// module is the package's `_core`.
fn python_client(project_name: &str) -> PythonClient {
    let package = project_name.to_case(Case::Snake);
    PythonClient {
        output: "crates/client/python/src".to_string(),
        error_type: String::new(),
        result_type: String::new(),
        module: format!("{package}._core"),
        package: PythonPackage {
            dir: format!("crates/client/python/{package}"),
            name: package,
        },
        options: Default::default(),
    }
}

/// The REST Rust client of a new config, writing to `output`.
fn rust_client(output: &str, transport: Transport) -> RustClient {
    RustClient {
        output: output.to_string(),
        transport,
        transport_type_path: None,
        dual_transport: false,
        resource_features: false,
        service_clients: false,
        required_fields: Default::default(),
        handler_impls: None,
        protocols: vec![crate::config::ClientProtocol::Rest],
        connect_client_path: None,
        aggregate_protocol: None,
        connect_protocol: Default::default(),
        ignore_unknown_enum_values: false,
        error_module: None,
        form_encoded_methods: Vec::new(),
        path_fields_in_body_methods: Vec::new(),
        user_agent: None,
    }
}

/// The Python bindings wrap the Rust client, and their exception classes raise the errors of its
/// error module, so a Python client adds a Rust client if there is none and turns the error
/// module on.
fn require_client_error_module(cfg: &mut TrestleConfig) {
    if cfg.generate.clients.python.is_none() {
        return;
    }
    let rust = cfg
        .generate
        .clients
        .rust
        .get_or_insert_with(|| rust_client("crates/client/src", Transport::Cloud));
    if rust.error_module.is_none() {
        rust.error_module = Some(ErrorModule::default());
    }
}

/// Fill anything still missing via cliclack prompts.
fn prompt_missing(cfg: &mut TrestleConfig) -> Result<()> {
    if cfg.project.name.trim().is_empty() {
        let name: String = cliclack::input("Project name?")
            .interact()
            .map_err(|e| Error::other(format!("prompt failed: {e}")))?;
        cfg.project.name = name;
    }

    // proto_lib
    let pl = cliclack::select("Proto library?")
        .initial_value(cfg.generate.proto_lib)
        .item(ProtoLib::Buffa, "buffa", "required for Connect RPC / WASM")
        .item(ProtoLib::Prost, "prost", "historical default")
        .interact()
        .map_err(|e| Error::other(format!("prompt failed: {e}")))?;
    cfg.generate.proto_lib = pl;

    // servers
    let servers = cliclack::multiselect("Which servers to emit?")
        .item(ServerSel::Rest, "REST (Axum)", "")
        .item(ServerSel::Connect, "Connect RPC", "requires buffa")
        .required(false)
        .interact()
        .map_err(|e| Error::other(format!("prompt failed: {e}")))?;
    cfg.generate.servers = Servers {
        rest: servers.contains(&ServerSel::Rest),
        connect: servers.contains(&ServerSel::Connect),
    };

    // clients
    let clients = cliclack::multiselect("Which clients to emit?")
        .item(ClientSel::Rust, "Rust", "")
        .item(ClientSel::Python, "Python", "")
        .item(ClientSel::Node, "Node", "NAPI / TS / WASM")
        .required(false)
        .interact()
        .map_err(|e| Error::other(format!("prompt failed: {e}")))?;

    if clients.contains(&ClientSel::Rust) && cfg.generate.clients.rust.is_none() {
        cfg.generate.clients.rust = Some(rust_client("crates/client/src/gen", Transport::Cloud));
    }
    if clients.contains(&ClientSel::Python) && cfg.generate.clients.python.is_none() {
        cfg.generate.clients.python = Some(python_client(&cfg.project.name));
    }
    require_client_error_module(cfg);
    if clients.contains(&ClientSel::Node) && cfg.generate.clients.node.is_none() {
        let wasm = cliclack::confirm("Emit the WASM browser client?")
            .initial_value(false)
            .interact()
            .map_err(|e| Error::other(format!("prompt failed: {e}")))?;
        cfg.generate.clients.node = Some(NodeClient {
            napi: Some(NapiBindings {
                output: "crates/client/node/src".to_string(),
                error_ext_trait: String::new(),
            }),
            ts: None,
            wasm: wasm.then(|| WasmBindings {
                output: "crates/client/src".to_string(),
            }),
        });
    }

    // Output layout: confirm the models module dir (crate names derive from it).
    let models_dir: String = cliclack::input("Models module directory?")
        .default_input(&cfg.generate.models.dir)
        .interact()
        .map_err(|e| Error::other(format!("prompt failed: {e}")))?;
    cfg.generate.models.dir = models_dir;

    // Server layout + store integration only matter when a server is emitted.
    if cfg.generate.servers.rest {
        let server_out: String = cliclack::input("Server crate `src` directory?")
            .default_input(
                cfg.generate
                    .server
                    .output
                    .as_deref()
                    .unwrap_or("crates/server/src"),
            )
            .interact()
            .map_err(|e| Error::other(format!("prompt failed: {e}")))?;
        cfg.generate.server.output = Some(server_out);

        // olai-store integration: wiring the generated Resource/Label enums +
        // store glue. Off by default; a single confirm gates the whole set.
        let store = cliclack::confirm("Wire olai-store resource integration?")
            .initial_value(cfg.generate.server.store_integration)
            .interact()
            .map_err(|e| Error::other(format!("prompt failed: {e}")))?;
        cfg.generate.server.store_integration = store;
        // The resource enum + conversions are prerequisites for store glue, so
        // enabling the integration implies them.
        if store {
            cfg.generate.server.resource_enum = true;
            cfg.generate.server.object_conversions = true;
        }
    }

    Ok(())
}

#[derive(Copy, Clone, PartialEq, Eq)]
enum ServerSel {
    Rest,
    Connect,
}

#[derive(Copy, Clone, PartialEq, Eq)]
enum ClientSel {
    Rust,
    Python,
    Node,
}

fn write_buf_gen(generate: &GenerateConfig, path: &std::path::Path, force: bool) -> Result<()> {
    if path.exists() && !force {
        return Err(Error::other(format!(
            "{} already exists (use --force to overwrite)",
            path.display()
        )));
    }
    std::fs::write(path, emit_buf_gen(generate)).map_err(|e| Error::io_at(path, e))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args() -> ConfigArgs {
        ConfigArgs {
            name: None,
            description: None,
            proto_lib: None,
            servers: vec![],
            clients: vec![],
            rust_transport: None,
            node_napi: false,
            node_wasm: false,
            node_ts: false,
            out: PathBuf::from("trestle.yaml"),
            non_interactive: true,
            force: false,
        }
    }

    #[test]
    fn apply_flags_sets_buffa_and_servers() {
        let mut cfg = default_config();
        let a = ConfigArgs {
            proto_lib: Some(ProtoLibArg::Buffa),
            servers: vec![ServerArg::Rest, ServerArg::Connect],
            ..args()
        };
        apply_flags(&mut cfg, &a);
        assert!(matches!(cfg.generate.proto_lib, ProtoLib::Buffa));
        assert!(cfg.generate.servers.rest);
        assert!(cfg.generate.servers.connect);
    }

    #[test]
    fn apply_flags_rust_client_honours_wasm_transport() {
        let mut cfg = default_config();
        let a = ConfigArgs {
            clients: vec![ClientArg::Rust],
            rust_transport: Some(TransportArg::Wasm),
            ..args()
        };
        apply_flags(&mut cfg, &a);
        let rust = cfg.generate.clients.rust.expect("rust client set");
        assert!(matches!(rust.transport, Transport::Wasm));
    }

    #[test]
    fn apply_flags_python_only_adds_the_rust_client() {
        // The Python bindings wrap the Rust client and raise its error module's errors.
        let mut cfg = default_config();
        let a = ConfigArgs {
            name: Some("demo".into()),
            clients: vec![ClientArg::Python],
            ..args()
        };
        apply_flags(&mut cfg, &a);
        let rust = cfg
            .generate
            .clients
            .rust
            .as_ref()
            .expect("rust client added");
        assert!(rust.error_module.is_some());
        cfg.derive_defaults();
        cfg.validate(false).expect("python-only config validates");
    }

    #[test]
    fn apply_flags_node_defaults_to_napi() {
        // `--client node` with no variant flag still yields a usable NAPI client.
        let mut cfg = default_config();
        let a = ConfigArgs {
            clients: vec![ClientArg::Node],
            ..args()
        };
        apply_flags(&mut cfg, &a);
        let node = cfg.generate.clients.node.expect("node client set");
        assert!(node.napi.is_some());
        assert!(node.ts.is_none());
        assert!(node.wasm.is_none());
    }

    #[test]
    fn apply_flags_node_ts_variant_only() {
        let mut cfg = default_config();
        let a = ConfigArgs {
            clients: vec![ClientArg::Node],
            node_ts: true,
            ..args()
        };
        apply_flags(&mut cfg, &a);
        let node = cfg.generate.clients.node.expect("node client set");
        assert!(node.ts.is_some());
        // No napi flag and a variant given => napi not force-enabled.
        assert!(node.napi.is_none());
    }
}
