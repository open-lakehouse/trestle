pub type Result<T, E = Error> = std::result::Result<T, E>;

#[derive(thiserror::Error, Debug)]
pub enum Error {
    #[error("Build error: {0}")]
    Build(String),

    #[error("bindings config is required when python, node, or node_ts output is enabled")]
    MissingBindingsConfig,

    #[error("connect_client_path is required when the Connect client protocol is enabled")]
    MissingConnectClientPath,

    #[error(
        "the node, node_ts and wasm bindings build on the REST client; they require the aggregate client to be the REST one"
    )]
    BindingsRequireRest,

    #[error(
        "the Connect aggregate client sends through `olai_http::connectrpc::CloudTransport`; it requires the default transport (`olai_http::CloudClient`)"
    )]
    ConnectAggregateTransport,

    #[error("Missing annotation for {object}: {message}")]
    MissingAnnotation { object: String, message: String },

    #[error("Invalid annotation for {object}: {message}")]
    InvalidAnnotation { object: String, message: String },

    #[error("Invalid value type `{message}`: {reason}")]
    InvalidValueType { message: String, reason: String },

    #[error("Invalid models_path template `{template}`: {source}")]
    InvalidModelsPathTemplate {
        template: String,
        #[source]
        source: syn::Error,
    },

    #[error("Invalid Rust path `{path}` derived from proto message `{message}`: {source}")]
    InvalidRustPath {
        path: String,
        message: String,
        #[source]
        source: syn::Error,
    },

    #[error("Invalid error_type_path `{path}`: {source}")]
    InvalidErrorTypePath {
        path: String,
        #[source]
        source: syn::Error,
    },

    #[error("Invalid {field} `{path}`: {source}")]
    InvalidConfigPath {
        field: &'static str,
        path: String,
        #[source]
        source: syn::Error,
    },

    #[error(
        "Failed to parse generated tokens as a Rust file: {source}\n--- generated tokens ---\n{tokens}"
    )]
    GeneratedParse {
        tokens: String,
        #[source]
        source: syn::Error,
    },

    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
}
