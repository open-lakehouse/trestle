//! Two-stage generation into `OUT_DIR`:
//!   1. `buffa-build` generates the models of `proto/example_edge_cases.proto`.
//!   2. `olai-codegen` (`Runtime::Buffa`, the generated `reqwest` transport) generates the client
//!      from the committed descriptor set `proto/example_edge_cases.bin`.
//!
//! `src/lib.rs` then `include!`s both.

use std::path::PathBuf;

use olai_codegen::{
    CodeGenConfig, CodeGenOutput, REQWEST_TRANSPORT_TYPE_PATH, RestClientOptions, Runtime,
    generate_code, parse_file_descriptor_set,
};
use protobuf::Message;
use protobuf::descriptor::FileDescriptorSet;

fn main() {
    let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let codegen_dir = manifest.join("../..");
    let proto = codegen_dir.join("proto/example_edge_cases.proto");
    let descriptors = codegen_dir.join("proto/example_edge_cases.bin");
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let models_dir = out.join("models");
    let client_dir = out.join("client");
    let common_dir = out.join("common_gen");
    for dir in [&models_dir, &client_dir, &common_dir] {
        std::fs::create_dir_all(dir).unwrap();
    }

    // 1. buffa models. The `google.api` imports are the ones the REST client fixture vendors.
    buffa_build::Config::new()
        .files(&[&proto])
        .includes(&[
            codegen_dir.join("proto"),
            codegen_dir.join("tests/rest_client_e2e/proto"),
        ])
        .generate_json(true)
        .generate_views(false)
        .out_dir(&models_dir)
        .include_file("_include.rs")
        .compile()
        .unwrap();

    // 2. The trestle client.
    let fds = FileDescriptorSet::parse_from_bytes(&std::fs::read(&descriptors).unwrap()).unwrap();
    let metadata = parse_file_descriptor_set(&fds).unwrap();
    let config = CodeGenConfig {
        context_type_path: "crate::Context".into(),
        // Unused: the clients return the generated error module's `Result`.
        result_type_path: "crate::Result".into(),
        models_path_template: "crate::models::{service}::{version}".into(),
        models_path_crate_template: "crate::models::{service}::{version}".into(),
        resource_store_crate_name: "olai_store".into(),
        runtime: Runtime::Buffa,
        transport_type_path: REQWEST_TRANSPORT_TYPE_PATH.into(),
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
            common: Some(common_dir),
            models: None,
            models_subdir: "_gen".into(),
            server: None,
            client: Some(client_dir),
            generate_resource_clients: true,
            python: None,
            node: None,
            node_ts: None,
            wasm: None,
        },
        generate_resource_enum: false,
        generate_store_integration: false,
        error_type_path: None,
        generate_object_conversions: false,
        bindings: None,
    };
    generate_code(&metadata, &config).unwrap();

    println!("cargo:rerun-if-changed={}", proto.display());
    println!("cargo:rerun-if-changed={}", descriptors.display());
    println!(
        "cargo:rerun-if-changed={}",
        codegen_dir.join("src").display()
    );
}
