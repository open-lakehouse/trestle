//! The NAPI bindings of `proto/example.bin`, into the crate's `gen/` (see `Fixture::build_node`
//! for why not `OUT_DIR`).

include!("../../gen.rs");

fn main() {
    EXAMPLE.build_node();
}
