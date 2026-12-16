//! The buffa models of `proto/example.bin` (from the descriptor set too, so no `protoc`), their
//! models `mod.rs` with the PyO3 wrappers, and the client, into `OUT_DIR`. `src/lib.rs`
//! mounts them.

include!("../../gen.rs");
include!("../../gen_client.rs");

fn main() {
    EXAMPLE.build_client();
}
