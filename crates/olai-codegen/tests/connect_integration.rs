//! Generation-path tests for ConnectRPC clients (`ClientProtocol::Connect`).
//!
//! Drives `generate_code` over a synthetic, **annotation-light** service (no `google.api.http`) to
//! prove the Connect path: methods are kept without HTTP annotations, the low-level `client.rs`
//! adapts the connect-rust generated client, and the shared builder layer partitions
//! required-vs-optional from `field_behavior`. All emitted Rust must parse.

use std::collections::HashMap;
use std::path::Path;

use olai_codegen::parsing::types::{BaseType, UnifiedType};
use olai_codegen::parsing::{
    CodeGenMetadata, HttpPattern, MessageField, MessageInfo, MethodMetadata, ServiceInfo,
};
use olai_codegen::{ClientProtocols, CodeGenConfig, CodeGenOutput, generate_code};
use tempfile::TempDir;

/// A string field. `required` marks it `google.api.field_behavior = REQUIRED` (→ a constructor
/// arg); otherwise it is a proto3 `optional` scalar (→ a `with_*` setter), matching how a
/// non-required scalar would actually appear.
fn string_field(name: &str, required: bool) -> MessageField {
    MessageField {
        name: name.to_string(),
        json_name: None,
        response_header: None,
        request_header: None,
        emit_unpopulated: false,
        raw_body: false,
        unified_type: UnifiedType {
            base_type: BaseType::String,
            is_optional: !required,
            is_repeated: false,
        },
        documentation: None,
        oneof_variants: None,
        field_behavior: if required {
            vec![olai_codegen::FieldBehavior::Required]
        } else {
            vec![]
        },
        is_sensitive: false,
        resource_reference: None,
    }
}

/// A `ReadService` with one method `GetThing(GetThingRequest) -> Thing`, where the request has a
/// REQUIRED `name` and an optional `filter`, and **no HTTP annotation**.
fn connect_metadata() -> CodeGenMetadata {
    let request = MessageInfo {
        name: "GetThingRequest".to_string(),
        fields: vec![string_field("name", true), string_field("filter", false)],
        resource_descriptor: None,
        documentation: None,
    };
    let response = MessageInfo {
        name: "Thing".to_string(),
        fields: vec![],
        resource_descriptor: None,
        documentation: None,
    };

    let mut messages = HashMap::new();
    messages.insert("GetThingRequest".to_string(), request);
    messages.insert("Thing".to_string(), response);

    let method = MethodMetadata {
        service_name: "ReadService".to_string(),
        method_name: "GetThing".to_string(),
        input_type: "GetThingRequest".to_string(),
        output_type: "Thing".to_string(),
        server_streaming: false,
        http_rule_declared: false,
        authz: None,
        operation: None,
        http_rule: Default::default(),
        http_pattern: HttpPattern::default(),
        documentation: Some("Fetch one thing.".to_string()),
    };
    let service = ServiceInfo {
        name: "ReadService".to_string(),
        package: "example.read.v1".to_string(),
        documentation: None,
        methods: vec![method],
    };

    let mut services = HashMap::new();
    services.insert("ReadService".to_string(), service);

    CodeGenMetadata {
        messages,
        services,
        enums: HashMap::new(),
        packages: ["example.read.v1".to_string()].into(),
    }
}

fn connect_config(client_dir: &Path) -> CodeGenConfig {
    CodeGenConfig {
        context_type_path: "crate::Context".into(),
        result_type_path: "crate::Result".into(),
        models_path_template: "myproto::models::{service}::v1".into(),
        models_path_crate_template: "crate::models::{service}::v1".into(),
        resource_store_crate_name: "olai_store".into(),
        runtime: olai_codegen::Runtime::Buffa,
        transport_type_path: olai_codegen::DEFAULT_TRANSPORT_TYPE_PATH.into(),
        dual_transport: false,
        client_protocols: ClientProtocols {
            rest: false,
            connect: true,
        },
        connect_client_path: Some("myproto::connect_gen::example::read::v1".into()),
        connect_client: Default::default(),
        models_layout: Default::default(),
        required_fields: Default::default(),
        idiomatic_field_names: false,
        authz: None,
        rest_client: Default::default(),
        output: CodeGenOutput {
            common: Some(client_dir.join("common")),
            models: None,
            models_subdir: "_gen".into(),
            server: None,
            client: Some(client_dir.to_path_buf()),
            python: None,
            node: None,
            node_ts: None,
            wasm: None,
            generate_resource_clients: false,
        },
        generate_resource_enum: false,
        generate_store_integration: false,
        error_type_path: None,
        generate_object_conversions: false,
        bindings: None,
    }
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
}

