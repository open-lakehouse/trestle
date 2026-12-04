//! Records the target this crate is built for: the deploy engine runs a release's steps from
//! that target's CLI tarball (`manifest.json`'s `cli`, keyed by target triple).

fn main() {
    let target = std::env::var("TARGET").expect("cargo sets TARGET for build scripts");
    println!("cargo:rustc-env=OLAI_STACK_HOST_TARGET={target}");
    println!("cargo:rerun-if-changed=build.rs");
}
