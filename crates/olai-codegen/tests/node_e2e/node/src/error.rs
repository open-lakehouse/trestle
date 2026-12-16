//! The error module the generated bindings expect of a node crate at `crate::error`: the
//! `NapiErrorExt` extension (`default_error`) and `convert_error`.

/// A client error as a NAPI error.
pub fn convert_error(error: &node_e2e_client::error::Error) -> napi::Error {
    napi::Error::new(napi::Status::GenericFailure, error.to_string())
}

/// `default_error`: a client result as a NAPI result.
pub trait NapiErrorExt<T> {
    fn default_error(self) -> napi::Result<T>;
}

impl<T> NapiErrorExt<T> for Result<T, node_e2e_client::error::Error> {
    fn default_error(self) -> napi::Result<T> {
        self.map_err(|e| convert_error(&e))
    }
}