#[test]
fn connect_client_is_generated_without_http_annotations() {
    let tmp = TempDir::new().unwrap();
    let client = tmp.path().join("client");
    std::fs::create_dir_all(client.join("common")).unwrap();

    let metadata = connect_metadata();
    let config = connect_config(&client);
    generate_code(&metadata, &config).expect("connect generation succeeds");

    let client_rs = read(&client.join("read/client.rs"));
    let builders_rs = read(&client.join("read/builders.rs"));

    // The low-level client is the Connect adapter, generic over the transport and wrapping the
    // connect-rust generated `ReadServiceClient`.
    assert!(
        client_rs.contains("ReadServiceConnectClient"),
        "missing Connect adapter type:\n{client_rs}"
    );
    assert!(
        client_rs.contains("myproto :: connect_gen :: example :: read :: v1 :: ReadServiceClient")
            || client_rs.contains("ReadServiceClient"),
        "adapter must wrap the connect-rust client:\n{client_rs}"
    );
    assert!(
        client_rs.contains("CloudTransport"),
        "adapter should default to the cloud transport:\n{client_rs}"
    );
    // The transport's body error is what the generated clients of connectrpc 0.7 ask for
    // (`Display`) and what those of 0.10 do (the boxed error).
    let bounds = client_rs.replace(char::is_whitespace, "");
    assert!(
        bounds.contains("::Error: ::std::fmt::Display+::std::convert::Into<::std::boxed::Box<dyn::std::error::Error+".replace(' ', "").as_str()),
        "{client_rs}"
    );
    // The adapter delegates to the connect-rust method and maps errors / unwraps the view.
    assert!(client_rs.contains("from_connect_error"), "{client_rs}");
    assert!(client_rs.contains("into_owned"), "{client_rs}");
    assert!(
        client_rs.contains("async fn get_thing"),
        "adapter method should be snake_case:\n{client_rs}"
    );

    // The builder partitions required vs optional from field_behavior: `name` is a constructor arg,
    // `filter` is a `with_*` setter.
    assert!(builders_rs.contains("GetThingBuilder"), "{builders_rs}");
    assert!(
        builders_rs.contains("name") && builders_rs.contains("fn with_filter"),
        "required `name` as ctor arg + optional `filter` as with_*:\n{builders_rs}"
    );
    // `filter` must NOT have become a constructor-only required arg.
    assert!(
        !builders_rs.contains("fn with_name"),
        "required field must not get a with_* setter:\n{builders_rs}"
    );

    // Everything emitted must be syntactically valid Rust.
    for f in [
        "read/client.rs",
        "read/builders.rs",
        "read/mod.rs",
        "mod.rs",
    ] {
        let src = read(&client.join(f));
        syn::parse_file(&src).unwrap_or_else(|e| panic!("{f} does not parse: {e}\n{src}"));
    }
}

