# NAPI bindings fixture

Checks that the NAPI-RS (Node) bindings `olai-codegen` generates compile,
against the client generated for the same protos and real buffa models.
Nothing runs under Node: the crates compiling is the assertion. Two protos:

- `edge_cases/`: `proto/example_edge_cases.bin`. Among others, a delete that
  returns a response message (`DeleteKind`, a `Buffer` natively) next to an
  `Empty` one (`DeleteType`, `()`).
- `example/`: `proto/example.bin`, the main fixture (the goldens'): the deletes
  `DeleteCatalog`/`DeleteSchema`, and the root client's flat bindings
  (`list_by_tags` with a required list, `fetch_tag_assignment` named by its
  `operation_id`).

Each is two crates, since the generated client and bindings each live at
`crate::codegen`:

- `client/`: the buffa models and the client on `olai_http::CloudClient` (what
  the bindings' `from_url` builds), generated into `OUT_DIR`.
- `node/`: the bindings over the client crate, generated into `node/gen/`
  (gitignored) and mounted with `#[path]`, plus the `crate::error` module
  (`../error.rs`: `NapiErrorExt`, `convert_error`) a binding crate provides. Not
  from `OUT_DIR`: napi-derive rejects the root client's `#[napi(factory)]` impl
  in a module declared by `include!`d code (see `Fixture::build_node` in
  `gen.rs`). rustfmt skips the module (`#[cfg_attr(rustfmt, rustfmt::skip)]`),
  so `cargo fmt` works before a build.

The build scripts share `gen.rs` (and the client ones `gen_client.rs`) and read
the committed descriptor sets (buffa-build too), so unlike the other fixtures it
needs no `protoc`. That is why it's a member of the root workspace rather than
excluded: CI's `clippy` (`cargo clippy --all-targets`) and `test`
(`cargo test --lib --tests`) jobs compile it with everything else. The node
crates are rlibs, and their empty test binaries link on Linux and macOS:
napi-derive leaves out its module registration under `cfg(test)`, so nothing
references the N-API symbols a Node process provides. None of the crates is
published (`publish = false`, so release-plz skips them). To check it alone:

```sh
cargo clippy --all-targets -p node-e2e-edge-cases -p node-e2e-example -- -D warnings
```

The node build scripts rerun when olai-codegen's `src/` or the descriptor set
changes. Deleting a `node/gen/` by hand doesn't trigger one: touch its
`build.rs` (or `cargo clean -p node-e2e-…`) to regenerate it.
