//! The buffa models of `proto/example_edge_cases.bin` (from the descriptor set too, so no
//! `protoc`) and the client, into `OUT_DIR`. `src/lib.rs` `include!`s both.

include!("../../gen.rs");
include!("../../gen_client.rs");

fn main() {
    EDGE_CASES.build_client();
}
