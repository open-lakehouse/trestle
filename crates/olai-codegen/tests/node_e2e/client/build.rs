//! The buffa models (from the descriptor set too, so no `protoc`) and the client, into
//! `OUT_DIR`. `src/lib.rs` `include!`s both.

include!("../gen.rs");

fn main() {
    let models = out_dir().join("models");
    std::fs::create_dir_all(&models).unwrap();
    buffa_build::Config::new()
        .descriptor_set(descriptors())
        .files(&["example_edge_cases.proto"])
        .generate_json(true)
        .generate_views(false)
        .out_dir(&models)
        .include_file("_include.rs")
        .compile()
        .unwrap();
    // The bindings are the node crate's; they land in `OUT_DIR` here, unused.
    generate(&out_dir().join("node"));
}
