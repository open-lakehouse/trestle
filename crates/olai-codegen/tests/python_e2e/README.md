# PyO3 bindings fixture

Checks that the Python (PyO3) bindings `olai-codegen` generates compile and pass
`clippy -D warnings`, against the client and the models (with their PyO3
wrappers) generated for the same protos. Nothing runs under Python: the crates
compiling is the assertion (`tests/rest_client_e2e` runs bindings in an
interpreter, opt-in). Two protos:

- `edge_cases/`: `proto/example_edge_cases.bin`. Among others, a delete that
  returns a response message (`DeleteKind`, `PyDeleteKindResponse`) next to an
  `Empty` one (`DeleteType`, `()`), and JSON fields that are only inputs.
- `example/`: `proto/example.bin`, the main fixture (the goldens'): the deletes
  `DeleteCatalog`/`DeleteSchema`, and the root client's flat bindings.

The generation turns on every Python option that changes the Rust of the
bindings (`_async` twins, keyword-only params, public modules, a `User-Agent`;
the client is on `olai_http::CloudClient`, so the root client takes
`token_provider=` too). Each proto is two crates, since the generated client and
bindings each live at `crate::codegen`:

- `client/`: the buffa models, the models `mod.rs` with the PyO3 wrappers
  (`pyo3_impls.rs`, behind the crate's `python` feature) and the client on
  `olai_http::CloudClient`, generated into `OUT_DIR`.
- `python/`: the bindings over the client crate, generated into `OUT_DIR` and
  mounted at `crate::codegen` through an `include!`d `#[path]` module. rustfmt
  doesn't follow an `include!`, so `cargo fmt` works before a build and leaves
  the generated code alone (unlike `node_e2e`, nothing is written to the source
  tree).

The build scripts share `gen.rs` (and the client ones `gen_client.rs`) and read
the committed descriptor sets (buffa-build too), so it needs no `protoc` and is
a member of the root workspace: CI's `clippy` (`cargo clippy --all-targets`) and
`test` (`cargo test --lib --tests`) jobs compile it with everything else. None of
the crates is published (`publish = false`, so release-plz skips them).

## Python and libpython

pyo3's build script runs a Python 3 interpreter (`python3` on `PATH`, or
`PYO3_PYTHON`) to configure the build, so building the workspace needs one. It
doesn't need libpython (a `python3-dev`): no binary links it.

- The crates are rlibs, not the cdylib an extension module is.
- pyo3 has its `extension-module` feature, so it doesn't ask the linker for
  libpython. That breaks a binary that calls into Python, which is why
- the crates are empty in their unit-test builds (`#![cfg(not(test))]` in
  `src/lib.rs`): the (empty) test binaries `cargo test --lib` builds reference
  no Python symbol and link on Linux and macOS without libpython. The lib itself
  is checked by `cargo clippy --all-targets` (and `cargo build`).

To check it alone:

```sh
cargo clippy --all-targets -p python-e2e-edge-cases -p python-e2e-example -- -D warnings
```

The build scripts rerun when olai-codegen's `src/` or the descriptor set changes.