#[test]
fn both_protocols_emit_side_by_side_under_subdirs() {
    let tmp = TempDir::new().unwrap();
    let client = tmp.path().join("client");
    std::fs::create_dir_all(client.join("common")).unwrap();

    // The REST client needs the HTTP rule that a Connect client alone does not.
    let mut metadata = connect_metadata();
    for service in metadata.services.values_mut() {
        for method in &mut service.methods {
            method.http_rule_declared = true;
        }
    }
    let mut config = connect_config(&client);
    config.client_protocols = ClientProtocols {
        rest: true,
        connect: true,
    };
    // Give the method an HTTP route so the REST client has something to emit. (The Connect client
    // emits it regardless.) We re-tag the request message's method by re-parsing isn't needed —
    // instead drive a routed service through the same generator below.
    // For this layout test it is enough that BOTH protocol dirs are produced for the service.
    generate_code(&metadata, &config).expect("dual generation succeeds");

    // Connect always lands under `read/connect/`.
    let connect_client = read(&client.join("read/connect/client.rs"));
    assert!(
        connect_client.contains("ReadServiceConnectClient"),
        "{connect_client}"
    );

    // REST lands under `read/rest/`. The single method here is routeless, so the REST client body
    // has no methods — but the files and module wiring must still be emitted and parse.
    for f in [
        "read/connect/client.rs",
        "read/connect/builders.rs",
        "read/connect/mod.rs",
        "read/rest/client.rs",
        "read/rest/mod.rs",
        "read/mod.rs",
        "mod.rs",
    ] {
        let path = client.join(f);
        assert!(path.exists(), "expected generated file {f}");
        let src = read(&path);
        syn::parse_file(&src).unwrap_or_else(|e| panic!("{f} does not parse: {e}\n{src}"));
    }

    // The service `mod.rs` namespaces the two protocols rather than glob-merging them.
    let service_mod = read(&client.join("read/mod.rs"));
    assert!(service_mod.contains("pub mod rest"), "{service_mod}");
    assert!(service_mod.contains("pub mod connect"), "{service_mod}");
}

#[test]
fn rest_client_needs_the_http_annotations() {
    let tmp = TempDir::new().unwrap();
    let client = tmp.path().join("client");
    std::fs::create_dir_all(client.join("common")).unwrap();

    let mut config = connect_config(&client);
    config.client_protocols.rest = true;
    let error = generate_code(&connect_metadata(), &config).unwrap_err();

    let message = error.to_string();
    assert!(
        message.contains("ReadService.GetThing")
            && message.contains("missing required google.api.http annotation"),
        "{message}"
    );
}

#[test]
fn server_streaming_method_returns_a_stream() {
    let tmp = TempDir::new().unwrap();
    let client = tmp.path().join("client");
    std::fs::create_dir_all(client.join("common")).unwrap();

    let mut metadata = connect_metadata();
    let service = metadata.services.get_mut("ReadService").unwrap();
    let mut watch = service.methods[0].clone();
    watch.method_name = "WatchThings".to_string();
    watch.server_streaming = true;
    service.methods.push(watch);
    generate_code(&metadata, &connect_config(&client)).expect("connect generation succeeds");

    let client_rs = read(&client.join("read/client.rs"));
    let builders_rs = read(&client.join("read/builders.rs"));
    for (file, src) in [("client.rs", &client_rs), ("builders.rs", &builders_rs)] {
        syn::parse_file(src).unwrap_or_else(|e| panic!("{file} does not parse: {e}\n{src}"));
    }

    // The adapter reads the connect-rust `ServerStream` message by message.
    let watch_fn = &client_rs[client_rs.find("fn watch_things").expect("watch_things")..];
    assert!(
        watch_fn.contains("BoxStream<'static, Result<Thing>>"),
        "{watch_fn}"
    );
    assert!(watch_fn.contains("stream.message().await"), "{watch_fn}");
    // The unary method is unchanged.
    let get_fn = &client_rs
        [client_rs.find("fn get_thing").unwrap()..client_rs.find("fn watch_things").unwrap()];
    assert!(
        get_fn.contains("into_owned") && !get_fn.contains("BoxStream"),
        "{get_fn}"
    );

    // Awaiting the builder collects the stream; `into_stream` hands it out.
    let watch_builder = &builders_rs[builders_rs.find("struct WatchThingsBuilder").unwrap()..];
    assert!(
        watch_builder.contains("pub fn into_stream(self) -> BoxStr<'static, Result<Thing>>"),
        "{watch_builder}"
    );
    assert!(
        watch_builder.contains("type Output = Result<Vec<Thing>>"),
        "{watch_builder}"
    );
    assert!(
        watch_builder.contains("try_collect().await"),
        "{watch_builder}"
    );
}

