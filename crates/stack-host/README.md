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
lays out: the deploy engine behind `trestle deploy` first, then the doctor and the
Databricks binding, then the Neon binding, then the instance runner, then the Models
choice, then the service directory and proxy, and next the host server.

## One API

A front end builds one `Host` with `Host::builder(store, engine)` and fills in its seams on
the `HostBuilder`: its secret sink (`secrets`, which the Neon binding's credentials share),
its Neon CLI and `ProjectDefaults` (`neon`), its releases (`releases`), and its own rules: a
`StartCheck` that refuses a revision it won't run and a `ServiceUiFilter` choosing which
services get a UI of their own. Every operation returns `olai_stack_host::Result`, whose
`Error` has kinds a UI switches on (`Error::kind`, or the `kind` tag in TypeScript). An
operation that runs a tool or reaches the network is `async`; one that only touches the store
is not. With the `specta` feature, every type an operation takes or returns derives
`specta::Type`; `specta::types()` registers them, and `bindings/host.ts` is their TypeScript,
checked in. `docs/environment-host.md`'s "Host API" lists the operations by area.

```rust
let host = Host::builder(store, Arc::new(DockerCli::new()))
    .secrets(Arc::new(keychain.clone()), providers)
    .neon(Arc::new(NeonCli::new()?), ProjectDefaults::default())
    .start_check(Arc::new(|revision| my_rules(revision)))
    .service_uis(Arc::new(|key| WINDOWED.contains(&key)))
    .build();
```

## The deploy engine

`deploy` deploys a release to a branch of a Neon project, from a deploy repository
(`trestle init` writes one): a `deploy.toml` pinning the release, and a `neon.ts`. It
fetches the release and checks every asset against its `SHA256SUMS` and its
`manifest.json`, creates the branch and its databases, runs the release's own steps (its
migrations and grants, programs from its CLI tarball), applies `neon.ts`, configures Neon
Auth, checks the functions' secrets and their health. A second run changes nothing. The
engine never names a product: what a release needs beyond functions reaches it as data in
the manifest. A front end holding a `Host` deploys with `Host::deploy` and checks a branch's
secrets with `Host::check_secrets`, through the host's Neon CLI; `trestle deploy` runs in CI
with no state store, so it calls the engine directly.

## Releases

`release` is the one release client. The deploy engine fetches a release into a deploy
repository through `release::fetch_manifest`, and an environment editor plans an
environment on Neon from its release's manifest through `release::Releases`, which fetches
each release once (checked against its `SHA256SUMS` and the pinned version) and remembers a
failed fetch for 30 seconds. Which release a new environment on Neon is pinned to, and which
repository and Neon Auth web origin a pin without them names, is the front end's
(`release::ReleaseDefaults`, given with `HostBuilder::releases`): a desktop app pins the
release it ships with; the CLI pins nothing and reads `TRESTLE_RELEASE_REPOSITORY` and
`TRESTLE_RELEASE_WEB_ORIGIN`.

## The editor's state and planner

`state` is the state store as an environment editor sees it, behind `Host`: workspaces
(`workspace_snapshot`), drafts (`create_environment`, `set_selection` with its
draft-version check, `modify_draft`), releases (`set_release` fetches one,
`set_release_manifest` takes a file's), commits (`commit`, refused when the draft would
commit as the head, a rename alone included), revisions, imports and exports, and
`state_changes`, the change feed that picks up the CLI's writes. Its DTOs are the editor's
JSON (`specta` types with that feature); `tests/fixtures/editor-contract.json` records their
shapes.

`vars` is the var sets (workspace, environment, draft, this machine's, an instance's
overrides) as `trestle var` and an editor set them: `Host::set_vars` writes several in one
transaction, a secret's value goes to the host's secret sink (`HostBuilder::secrets`) under a
key built from ids, and the same rules hold for every front end: a keyring is refused, a key
something else refers to is refused, and a dropped secret is forgotten unless a revision or an
instance still refers to it. `Host::effective_view` is an instance's effective environment
with each layer named, secrets masked.

`planner` is the editor's planner, natively: olai-stack-topology's `projection::editor`,
which the browser's wasm planner runs too (a parity test holds the two to the same output),
with an environment on Neon planned from its release.

## The doctor

`toolchain::doctor` reports which `docker`, Compose plugin and daemon (Docker Desktop,
OrbStack, Colima, Rancher Desktop, Podman or a plain engine) the host would use, plus the
Neon CLI, the Databricks CLI and whether it deploys bundles, and `kubectl`, `helm` and
`kind` for Kubernetes sites. Only Docker, Compose and a running daemon are required. An app
launched from the Finder inherits launchd's bare `PATH`, so `toolchain::login_shell_path` and
`merge_path` put the user's shell `PATH` first. Every probe runs through the
`toolchain::System` trait, so the report is tested against canned output. `trestle doctor`
prints the report, and `trestle doctor --json` prints it as JSON in the shape a desktop app reads.

## Kubernetes

A revision on the Kubernetes target (`[context] target = "kubernetes"`) runs on a kube
context, not Compose. `Host::start` binds the instance to the context `StartOptions::kube`
names (`kube::KubeBinding`, kept as its `kube` source, so later starts reuse it), or refuses
an unbound one (`Error::NeedsKubeContext`). A start is gated on the doctor's `kubectl` and
`helm` (and `kind`, for a `kind-*` context) and on the context being in the kubeconfig
(`Error::Toolchain`); a plan that reaches the host (`[context.kubernetes] host_access`) runs
only on kind. With the `kubernetes` feature, `kube::KubeEngine` runs bound instances behind the
runner's engine seam (`run::HostEngine` routes each instance to it or to Compose): `up`
server-side-applies the release's namespace and its launch Secret on `kubectl`'s stdin, then
`helm dependency build` and `helm upgrade --install --wait --wait-for-jobs`; `ps` and `health`
read the pods, `logs` runs `kubectl logs`, and `down` uninstalls the release (with its
namespace and claims, given `volumes`). `kube::FakeKubeCli` (with `testing`) scripts the tools
in tests. Not yet: `logs --follow` and engine events for kube instances (a front end sees them
change on reconcile).

