// A client crate's build, `include!`d by its `build.rs` after `gen.rs`: the buffa models
// too, which only a client crate (with its buffa-build build-dependency) builds.

impl Fixture {
    /// The buffa models, next to the models `mod.rs` that olai-codegen writes. That `mod.rs`
    /// includes `<package>.rs` per package, where buffa-build writes `<package>.mod.rs`, so
    /// each package gets a `<package>.rs` that includes the latter.
    fn models(&self) {
        let gen_dir = models_gen_dir();
        std::fs::create_dir_all(&gen_dir).unwrap();
        buffa_build::Config::new()
            .descriptor_set(self.descriptors())
            .files(self.files)
            .generate_json(true)
            .generate_views(false)
            .out_dir(&gen_dir)
            .compile()
            .unwrap();
        let packages: std::collections::BTreeSet<String> = self
            .descriptor_set()
            .file
            .iter()
            .filter(|file| self.files.contains(&file.name()))
            .map(|file| file.package().to_string())
            .collect();
        for package in packages {
            std::fs::write(
                gen_dir.join(format!("{package}.rs")),
                format!("include!(\"{package}.mod.rs\");\n"),
            )
            .unwrap();
        }
    }

    /// A client crate's build: the models and the client, into `OUT_DIR`. Its `src/lib.rs`
    /// mounts both.
    fn build_client(&self) {
        self.models();
        // The bindings are the python crate's; they land in `OUT_DIR` here, unused. After the
        // models: the models `mod.rs` replaces the one buffa-build may write.
        self.generate();
        mount("models_mod.rs", "_gen", &models_gen_dir().join("mod.rs"));
    }
}