#[test]
fn builder_takes_a_repeated_enum_and_an_empty_request() {
    let tmp = TempDir::new().unwrap();
    let client = tmp.path().join("client");
    std::fs::create_dir_all(client.join("common")).unwrap();

    let mut metadata = connect_metadata();
    let mut kinds = string_field("kinds", false);
    kinds.unified_type = UnifiedType {
        base_type: BaseType::Enum("example.read.v1.Kind".to_string()),
        is_optional: false,
        is_repeated: true,
    };
    metadata
        .messages
        .get_mut("GetThingRequest")
        .unwrap()
        .fields
        .push(kinds);
    metadata.messages.insert(
        ".google.protobuf.Empty".to_string(),
        MessageInfo {
            name: ".google.protobuf.Empty".to_string(),
            fields: vec![],
            resource_descriptor: None,
            documentation: None,
        },
    );
    let service = metadata.services.get_mut("ReadService").unwrap();
    let mut ping = service.methods[0].clone();
    ping.method_name = "Ping".to_string();
    ping.input_type = ".google.protobuf.Empty".to_string();
    service.methods.push(ping);
    generate_code(&metadata, &connect_config(&client)).expect("connect generation succeeds");

    let client_rs = read(&client.join("read/client.rs"));
    let builders_rs = read(&client.join("read/builders.rs"));
    for (file, src) in [("client.rs", &client_rs), ("builders.rs", &builders_rs)] {
        syn::parse_file(src).unwrap_or_else(|e| panic!("{file} does not parse: {e}\n{src}"));
    }

    // Each value of the repeated enum is stored in the runtime's representation.
    let with_kinds = &builders_rs[builders_rs.find("fn with_kinds").expect("with_kinds")..];
    assert!(
        with_kinds.contains("I: IntoIterator<Item = Kind>"),
        "{with_kinds}"
    );
    assert!(
        with_kinds.contains("buffa::EnumValue::Known(kinds)"),
        "{with_kinds}"
    );

    // `Empty` is not in the models glob.
    let import = "use ::buffa_types::google::protobuf::Empty;";
    assert!(client_rs.contains(import), "{client_rs}");
    assert!(builders_rs.contains(import), "{builders_rs}");
}

/// `connect_config` with the bindings identity that makes codegen emit the aggregate client.
fn aggregate_config(client_dir: &Path) -> CodeGenConfig {
    let mut config = connect_config(client_dir);
    config.bindings = Some(olai_codegen::BindingsConfig {
        aggregate_client_name: "ExampleClient".into(),
        client_crate_name: "example-client".into(),
        py_error_type: "PyExampleError".into(),
        py_result_type: "PyExampleResult".into(),
        napi_error_ext_trait: String::new(),
        ts_error_base_class: String::new(),
        ts_error_code_prefix: String::new(),
        python: Default::default(),
    });
    config
}

fn generate_aggregate(config: &CodeGenConfig, client_dir: &Path) -> String {
    std::fs::create_dir_all(client_dir.join("common")).unwrap();
    generate_code(&connect_metadata(), config).expect("connect generation succeeds");
    let aggregate = read(&client_dir.join("client.rs"));
    syn::parse_file(&aggregate).unwrap_or_else(|e| panic!("client.rs: {e}\n{aggregate}"));
    aggregate
}

#[test]
fn aggregate_client_is_built_on_the_connect_clients() {
    let tmp = TempDir::new().unwrap();
    let client = tmp.path().join("client");
    let mut config = aggregate_config(&client);
    config.connect_client.protocol = olai_codegen::ConnectProtocol::Grpc;
    let aggregate = generate_aggregate(&config, &client);

    // The per-service client is the Connect adapter over a `CloudTransport`, in gRPC.
    assert!(
        aggregate.contains(
            "pub fn read_client(&self) -> crate::codegen::read::ReadServiceConnectClient"
        ),
        "{aggregate}"
    );
    assert!(
        aggregate.contains("CloudTransport::new(self.client.clone())"),
        "{aggregate}"
    );
    assert!(
        aggregate.contains("::connectrpc::Protocol::Grpc"),
        "{aggregate}"
    );
    // gRPC needs HTTP/2, so every constructor takes the settings of `client_options()`.
    assert!(aggregate.contains(".with_http2_only()"), "{aggregate}");
    assert!(
        !aggregate.contains("CloudClient::new_unauthenticated()"),
        "{aggregate}"
    );
    // The method of the HTTP-rule-less RPC is on the root client.
    assert!(aggregate.contains("pub fn get_thing(&self"), "{aggregate}");

    // Without the option, the Connect protocol and HTTP/1.1 stay possible.
    let aggregate = generate_aggregate(&aggregate_config(&client), &client);
    assert!(
        aggregate.contains("::connectrpc::Protocol::Connect"),
        "{aggregate}"
    );
    assert!(!aggregate.contains("with_http2_only"), "{aggregate}");
}

