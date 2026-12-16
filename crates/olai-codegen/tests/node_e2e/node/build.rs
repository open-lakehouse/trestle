//! The NAPI bindings, into the crate's `gen/` (gitignored), which `src/lib.rs` mounts at
//! `crate::codegen`.
//!
//! Not into `OUT_DIR`: that path reaches the crate only through `include!`, and the bindings
//! don't compile in a module that `include!`d code declares. napi-derive records each `#[napi]`
//! struct for the `#[napi] impl` of it with a factory (the root client's `from_url`), and in such
//! a module the impl expands first (`Did not find struct … parsed before expand #[napi] for
//! impl`). A binding crate declares its `mod codegen;` in source, as `src/lib.rs` does here.

include!("../gen.rs");

fn main() {
    let node = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap()).join("gen");
    // Start clean, so no file of an earlier generation lingers.
    let _ = std::fs::remove_dir_all(&node);
    generate(&node);
}
