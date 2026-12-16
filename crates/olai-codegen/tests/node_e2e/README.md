# NAPI bindings fixture

Opt-in check that the NAPI-RS (Node) bindings `olai-codegen` generates for
`proto/example_edge_cases.proto` compile, against the client generated for the
same file and real buffa models. Nothing runs under Node: the crates compiling
is the assertion. It covers, among others, a delete that returns a response
message (`DeleteKind`, a `Buffer` natively) next to an `Empty` one
(`DeleteType`, `()`).

Two crates, since the generated client and bindings each live at
`crate::codegen`:

- `client/`: the buffa models and the client on `olai_http::CloudClient` (what
  the bindings' `from_url` builds), generated into `OUT_DIR`.
- `node/`: the bindings over `node-e2e-client`, generated into `node/gen/`
  (gitignored) and mounted with `#[path]`, plus the `crate::error` module
  (`NapiErrorExt`, `convert_error`) a binding crate provides. Not from
  `OUT_DIR`: napi-derive rejects the root client's `#[napi(factory)]` impl in a
  module declared by `include!`d code (see `node/build.rs`).

Both build scripts share `gen.rs` and read the committed descriptor set
`proto/example_edge_cases.bin` (buffa-build too), so unlike the other fixtures
it needs no `protoc`. Like them, it's excluded from the workspace; CI runs it in
the `node-bindings` job:

```sh
cargo check --manifest-path crates/olai-codegen/tests/node_e2e/Cargo.toml --workspace
```

The main fixture (`proto/example.bin`) isn't covered yet. Its root NAPI client
has two compile errors that have nothing to do with delete: `list_by_tags` passes
`tags` as `Option<Vec<String>>` where the client takes `Vec<String>`, and
`fetch_tag_assignment` calls the client's `get_tag_assignment`, which the client
names `fetch_tag_assignment`.
