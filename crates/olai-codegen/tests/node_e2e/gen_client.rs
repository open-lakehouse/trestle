// A client crate's build, `include!`d by its `build.rs` after `gen.rs`: the buffa models
// too, which only a client crate (with its buffa-build build-dependency) builds.

impl Fixture {
    /// The buffa models, into `OUT_DIR/models` (`_include.rs` mounts them).
    fn models(&self) {
        let models = out_dir().join("models");
        std::fs::create_dir_all(&models).unwrap();
        buffa_build::Config::new()
            .descriptor_set(self.descriptors())
            .files(self.files)
            .generate_json(true)
            .generate_views(false)
            .out_dir(&models)
            .include_file("_include.rs")
            .compile()
            .unwrap();
    }

    /// A client crate's build: the models and the client, into `OUT_DIR`. Its `src/lib.rs`
    /// `include!`s both.
    fn build_client(&self) {
        self.models();
        // The bindings are the node crate's; they land in `OUT_DIR` here, unused.
        self.generate(&out_dir().join("node"));
    }
}
