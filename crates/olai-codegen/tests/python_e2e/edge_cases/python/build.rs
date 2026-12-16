//! The PyO3 bindings of `proto/example_edge_cases.bin`, into `OUT_DIR` (`src/lib.rs` mounts them).

include!("../../gen.rs");

fn main() {
    EDGE_CASES.build_python();
}