#[test]
fn rest_stays_the_aggregate_protocol_unless_connect_is_asked_for() {
    let tmp = TempDir::new().unwrap();
    let mut config = aggregate_config(tmp.path());
    assert_eq!(
        config.aggregate_protocol(),
        olai_codegen::ClientProtocol::Connect
    );
    config.client_protocols.rest = true;
    assert_eq!(
        config.aggregate_protocol(),
        olai_codegen::ClientProtocol::Rest
    );
    config.connect_client.aggregate = true;
    assert_eq!(
        config.aggregate_protocol(),
        olai_codegen::ClientProtocol::Connect
    );
}

#[test]
fn service_clients_keep_each_service_apart() {
    let tmp = TempDir::new().unwrap();
    let client = tmp.path().join("client");
    let mut config = aggregate_config(&client);
    config.rest_client.service_clients = true;
    let aggregate = generate_aggregate(&config, &client);

    assert!(aggregate.contains("pub struct ReadService"), "{aggregate}");
    assert!(
        aggregate.contains("pub fn read(&self) -> ReadService"),
        "{aggregate}"
    );
    // The method moved from the root client to the service client, which names its builder by
    // module: another service may have a `GetThingBuilder` too.
    let root = &aggregate[..aggregate.find("pub struct ReadService").unwrap()];
    assert!(!root.contains("fn get_thing"), "{root}");
    assert!(
        aggregate.contains("-> crate::codegen::read::GetThingBuilder"),
        "{aggregate}"
    );
}

#[test]
fn connect_aggregate_bindings_need_python_and_the_cloud_transport() {
    let tmp = TempDir::new().unwrap();
    let mut config = aggregate_config(tmp.path());
    config.output.node_ts = Some(tmp.path().join("node_ts"));
    assert!(matches!(
        config.validate(),
        Err(olai_codegen::Error::BindingsRequireRest)
    ));

    let mut config = aggregate_config(tmp.path());
    config.output.python = Some(tmp.path().join("python"));
    config.transport_type_path = olai_codegen::REQWEST_TRANSPORT_TYPE_PATH.into();
    assert!(matches!(
        config.validate(),
        Err(olai_codegen::Error::ConnectAggregateTransport)
    ));
}

