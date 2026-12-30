// The generation of the fixture, `include!`d by every member's `build.rs` (a client crate's
// also includes `gen_client.rs`).
//
// Each fixture generates from one of olai-codegen's committed descriptor sets (built with
// `--include_imports`); buffa-build reads it too, so no `protoc` is needed.

use std::path::{Path, PathBuf};

use olai_codegen::{
    BindingsConfig, CodeGenConfig, CodeGenOutput, RestClientOptions, Runtime, generate_code,
    parse_file_descriptor_set,
};
use protobuf::Message;
use protobuf::descriptor::FileDescriptorSet;

/// One proto fixture: a client crate and the bindings crate over it. Each build uses one
/// fixture and half of the methods, hence the `dead_code` allowances.
#[allow(dead_code)]
struct Fixture {
    /// The descriptor set under olai-codegen's `proto/`.
    descriptors: &'static str,
    /// The proto files of the descriptor set to build models for.
    files: &'static [&'static str],
    /// The client crate's name in Rust (the bindings import the clients from it).
    client_crate: &'static str,
    /// The aggregate root client.
    aggregate_client: &'static str,
}

/// `proto/example_edge_cases.bin`.
#[allow(dead_code)]
const EDGE_CASES: Fixture = Fixture {
    descriptors: "example_edge_cases.bin",
    files: &["example_edge_cases.proto"],
    client_crate: "node_e2e_edge_cases_client",
    aggregate_client: "EdgeClient",
};

/// `proto/example.bin`, the main fixture (the goldens').
#[allow(dead_code)]
const EXAMPLE: Fixture = Fixture {
    descriptors: "example.bin",
    files: &[
        "example_models.proto",
        "example_repeated_params.proto",
        "example_schemas.proto",
        "example_service.proto",
        "example_tag_assignments.proto",
    ],
    client_crate: "node_e2e_example_client",
    aggregate_client: "ExampleClient",
};

/// olai-codegen's directory, from a member crate's.
fn codegen_dir() -> PathBuf {
    PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap()).join("../../../..")
}

impl Fixture {
    /// The committed descriptor set.
    fn descriptors(&self) -> PathBuf {
        let path = codegen_dir().join("proto").join(self.descriptors);
        println!("cargo:rerun-if-changed={}", path.display());
        println!(
            "cargo:rerun-if-changed={}",
            codegen_dir().join("src").display()
        );
        path
    }

    /// Generate the client (into `OUT_DIR`) and the NAPI bindings (into `node`): the client on
    /// `olai_http::CloudClient` with its error module, as the bindings' `from_url` expects, and
    /// the bindings over the client crate.
    fn generate(&self, node: &Path) {
        let out = out_dir();
        let client = out.join("client");
        let common = out.join("common_gen");
        let node_ts = out.join("node_ts");
        for dir in [&client, &common, &node_ts] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::fs::create_dir_all(node).unwrap();
        let config = CodeGenConfig {
            context_type_path: "crate::Context".into(),
            // Unused: the clients return the generated error module's `Result`.
            result_type_path: "crate::Result".into(),
            models_path_template: format!("{}::models::{{service}}::{{version}}", self.client_crate),
            models_path_crate_template: "crate::models::{service}::{version}".into(),
            resource_store_crate_name: "olai_store".into(),
            runtime: Runtime::Buffa,
            transport_type_path: olai_codegen::DEFAULT_TRANSPORT_TYPE_PATH.into(),
            dual_transport: false,
            client_protocols: olai_codegen::ClientProtocols::default(),
            connect_client_path: None,
            connect_client: Default::default(),
            models_layout: Default::default(),
            required_fields: Default::default(),
            idiomatic_field_names: false,
            authz: None,
            rest_client: RestClientOptions {
                error_module: Some(Default::default()),
                ..Default::default()
            },
            output: CodeGenOutput {
                common: Some(common),
                models: None,
                models_subdir: "_gen".into(),
                server: None,
                client: Some(client),
                generate_resource_clients: true,
                python: None,
                node: Some(node.to_path_buf()),
                node_ts: Some(node_ts),
                wasm: None,
            },
            generate_resource_enum: false,
            generate_store_integration: false,
            error_type_path: None,
            generate_object_conversions: false,
            bindings: Some(BindingsConfig {
                aggregate_client_name: self.aggregate_client.into(),
                client_crate_name: self.client_crate.into(),
                py_error_type: "PyFixtureError".into(),
                py_result_type: "PyFixtureResult".into(),
                napi_error_ext_trait: "NapiErrorExt".into(),
                ts_error_base_class: "FixtureError".into(),
                ts_error_code_prefix: "FIXTURE".into(),
                python: None,
            }),
        };
        let bytes = std::fs::read(self.descriptors()).unwrap();
        let fds = FileDescriptorSet::parse_from_bytes(&bytes).unwrap();
        let metadata = parse_file_descriptor_set(&fds).unwrap();
        generate_code(&metadata, &config).unwrap();
    }

    /// A node crate's build: the NAPI bindings, into the crate's `gen/` (gitignored), which its
    /// `src/lib.rs` mounts at `crate::codegen`.
    ///
    /// Not into `OUT_DIR`: that path reaches the crate only through `include!`, and the bindings
    /// don't compile in a module that `include!`d code declares. napi-derive records each
    /// `#[napi]` struct for the `#[napi] impl` of it with a factory (the root client's
    /// `from_url`), and in such a module the impl expands first (`Did not find struct … parsed
    /// before expand #[napi] for impl`). A binding crate declares its `mod codegen;` in source,
    /// as `src/lib.rs` does here.
    #[allow(dead_code)]
    fn build_node(&self) {
        let node = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap()).join("gen");
        // Start clean, so no file of an earlier generation lingers.
        let _ = std::fs::remove_dir_all(&node);
        self.generate(&node);
    }
}

fn out_dir() -> PathBuf {
    PathBuf::from(std::env::var("OUT_DIR").unwrap())
}
