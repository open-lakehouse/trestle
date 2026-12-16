//! The PyO3 bindings of `proto/example.bin`, into `OUT_DIR` (`src/lib.rs` mounts them).

include!("../../gen.rs");

fn main() {
    EXAMPLE.build_python();
}