#[test]
fn python_reads_a_server_streaming_rpc_as_it_arrives() {
    let tmp = TempDir::new().unwrap();
    let client = tmp.path().join("client");
    let python = tmp.path().join("python");
    std::fs::create_dir_all(client.join("common")).unwrap();

    let mut metadata = connect_metadata();
    let service = metadata.services.get_mut("ReadService").unwrap();
    let mut watch = service.methods[0].clone();
    watch.method_name = "WatchThings".to_string();
    watch.server_streaming = true;
    service.methods.push(watch);
    let mut config = aggregate_config(&client);
    config.output.python = Some(python.clone());
    config.bindings.as_mut().unwrap().python = Some(olai_codegen::PythonOptions {
        package: olai_codegen::PyPackageConfig {
            dir: tmp.path().join("package"),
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
    generate_code(&metadata, &config).expect("generation succeeds");

    let module = read(&python.join("mod.rs"));
    syn::parse_file(&module).unwrap_or_else(|e| panic!("mod.rs: {e}\n{module}"));
    let stream = read(&python.join("py_stream.rs"));
    syn::parse_file(&stream).unwrap_or_else(|e| panic!("py_stream.rs: {e}\n{stream}"));

    // An iterator, and an async iterator from the `_async` twin; no list of the whole answer.
    let watch = &module[module.find("pub fn watch_things").expect("watch_things")..];
    assert!(watch.contains("py_stream::PyStream<PyThing>"), "{watch}");
    assert!(
        watch.contains("py_stream::PyAsyncStream<PyThing>"),
        "{watch}"
    );
    assert!(watch.contains("request.into_stream()"), "{watch}");
    assert!(!watch.contains("Vec<PyThing>"), "{watch}");
    assert!(
        module.contains("use crate::codegen::py_stream::MessageStream;"),
        "{module}"
    );
    assert!(stream.contains("fn __anext__"), "{stream}");
    // The unary method still returns its one message.
    assert!(module.contains("PyExampleResult<PyThing>"), "{module}");
}

fn python_options(tmp: &Path) -> olai_codegen::PythonOptions {
    olai_codegen::PythonOptions {
        package: olai_codegen::PyPackageConfig {
            dir: tmp.join("package"),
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
    }
}

/// [`connect_metadata`] with a plain `bool errorIfMissing` in the request.
fn camel_case_metadata() -> CodeGenMetadata {
    let mut metadata = connect_metadata();
    let mut field = string_field("errorIfMissing", false);
    field.unified_type = UnifiedType {
        base_type: BaseType::Bool,
        is_optional: false,
        is_repeated: false,
    };
    let request = metadata.messages.get_mut("GetThingRequest").unwrap();
    request.fields.push(field);
    metadata
}

#[test]
fn arguments_and_setters_are_snake_case() {
    let tmp = TempDir::new().unwrap();
    let client = tmp.path().join("client");
    let python = tmp.path().join("python");
    std::fs::create_dir_all(client.join("common")).unwrap();
    let mut config = aggregate_config(&client);
    config.output.python = Some(python.clone());
    config.bindings.as_mut().unwrap().python = Some(python_options(tmp.path()));
    generate_code(&camel_case_metadata(), &config).expect("generation succeeds");

    // A field without presence is a required argument; the model keeps the proto name.
    let builders = read(&client.join("read/builders.rs"));
    syn::parse_file(&builders).unwrap_or_else(|e| panic!("builders.rs: {e}\n{builders}"));
    assert!(builders.contains("error_if_missing: bool"), "{builders}");
    assert!(
        builders.contains("errorIfMissing: error_if_missing"),
        "{builders}"
    );
    let module = read(&python.join("mod.rs"));
    assert!(
        module.contains("signature = (name, error_if_missing, *, filter = None)"),
        "{module}"
    );

    // With `RequiredFields::Annotated` it is a setter, which leaves the default when given nothing.
    config.required_fields = olai_codegen::RequiredFields::Annotated;
    generate_code(&camel_case_metadata(), &config).expect("generation succeeds");
    let builders = read(&client.join("read/builders.rs"));
    syn::parse_file(&builders).unwrap_or_else(|e| panic!("builders.rs: {e}\n{builders}"));
    assert!(
        builders.contains("pub fn with_error_if_missing("),
        "{builders}"
    );
    assert!(
        builders.contains("if let Some(error_if_missing) = error_if_missing.into()"),
        "{builders}"
    );
    assert!(
        builders.contains("self.request.errorIfMissing = error_if_missing"),
        "{builders}"
    );
    let module = read(&python.join("mod.rs"));
    assert!(
        module.contains("signature = (name, *, filter = None, error_if_missing = None)"),
        "{module}"
    );
    assert!(
        module.contains(".with_error_if_missing(error_if_missing)"),
        "{module}"
    );
}

#[test]
fn idiomatic_field_names_address_the_snake_case_field_of_the_model() {
    let tmp = TempDir::new().unwrap();
    let client = tmp.path().join("client");
    let python = tmp.path().join("python");
    std::fs::create_dir_all(client.join("common")).unwrap();
    let mut config = aggregate_config(&client);
    config.output.python = Some(python.clone());
    config.bindings.as_mut().unwrap().python = Some(python_options(tmp.path()));
    config.required_fields = olai_codegen::RequiredFields::Annotated;
    config.idiomatic_field_names = true;
    generate_code(&camel_case_metadata(), &config).expect("generation succeeds");

    let builders = read(&client.join("read/builders.rs"));
    syn::parse_file(&builders).unwrap_or_else(|e| panic!("builders.rs: {e}\n{builders}"));
    assert!(
        builders.contains("self.request.error_if_missing = error_if_missing"),
        "{builders}"
    );
    assert!(!builders.contains("request.errorIfMissing"), "{builders}");
}

#[test]
fn error_module_of_a_connect_only_client_holds_the_connect_error() {
    let tmp = TempDir::new().unwrap();
    let client = tmp.path().join("client");
    let python = tmp.path().join("python");
    std::fs::create_dir_all(client.join("common")).unwrap();
    let mut config = aggregate_config(&client);
    config.output.python = Some(python.clone());
    config.bindings.as_mut().unwrap().python = Some(python_options(tmp.path()));

    // Without the option, the crate writes `crate::error` and its reading for Python.
    generate_code(&connect_metadata(), &config).expect("generation succeeds");
    assert!(!client.join("error.rs").exists());
    let adapter = read(&client.join("read/client.rs"));
    assert!(
        adapter.contains("crate::error::from_connect_error"),
        "{adapter}"
    );
    let py_errors = read(&python.join("error.rs"));
    assert!(
        !py_errors.contains("impl ApiErrorAnswer for"),
        "{py_errors}"
    );
    // A client on the Connect clients raises the exception of the error code.
    assert!(
        py_errors.contains("Some(\"already_exists\") =>"),
        "{py_errors}"
    );
    assert!(
        py_errors.contains("add_subclass(AlreadyExistsError)"),
        "{py_errors}"
    );
    assert!(!py_errors.contains("ConflictError"), "{py_errors}");
    let module = read(&python.join("mod.rs"));
    assert!(module.contains("AlreadyExistsError"), "{module}");

    config.rest_client.error_module = Some(Default::default());
    generate_code(&connect_metadata(), &config).expect("generation succeeds");
    let errors = read(&client.join("error.rs"));
    syn::parse_file(&errors).unwrap_or_else(|e| panic!("error.rs: {e}\n{errors}"));
    assert!(
        errors.contains("Rpc(::connectrpc::ConnectError)"),
        "{errors}"
    );
    assert!(errors.contains("Transport(::olai_http::Error)"), "{errors}");
    assert!(!errors.contains("reqwest"), "{errors}");
    let adapter = read(&client.join("read/client.rs"));
    assert!(
        adapter.contains("crate::codegen::error::from_connect_error"),
        "{adapter}"
    );
    // The exception classes read the code, the status of the code and the details.
    let py_errors = read(&python.join("error.rs"));
    syn::parse_file(&py_errors).unwrap_or_else(|e| panic!("error.rs: {e}\n{py_errors}"));
    assert!(py_errors.contains("ClientError::Rpc(e)"), "{py_errors}");
    assert!(py_errors.contains("e.code.as_str()"), "{py_errors}");
}

#[test]
fn python_module_of_a_package_can_be_named() {
    let tmp = TempDir::new().unwrap();
    let client = tmp.path().join("client");
    let python = tmp.path().join("python");
    std::fs::create_dir_all(client.join("common")).unwrap();
    let mut config = aggregate_config(&client);
    // A class of the package: the client of its service.
    config.rest_client.service_clients = true;
    config.output.python = Some(python.clone());
    let mut options = python_options(tmp.path());
    options.public_modules = true;
    config.bindings.as_mut().unwrap().python = Some(options.clone());

    // By default, the segment before the version.
    generate_code(&connect_metadata(), &config).expect("generation succeeds");
    let module = read(&python.join("mod.rs"));
    assert!(
        module.contains("module = \"example._core.read\""),
        "{module}"
    );
    assert!(tmp.path().join("package/read.py").exists());

    options
        .module_names
        .insert("example.read.v1".into(), "models".into());
    config.bindings.as_mut().unwrap().python = Some(options);
    generate_code(&connect_metadata(), &config).expect("generation succeeds");
    let module = read(&python.join("mod.rs"));
    assert!(!module.contains("example._core.read"), "{module}");
    assert!(
        module.contains("module = \"example._core.models\""),
        "{module}"
    );
    assert!(tmp.path().join("package/models.py").exists());
    assert!(!tmp.path().join("package/read.py").exists());
}
