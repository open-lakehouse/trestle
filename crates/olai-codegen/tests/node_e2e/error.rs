//! The error module the generated bindings expect of a node crate at `crate::error`: the
//! `NapiErrorExt` extension (`default_error`) and `convert_error`. Shared by the node crates,
//! each of which names its client crate's error `crate::ClientError`.

/// A client error as a NAPI error.
pub fn convert_error(error: &crate::ClientError) -> napi::Error {
    napi::Error::new(napi::Status::GenericFailure, error.to_string())
}

/// `default_error`: a client result as a NAPI result.
pub trait NapiErrorExt<T> {
    fn default_error(self) -> napi::Result<T>;
}

impl<T> NapiErrorExt<T> for Result<T, crate::ClientError> {
    fn default_error(self) -> napi::Result<T> {
        self.map_err(|e| convert_error(&e))
    }
}
