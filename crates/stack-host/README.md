# olai-stack-host

The environment host of [trestle](https://github.com/open-lakehouse/trestle): the one
object a front end holds to run, bind and deploy environments. The `trestle` CLI uses it,
and a desktop app or the host server embeds it.

It is built from three crates:

- [`olai-stack-topology`](https://crates.io/crates/olai-stack-topology) plans and renders an
  environment, and owns the distribution manifest and deploy config.
- [`olai-stack-runtime`](https://crates.io/crates/olai-stack-runtime) runs it on Docker
  Compose and binds Neon branches.
- [`olai-stack-state`](https://crates.io/crates/olai-stack-state) keeps workspaces,
  environments, revisions and instances.

The crate has no UI, Tauri or product dependency. Its parts move in one at a time, as
[`docs/environment-host.md`](https://github.com/open-lakehouse/trestle/blob/main/docs/environment-host.md)
lays out: the deploy engine behind `trestle deploy` first, then the doctor, the site
bindings, the instance runner, models and the service directory.