## Databricks

`databricks` lists the Databricks CLI's profiles and mints U2M tokens with
`databricks auth token`. With the `token-endpoint` feature, `token_endpoint` serves those
tokens to an instance's containers as the Databricks SDK's metadata service, one random path
per instance and only for that profile's workspace. `ProfileSource` hands the URL to Compose
as a credential, never as a stored variable.

## The instance runner

`run` starts, stops and reports instances over olai-stack-runtime's `Instances`, on the
host's store and engine, so every front end on a machine sees the same instances.
`Host::start` mints the secrets a revision declares as minted and gives each key it seals
under a keyring (`run::secrets`). It binds the instance to a Neon branch when asked, or
refuses a revision on Neon that has none. With `token-endpoint` it also serves the
environment's Databricks profile. `down`, `stop_environment` and `stop_instance` take instances down
and drop an idle mesh network. `reconcile` matches the store to what runs after a
restart, and `changes()` streams every instance's container and health events. The host
also has `logs`, `health`, `instance_summaries` (one `compose ls`), `workspace_run`,
`effective_env` and `missing_secrets`. It names modules and functions by their service keys
(below). A `StartCheck` keeps products out: it refuses a revision a front end won't run
(`HostBuilder::start_check`).

## Models

`models` is where an environment's models come from: provider keys, a Databricks CLI
profile (two literal variables, its tokens from the token endpoint), or the Neon AI Gateway
of its branch (from the branch binding at start). The choice is those variables plus an
`upstream` knob on `mlflow`, else on `omnigent`, both in the draft (the variables in its var
set), so a revision carries them together. `Host::set_models` writes them in one store
transaction, and commits the draft there when the choice is all it changes from the head;
otherwise the head starts as it did until the draft is committed. `Host::check_models` says whether an
upstream can serve now: the keys something sets, the profile minting a token, or the branch
gateway's problem or models (`Host::models_neon_gateway`). `Host::connect_agent` says how an
agent on the laptop reaches a running instance's MLflow AI Gateway. `trestle env models`
shows and sets the choice.

## Services

`services` is the Rust side of `@open-lakehouse/host`'s service directory. A UI addresses a
service by its key, `ServiceKeys`: the API its module serves where several implementations
serve it (both Unity Catalog servers are `unity-catalog`), else its module id, and a function
on a Neon branch by its module's key, never its slug. `Host::service_roots` gives each
service's root on a running instance's gateway (under its own base path) from the host, from
a container on the instance's network, or from a remote site, which reaches none of them.
`Host::function_roots` gives the branch's functions, `Host::directory` binds both as a
`StaticDirectory` (a function the gateway fronts is reached there but shows as remote), and
`Host::service_uis` lists each UI on the instance's own host name (`<label>.localhost`) that
the front end's `ServiceUiFilter` keeps: the ones it opens in a window. A `CurrentDirectory` follows the
environment a front end shows, under services bound by hand, and sends each remote service's
bearer token (`ServiceTokens`). With the `proxy` feature, `services::Proxy` is the proxy behind
`ServiceBinding.fetch`: it resolves a key and a path to a URL under the service's root
(refusing a path that leaves it), adds the upstream's credential, streams the response, and
can serve a front end's own axum routers in-process. A UI sees only `ServiceInfo` (a key and a
placement). The `host_contract` test checks the keys and placements against the TypeScript
package's.

## Features

| Feature | Adds |
|---|---|
| `token-endpoint` | `token_endpoint` (an axum listener) and `Host::token_endpoints` |
| `proxy` | `services::Proxy`, the proxy behind `ServiceBinding.fetch` (axum for in-process routers) |
| `specta` | `specta::Type` on every type a `Host` operation takes or returns, and `specta::types()` (Rust 1.93+) |
| `keychain` | `neon::SecretSink` for olai-stack-runtime's `KeychainProvider` |
| `kubernetes` | `kube::KubeEngine`, running instances bound to a kube context, and `HostBuilder::kube_cli` |
| `testing` | `testing::FakeCli`, a fake Databricks CLI, and `testing::MemorySecrets` / `MemoryProvider`, a keychain in memory |

## Neon

The Neon binding (a `Host` built with `HostBuilder::neon`) binds an instance to a
branch of a Neon project, the way `trestle up --neon-branch` does: it checks the branch for
the plan's functions, creates its missing databases and buckets, and mints storage and AI
Gateway credentials whose secrets go to a `SecretSink` (the OS keychain with the `keychain`
feature). The binding is the instance's `neon` source, which `olai-stack-runtime` resolves at
start. Each environment may target its own branch and project (`NeonTarget`). Without one, the
project is the workspace's (`trestle ws set-neon`), else the one the front end's
`ProjectDefaults` name. It also lists and creates branches and projects, deletes or resets only
branches trestle created (`Host::neon_projects`, `neon_branches`, `create_neon_branch`,
`delete_neon_branch`, `reset_neon_branch`), and reports what a branch's AI Gateway can serve
(`neon::gateway`). A host built without one fails these with `Error::NoNeon`.
