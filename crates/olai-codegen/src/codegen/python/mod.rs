//! Python code generation module
//!
//! - `bindings`: the PyO3 client classes
//! - `model_conversions`: the `#[pyclass]` wrappers of the models
//! - `errors`, `future`, `runtime`: the helper files of the bindings crate
//! - `package`: the pure-Python files (`_enums.py`, the public modules)
//! - `docs`: the docstrings of the methods

use proc_macro2::TokenStream;
use quote::quote;

use crate::analysis::RequestType;
use crate::codegen::{MethodHandler, PythonOptions};

mod bindings;
mod docs;
mod errors;
mod future;
mod model_conversions;
mod package;
mod runtime;
mod stream;

pub(crate) use bindings::{generate, main_module};
pub(crate) use model_conversions::generate_pyo3_impls;

pub(crate) use stream::generate as stream_file;

/// Whether a binding method returns a stream of messages (`py_stream.rs`): a server-streaming
/// RPC, with the root client on the Connect clients. The REST client reads the whole answer.
pub(crate) fn has_streams(services: &[crate::codegen::ServiceHandler<'_>]) -> bool {
    services
        .iter()
        .any(|service| service.methods().any(|method| streams_messages(&method)))
}

/// Whether the binding of `method` returns its messages as a stream; see [`has_streams`].
fn streams_messages(method: &MethodHandler<'_>) -> bool {
    method.plan.metadata.server_streaming
        && method.config.aggregate_protocol() == crate::codegen::ClientProtocol::Connect
}

/// The helper files of the Python bindings (error module, `PyFuture`, runtime), by file name.
pub(crate) fn helper_files(config: &crate::codegen::CodeGenConfig) -> Vec<(String, String)> {
    let bindings = config.bindings_config();
    let python = config.python_options();
    let mut files = vec![
        (
            "error.rs".to_string(),
            errors::generate(
                bindings,
                python,
                config.rest_client.error_module.is_some(),
                config.connect_error_module(),
                config.aggregate_protocol() == crate::codegen::ClientProtocol::Connect,
            ),
        ),
        (
            "runtime.rs".to_string(),
            runtime::generate(python.async_methods),
        ),
    ];
    if python.async_methods {
        files.push(("py_future.rs".to_string(), future::generate()));
    }
    files
}

/// The pure-Python package files (`_enums.py`, the public modules), by file name.
pub(crate) fn package_files(
    config: &crate::codegen::CodeGenConfig,
    plan: &crate::analysis::GenerationPlan,
    metadata: &crate::parsing::CodeGenMetadata,
) -> Vec<(String, String)> {
    let python = config.python_options();
    let services: Vec<_> = plan.services.iter().collect();
    let classes =
        model_conversions::ModelClasses::new(&services, metadata, config.models_layout, python);
    let mut files = Vec::new();
    if !classes.enums.is_empty() {
        files.push((
            "_enums.py".to_string(),
            package::enums_py(metadata, &classes.enums),
        ));
    }
    if python.public_modules {
        let handlers = crate::codegen::ServiceHandler::for_plan(plan, metadata, config);
        let scoped = handlers
            .iter()
            .filter(|s| s.emits_scoped_binding())
            .map(|s| {
                (
                    package_segment(python, &s.plan.package),
                    s.client_type().to_string(),
                )
            });
        let of_services = handlers.iter().filter(|s| s.has_service_client()).map(|s| {
            (
                package_segment(python, &s.plan.package),
                s.service_client_type().to_string(),
            )
        });
        let clients = scoped.chain(of_services);
        files.extend(package::public_modules(
            &python.module,
            &python.package.name,
            classes.public_names(),
            clients,
        ));
    }
    files
}

/// The `module = "…",` argument of a `#[pyclass]`: [`PythonOptions::module`], or its submodule
/// `segment`. The classes are defined outside the `#[pymodule]`, which sets it only for its own.
fn module_arg(options: &PythonOptions, segment: Option<&str>) -> TokenStream {
    let root = &options.module;
    let module = match segment {
        Some(segment) => format!("{root}.{segment}"),
        None => root.clone(),
    };
    quote! { module = #module, }
}

/// The Python submodule segment of a proto package: its [`PythonOptions::module_names`] entry,
/// else the segment before the version (`a.catalogs.v1` → `catalogs`).
fn package_segment<'a>(options: &'a PythonOptions, package: &'a str) -> &'a str {
    match options.module_names.get(package) {
        Some(name) => name,
        None => crate::codegen::package_models_segment(package).unwrap_or(package),
    }
}

const DOCS_TARGET_WIDTH: usize = 100;

fn is_list_method(method: &MethodHandler<'_>) -> bool {
    matches!(method.plan.request_type, RequestType::List)
}

/// The Rust ident of a Python-facing name (a keyword arg or attribute): the field name in snake
/// case (`volumeID` → `volume_id`), where a Python keyword gets a `_` suffix (`from` → `from_`) so
/// callers can pass it, then Rust keywords are escaped.
pub(crate) fn py_ident(field_name: &str) -> proc_macro2::Ident {
    let name = crate::utils::strings::snake_field(field_name);
    crate::utils::field_ident(&sanitize_python_field_name(&name))
}

fn sanitize_python_field_name(field_name: &str) -> String {
    match field_name {
        "not" | "and" | "or" | "is" | "in" | "def" | "class" | "if" | "else" | "elif" | "for"
        | "while" | "try" | "except" | "finally" | "with" | "as" | "import" | "from" | "pass"
        | "break" | "continue" | "return" | "yield" | "raise" | "assert" | "del" | "global"
        | "nonlocal" | "lambda" | "None" | "True" | "False" | "async" | "await" => {
            format!("{field_name}_")
        }
        _ => field_name.to_string(),
    }
}

fn clean_and_format_description(text: &str) -> String {
    let cleaned = text.trim();
    if cleaned.is_empty() {
        return String::new();
    }

    // Split on blank lines to preserve paragraph structure
    let paragraphs: Vec<String> = cleaned
        .split("\n\n")
        .map(|para| {
            para.lines()
                .map(|line| line.trim())
                .filter(|line| !line.is_empty())
                .collect::<Vec<_>>()
                .join(" ")
        })
        .filter(|para| !para.is_empty())
        .map(|para| textwrap::fill(&para, DOCS_TARGET_WIDTH))
        .collect();

    paragraphs.join("\n\n")
}
