// The generation of the fixture, `include!`d by `client/build.rs` and `node/build.rs`.
//
// Both generate from olai-codegen's committed descriptor set `proto/example_edge_cases.bin`
// (built with `--include_imports`); buffa-build reads it too, so no `protoc` is needed.

use std::path::{Path, PathBuf};

use olai_codegen::{
    BindingsConfig, CodeGenConfig, CodeGenOutput, RestClientOptions, Runtime, generate_code,
    parse_file_descriptor_set,
};
use protobuf::Message;
use protobuf::descriptor::FileDescriptorSet;

/// The committed descriptor set, relative to a member crate.
fn descriptors() -> PathBuf {
    let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let path = manifest.join("../../../proto/example_edge_cases.bin");
    println!("cargo:rerun-if-changed={}", path.display());
    println!(
        "cargo:rerun-if-changed={}",
        manifest.join("../../../src").display()
    );
    path
}

fn out_dir() -> PathBuf {
    PathBuf::from(std::env::var("OUT_DIR").unwrap())
}

/// Generate the client (into `OUT_DIR`) and the NAPI bindings (into `node`): the client on
/// `olai_http::CloudClient` with its error module, as the bindings' `from_url` expects, and the
/// bindings over the client crate `node_e2e_client`.
fn generate(node: &Path) {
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
        models_path_template: "node_e2e_client::models::{service}::{version}".into(),
        models_path_crate_template: "crate::models::{service}::{version}".into(),
        resource_store_crate_name: "olai_store".into(),
        runtime: Runtime::Buffa,
        transport_type_path: olai_codegen::DEFAULT_TRANSPORT_TYPE_PATH.into(),
        dual_transport: false,
        client_protocols: olai_codegen::ClientProtocols::default(),
        connect_client_path: None,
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
            aggregate_client_name: "EdgeClient".into(),
            client_crate_name: "node_e2e_client".into(),
            py_error_type: "PyEdgeError".into(),
            py_result_type: "PyEdgeResult".into(),
            napi_error_ext_trait: "NapiErrorExt".into(),
            ts_error_base_class: "EdgeError".into(),
            ts_error_code_prefix: "EDGE".into(),
            python: None,
        }),
    };
    let bytes = std::fs::read(descriptors()).unwrap();
    let fds = FileDescriptorSet::parse_from_bytes(&bytes).unwrap();
    let metadata = parse_file_descriptor_set(&fds).unwrap();
    generate_code(&metadata, &config).unwrap();
}
