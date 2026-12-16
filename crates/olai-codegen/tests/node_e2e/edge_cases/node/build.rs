//! The NAPI bindings of `proto/example_edge_cases.bin`, into the crate's `gen/` (see
//! `Fixture::build_node` for why not `OUT_DIR`).

include!("../../gen.rs");

fn main() {
    EDGE_CASES.build_node();
}
