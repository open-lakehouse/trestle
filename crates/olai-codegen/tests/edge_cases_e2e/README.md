# Edge-case client fixture

Opt-in check that the Rust client `olai-codegen` generates for
`proto/example_edge_cases.proto` compiles against real buffa models, and that
its list pagination works with the plain proto3 paging fields that file
declares (`int32 max_results`, `string page_token`, `string next_page_token`;
zero and the empty string mean unset). The `optional` shape is covered by
`buffa_e2e` (compile) and `rest_client_e2e` (against a server).

Like the other fixtures, it's excluded from the workspace. It needs `protoc` on
`PATH` (buffa-build invokes it):

```sh
cargo test --manifest-path crates/olai-codegen/tests/edge_cases_e2e/Cargo.toml
```

`build.rs` generates the buffa models from the `.proto` and the client from the
committed `proto/example_edge_cases.bin` into `OUT_DIR`, and `src/lib.rs`
`include!`s them. The crate compiling is the first assertion; the tests in
`src/tests.rs` stream `ListKinds` and `ListTypes` from a local axum server.
