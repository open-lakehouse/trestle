// The generation of the fixture, `include!`d by every member's `build.rs` (a client crate's
// also includes `gen_client.rs`).
//
// Each fixture generates from one of olai-codegen's committed descriptor sets (built with
// `--include_imports`); buffa-build reads it too, so no `protoc` is needed.

use std::path::PathBuf;

use olai_codegen::{
    BindingsConfig, CodeGenConfig, CodeGenOutput, PyPackageConfig, PythonOptions,
    RestClientOptions, Runtime, generate_code, parse_file_descriptor_set,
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
    /// The client crate's name in Rust (the bindings import the clients and models from it).
    client_crate: &'static str,
    /// The aggregate root client.
    aggregate_client: &'static str,
    /// The import name of the generated Python package (the extension module is
    /// `<package>._core`).
    package: &'static str,
}

/// `proto/example_edge_cases.bin`.
#[allow(dead_code)]
const EDGE_CASES: Fixture = Fixture {
    descriptors: "example_edge_cases.bin",
    files: &["example_edge_cases.proto"],
    client_crate: "python_e2e_edge_cases_client",
    aggregate_client: "EdgeClient",
    package: "edge",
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
    client_crate: "python_e2e_example_client",
    aggregate_client: "ExampleClient",
    package: "example",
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

    /// The parsed descriptor set.
    fn descriptor_set(&self) -> FileDescriptorSet {
        let bytes = std::fs::read(self.descriptors()).unwrap();
        FileDescriptorSet::parse_from_bytes(&bytes).unwrap()
    }

    /// Generate everything into `OUT_DIR`: the models `mod.rs` with the PyO3 wrappers
    /// (`models/_gen/`), the client on `olai_http::CloudClient` with its error module
    /// (`client/`), the PyO3 bindings over the client crate (`python/`) and the Python
    /// package files (`pkg/`, unused). Each crate mounts its part.
    fn generate(&self) {
        let out = out_dir();
        let gen_dir = models_gen_dir();
        let client = out.join("client");
        let python = out.join("python");
        let package_dir = out.join("pkg").join(self.package);
        for dir in [&gen_dir, &client, &python, &package_dir] {
            std::fs::create_dir_all(dir).unwrap();
        }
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
                common: Some(gen_dir.clone()),
                models: Some(out.join("models")),
                models_subdir: "_gen".into(),
                server: None,
                client: Some(client),
                generate_resource_clients: true,
                python: Some(python),
                node: None,
                node_ts: None,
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
                // Every option that changes the Rust the bindings are made of.
                python: Some(PythonOptions {
                    package: PyPackageConfig {
                        dir: package_dir,
                        name: self.package.into(),
                    },
                    error_base_class: "FixtureError".into(),
                    module: format!("{}._core", self.package),
                    async_methods: true,
                    keyword_only: true,
                    public_modules: true,
                    user_agent: Some(format!("{}-python", self.package)),
                    exports: vec![],
                    default_signer: None,
                    submodules: vec![],
                    module_names: Default::default(),
                    value_types: Default::default(),
                }),
            }),
        };
        let metadata = parse_file_descriptor_set(&self.descriptor_set()).unwrap();
        generate_code(&metadata, &config).unwrap();
    }

    /// A python crate's build: the bindings, mounted at `crate::codegen` by `src/lib.rs`
    /// through `OUT_DIR/python_mod.rs` (`#[path]` needs a literal path).
    #[allow(dead_code)]
    fn build_python(&self) {
        self.generate();
        mount(
            "python_mod.rs",
            "codegen",
            &out_dir().join("python").join("mod.rs"),
        );
    }
}

fn out_dir() -> PathBuf {
    PathBuf::from(std::env::var("OUT_DIR").unwrap())
}

/// The models directory olai-codegen writes the `mod.rs` and the PyO3 wrappers into, next to
/// the buffa models.
fn models_gen_dir() -> PathBuf {
    out_dir().join("models").join("_gen")
}

/// Write `OUT_DIR/<file>`, which declares `pub mod <module>` at `path`, for an `include!`.
fn mount(file: &str, module: &str, path: &std::path::Path) {
    std::fs::write(
        out_dir().join(file),
        format!(
            "#[path = {:?}]\npub mod {module};\n",
            path.display().to_string()
        ),
    )
    .unwrap();
}
