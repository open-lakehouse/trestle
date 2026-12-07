# The environment host, `trestle deploy`, and the repository boundary

Status: design, decided 2026-12-03. Steps 1 to 3 are implemented: the
contracts, `trestle deploy` (`olai-stack-host`'s `deploy` module and `trestle
init` / `deploy` / `secrets check`), and the host core (the slices below).
Step 4 (the server and MCP) is not.

Trestle is the standalone platform: anyone can plan, run and deploy their own
stack with it. Luminescent Lakehouse is one product built on it. This note
moves the generic parts of luminescent-lakehouse's hosting into trestle:
- the environment host its desktop app carries
- the deploy engine behind its `luminescent` CLI
- the schemas of the files the two repositories exchange

It also adds a server, with HTTP and MCP front ends, over that host. The
desktop embeds it in-process, and agents reach it through MCP.

## Why

Trestle plans and renders an environment, and `olai-stack-runtime` runs it.
The code that *hosts* environments, though, lives in luminescent-lakehouse:

- **The desktop's `shell-core`** (about 11k of its 14k lines). It has the
  instance runner over `olai-stack-runtime`'s `Instances`, which reconciles,
  streams changes, binds Neon branches and serves token endpoints. It also has
  Neon and Databricks site bindings, the Databricks token endpoint, the
  toolchain doctor, the AI Gateway and Models choice, variables and secrets,
  and the service directory and proxy behind `@open-lakehouse/host`'s
  `ServiceBinding`. Of all this, only the agents, the work graph, the factory
  and query are product code.
- **The `luminescent` CLI** (`crates/migrate`, about 5k lines). It has the
  release fetch and checksums, `luminescent.toml`, branch policy,
  `neon deploy`, Neon Auth setup, the secrets check and deploy ordering. Of
  this, only the per-service migrators and `admin` are product code.

So `trestle up` and the desktop are two hosts, and the desktop's is the richer
one. Trestle mirrors luminescent's `luminescent.toml` and `manifest.json`
schemas, and copies `luminescent init`'s templates at a pinned commit, and
those copies drift (luminescent-lakehouse#301, #302). Neither the CLI, a
factory agent, nor someone running a non-luminescent stack can use the host
code.

## The boundary

A thing belongs in trestle if a stack with no luminescent component in it would
need it.

| Trestle | Luminescent Lakehouse |
|---|---|
| Planner, renderers, sites, reachability (as today) | The Tauri app: shell, windows, product UIs |
| **Environment host core**: instances, reconcile, change streams, site bindings (Neon branch, Databricks profile, kube context), credential and token endpoints, toolchain doctor, Models choice, variables and secrets, the service directory and proxy | Product host modules: agents, work-graph agents, factory, query (the query engine; DuckDB stays here) |
| **Deploy engine**: `trestle init` / `deploy` / `secrets check` for a deploy repository; release fetch and verification; branch policy; Neon apply and Neon Auth; asset-bundle deploy | The Neon Function wrappers (`crates/*-neon`), the migrators (`luminescent-migrate`), `authz-admin` |
| **Schemas**: the distribution manifest, the deploy config, module manifests (`module.yaml`, as today) | The release pipeline that *publishes* a distribution manifest, and its own deploy config |
| **Server**: the host API over HTTP and MCP, embeddable as a router | The desktop's commands, which call the embedded host |
| The reusable deploy action | Its own deployments, through that action |
| Homebrew formula and release tarballs for `trestle` | The desktop app's release and cask |

Two rules keep the line in place:

- **Trestle never names a product.** No luminescent function, schema, role or
  binary appears in trestle code. Product steps reach the deploy engine as data:
  the distribution manifest declares them (below). This is the existing
  no-platform-coupling rule (#501), applied to hosting.
- **Fixtures cross the boundary only as released artifacts.** A trestle test
  that needs luminescent's manifest or the factory server's `module.yaml` fetches
  a tagged release's copy, or keeps a copy with its source tag noted. It never
  copies from a branch.

## Crates

- **`olai-stack-host`** (new): the environment host core, a library with no
  Tauri, UI or product dependency, built from `olai-stack-runtime`,
  `olai-stack-state` and `olai-stack-topology`.
  - `Host`: the one object a front end holds. It owns the store, the
    engine, the secret providers and the site bindings.
  - Instances: start, stop, reconcile, logs, and `changes()` (a stream of
    instance and health changes).
  - Sites: Neon (from `olai-stack-runtime`'s `neon`), Databricks (CLI
    profiles, the token and metadata-service endpoint, Lakebase credential
    renewal, #503), and Kubernetes (the kube-context binding, #486 step 5).
  - The doctor: each site's tools, found the way an app launched from the
    Finder must find them.
  - Models: the upstream choice and the gateways behind it.
  - Services: the directory and proxy that implement `@open-lakehouse/host`.
  - Deploy (below).
- **The deploy engine**, as a `deploy` module of `olai-stack-host`, or its own
  crate if it grows. It uses the distribution manifest and deploy config types
  and readers, which live in `olai-stack-topology` (below), and holds the
  release fetch, cache and verification. It also
  runs the deploy itself: create the branch, run the manifest's steps in
  order, apply, configure Neon Auth, check the secrets, check health.
- **Server**, a feature of `olai-stack-host`. It is an axum `Router` for the
  host API, plus an MCP adapter over the same operations. Their shape is
  proto-driven, per the repository's codegen
  ([architecture.md](architecture.md)), so the desktop, the CLI and the MCP
  tools share one contract.
- **The CLI** gains `trestle init` (for a deploy repo), `deploy`, `secrets
  check`, `doctor`, `serve` (HTTP on a Unix socket or loopback) and `mcp`
  (stdio). `up`/`down`/`ps` move onto `Host`, so the CLI and the desktop run
  the same code.

## Host API

Front ends (the CLI, the desktop, later the host server and its MCP tools) call the
operations below on one `Host`. This list is the contract step 4's server will expose; the
server isn't built yet.

**Building one.** `Host::builder(store, engine)` takes the state store and the engine. The
`HostBuilder` takes the seams a front end fills in, and nothing else configures a host:

| Seam | What the front end gives |
|---|---|
| `secrets(sink, providers)` | The one secret sink (the keychain): minted secrets, keyrings, secret variables and the Neon binding's credentials |
| `neon(control, ProjectDefaults)` | The Neon CLI, and the project a workspace without one uses |
| `releases(Releases)` | Where releases come from, with its `ReleaseDefaults` |
| `start_check(StartCheck)` | The product's refusal of a revision it won't run (`Error::Invalid`) |
| `service_uis(ServiceUiFilter)` | Which services get a UI of their own (a window) |
| `home`, `system`, `models_api`, `start_timeout`, `without_port_probe`, `token_endpoints`, `kube_cli` | Where instances render, and the machine, gateway listing, wait and port probe, token endpoints and kube tools (fakes in tests) |

There is no `ModuleKeys` seam: the host names modules and functions by their service keys
(`ServiceKeys`) itself.

**Errors.** Every operation returns `olai_stack_host::Result`. `Error` is tagged by `kind`,
so a UI switches on it: `notFound`, `duplicate`, `invalid`, `noChanges`, `conflict`,
`noRevision`, `needsBranch`, `needsKubeContext`, `missingSecrets`, `portsBusy`,
`unavailable` and `notSignedIn` (with the `tool`: `docker`, `neon`, `databricks`),
`noNeon`, `noProject`, `compose`, `toolchain`, `kubernetes`, `neon`, `databricks`,
`secret`, `release`, `deploy`, `store` and `other`. The kinds say what the user can do
(sign in, install a tool, reload a draft), not which module failed.

**Async when it can block.** An operation that runs a tool (Docker, the Neon or Databricks
CLI) or reaches the network (a release fetch) is `async`, and does its blocking work off
the runtime's worker threads. One that only reads or writes the store is sync. Reads are
nouns, writes are verb and noun, and ids are strings.

**Types.** With the `specta` feature, every type below derives `specta::Type`.
`specta::types()` registers them, and `crates/stack-host/bindings/host.ts` is their
TypeScript, checked in and kept fresh by CI. A front end that generates bindings from its
own commands (tauri-specta) gets the same types through them.

| Area | Operations |
|---|---|
| Machine | `async doctor`, `async databricks_profiles` |
| State | `workspaces`, `create_workspace`, `workspace_snapshot`, `async create_environment`, `rename_environment`, `delete_environment`, `async set_selection` (with the draft version it read), `draft_release`, `async set_release`, `set_release_manifest`, `revisions`, `revision`, `async commit`, `async import`, `export_workspace`, `export_revision`, `state_changes` (a stream) |
| Planner | `catalog`, `async plan`, `async bundle` |
| Vars | `vars`, `set_vars`, `unset_vars`, `store_keyring`, `forget_secrets`, `is_shared`, `async effective_view` |
| Run | `async start` (`StartOptions`: revision, one at a time, a Neon target, a kube context), `async stop_environment`, `async stop_instance`, `async down` (`DownOptions`), `async reconcile`, `async changes` (a stream), `async logs` (a stream), `async health`, `async workspace_run`, `async instance_summaries`, `instance`, `workspace_of`, `async is_running`, `missing_secrets`, `neon_needs`, `environment_branch`, `async effective_env`, `async recreate_secret_server`, `async unbind`, `async prune_endpoints` (`token-endpoint`) |
| Neon | `async neon_projects`, `neon_project`, `async neon_branches`, `async create_neon_branch`, `async delete_neon_branch`, `async reset_neon_branch`, `async release_neon_branch` |
| Models | `models`, `set_models`, `async check_models`, `async models_neon_gateway`, `neon_seeded_models`, `connect_agent` |
| Services | `service_roots`, `async function_roots`, `async directory`, `service_uis` |
| Deploy | `async deploy`, `async check_secrets` (`DeployRequest`: a deploy repository and a branch) |

`create_environment_from` and `modify_draft` take a `Draft` and a closure. They are the
CLI's (`env create --from`, `env add-module` and kin), not part of the contract a server
serves. `trestle deploy` and `secrets check` run in CI with no state store, so they call the
deploy engine directly; a front end that holds a `Host` calls `deploy` and `check_secrets`.

## The distribution manifest

Luminescent's `manifest.json` (schema 1) is trestle's distribution manifest,
`olai.distribution`: `DistributionManifest` in `olai-stack-topology`'s
`distribution` module. The existing fields stay: functions, env, secrets,
databases, OAuth resources, assets and sums, and the build commit. A reader
ignores fields it doesn't know, and refuses any schema but 1. Two fields are
added within schema 1:

- `requires`: the slugs a function needs (luminescent-lakehouse#304).
- `steps`: product steps the deploy engine runs, as commands from the release's
  own CLI tarball, for example `luminescent-migrate authz` before the other
  services' migrations. Each step has a `phase` (`migrate` or `post-apply`),
  the `function` it belongs to (it runs only when that function is deployed),
  its `argv`, and its `env`: what the engine sets each variable to
  (`direct-url`, the branch's direct connection string). Steps run in manifest
  order within a phase. A new phase or env source is something a reader could
  misread, so adding one bumps the schema. This is how the authz grants and
  migrations reach a deploy without trestle knowing them.

Two more were added within schema 1 for the deploy engine (step 2):

- `functions.<slug>.callers`: how the function authenticates its callers,
  `neon-auth` (tokens the branch's Neon Auth issues for its `oauthResource`)
  or `token` (a token per caller, held in its `secrets`). A Neon Function's
  URL is reachable from the internet, so `trestle deploy` refuses a function
  that doesn't say. There is no `public` value: adding one would be a schema
  change.

- `auth`: what the release's web pages and CLI need from a branch's Neon
  Auth. `pages` gives the sign-in and consent pages as paths under the
  deployment's web origin, where `{auth}` is the branch's auth URL without
  its scheme. `cli_client` is the public OAuth client its CLI signs in with,
  which `deploy.toml`'s `[auth] cli_client` replaces.

Both change what a deploy does, so by the rule above they could have bumped
the schema. They didn't, because no schema-1 reader deployed functions or set
up sign-in from the manifest before them. A reader that ignores them misleads
nobody, and readers pinned to an older trestle keep parsing newer releases.

Three more came out of validating the rendered deploy repository (#364):

- `functions.<slug>.optionalSecrets`: the secrets among its `secrets` that it
  runs without, each with what needs it (`{"NEON_API_KEY": "credential
  vending"}`). `trestle secrets check` and the deploy note a missing one and
  don't fail, and a rendered environment's README names it. The release owns
  this because only the release knows its feature switches (unitycatalog's
  vending is a key of its own config YAML), so a renderer couldn't derive it,
  and a deploy repository written by `trestle init` would otherwise have to
  copy it. `deploy.toml`'s `[function.<slug>] optional_secrets` stays, for a
  deployer that does without a secret the release requires.
- `steps[].schemas`: the database schemas a step migrates. Its function owns
  them, and no other function's step may list one.
- `functions.<slug>.schemas`: the schemas a function reads, its own included.

A reader that ignores `optionalSecrets` treats those secrets as required, which
is stricter but not wrong. One that ignores `schemas` skips a check, not a
deploy step. So all three stay within schema 1.

A step runs only when its own function is deployed. A function that needs what
another function's step does `requires` that function, so the step runs as the
other function's own, and its migrations have one owner. The `authz` schema is
the case in point: workgraph reads its API keys and groups, so workgraph
requires `authz`. That schema is the deployment's machine identity and
authorization data, owned by the policy provider (the PDP, which migrates it)
and written only by the admin CLI.

Being a documented rule wasn't enough: luminescent-lakehouse v0.0.8's
workgraph reads `authz` without requiring it. So when a release lists the
`schemas`, parsing the manifest checks the rule. A function reading a schema
that another function's step migrates must require that function, directly or
through another. Otherwise trestle refuses the manifest and names the
`requires` to add. `deploy.toml`'s `functions` list already pulls in every
function a listed one requires, so a manifest that passes can't give a deploy
set that skips a migration, and the engine needs no check of its own. A
release that lists no schemas isn't checked and relies on the rule alone.

The deploy config is trestle's `deploy.toml` (`DeployConfig`, in the
`deploy_config` module), with `luminescent.toml` schema 1's keys except
`[[branches]] authz_reset`. That key and its legacy reset are gone: the switch
recreates luminescent's databases, so there is no deprecation window and no
`luminescent.toml` fallback. The config stays strict. Trestle's Neon renderer
writes `deploy.toml` from these types.

The types live in `olai-stack-topology`, not a new `olai-stack-host`. The
planner's `PlanCtx::release_manifest` needs the manifest type, and the host
depends on the topology crate, so the types can't live in the host. And for
now the host crate would hold nothing else. The deploy engine (step 2) uses
them from there.

The manifest stays JSON, and the config stays TOML. Their JSON Schemas are
generated from the types and checked in as
`crates/stack-topology/schema/distribution.v1.schema.json` and
`deploy-config.v1.schema.json` (`BLESS=1 cargo test -p olai-stack-topology
--test contract_schemas` regenerates them). Luminescent's release pipeline
validates against them.

## The server and MCP

- **The desktop embeds the host in-process.** The Tauri host builds one
  `Host` and calls it directly from its commands. Where a webview or an agent
  needs HTTP (the service proxy, MCP), it mounts the same `Router` on a
  loopback port or a Unix socket the app owns, as it already does for
  `HostEndpoint`. No separate service runs on the laptop.
- **MCP is for agents.** Factory and coding agents can list environments,
  plan and render, start and stop instances, bind sites, deploy and run the
  doctor. Mutating tools need an approval hook (the desktop asks the user,
  and a headless caller passes a policy). Each tool is a thin call into
  `Host`.
- **Local first.** The first release serves only on a socket or loopback with a
  per-session token. A headless, remotely reachable `trestle serve`, with
  olai-auth for authentication, comes later.

## Cost, and how to keep it low

Moving code into trestle turns some one-PR desktop changes into a trestle PR plus
a pin bump. Three things keep that cheap:

- **Contracts move first.** Schema ownership removes the mirrors and template
  copies at small cost, before any host code moves.
- **One module at a time.** Each step extracts one area into `olai-stack-host`,
  and the desktop switches to it in the same week. Nothing waits on a
  big-bang migration.
- **Git pins while it moves.** luminescent-lakehouse consumes trestle by git
  rev during the extraction, per [crates-proxy.md](crates-proxy.md), and goes
  back to crates.io versions once it settles.

## Order of work

1. **Contracts** (#511). Move the distribution manifest and deploy config types
   into trestle (with `requires` and `steps`). luminescent's CLI and release
   pipeline then use trestle's types, and trestle's Neon renderer drops its
   mirrors.
2. **`trestle deploy`.** Move the deploy engine and `init` into trestle, the
   reusable action to `open-lakehouse/trestle/deploy`, and luminescent's own
   CI onto it. After one release, `luminescent` keeps only `migrate-service`
   and `admin` as product binaries that the manifest's steps call, and
   `luminescent deploy` goes away. Trestle's rendered Neon deploy repo uses
   `trestle init`'s files, so the copied templates are gone.
3. **Host core, in slices.** Extract into `olai-stack-host` one slice at a
   time: the doctor, then Databricks profiles and the token endpoint, then the
   Neon binding, then the instance runner (reconcile and changes), then models
   and gateways, then the service directory and proxy. The desktop switches
   after each slice, and the CLI's `up`/`down`/`ps` follow the runner. The
   Kubernetes binding (#486 step 5) goes straight into the host.
   The first slice is in: `olai-stack-host`'s `toolchain` (the doctor, which also checks
   `kubectl`, `helm`, `kind` and the Databricks CLI's bundles), `databricks` (CLI profiles
   and U2M tokens) and `token_endpoint` (the metadata service for containers).
   The Neon binding is in too: `neon` (per-environment targets, project resolution with
   the front end's defaults, branches and projects, binding and unbinding instances, and
   a branch's AI Gateway). `trestle up --neon-branch` and `down --rm` bind through it.
   The instance runner is in as well: `run` (start, stop, `down`, reconcile, `changes()`,
   logs, health, the effective environment, missing secrets, minted secrets and
   keyrings, and the Neon and Databricks bindings at start). Front ends refuse
   revisions through a `StartCheck`.
   `trestle up`, `down`, `ps`, `logs` and `health` run on it, so the CLI and a desktop
   app run one runner, mint the same secrets and make keyrings by the same rule.
   Models are in too: `models` (the upstream choice of keys, a Databricks profile or the
   branch's Neon AI Gateway, as two literal variables and the `upstream` knob of `mlflow`
   or `omnigent`; whether each upstream can serve; how an agent reaches a running
   instance's MLflow AI Gateway). `trestle env models` shows and sets it from the CLI, under
   the desktop's rule: the knob commits when it's the draft's only change.
   The service directory and proxy are in: `services` (each service's key, the API it
   serves else its module id, with a Neon function keyed by its module; each service's
   root on a running instance's gateway from the host, a container or a remote site, and
   on its branch; its UI on the instance's own host name; the directory a front end keeps
   for the environment it shows, with remote services' tokens; and, with the `proxy`
   feature, the proxy behind `ServiceBinding.fetch`). The runner names services by these
   keys too, so the `ModuleKeys` seam is gone. A test generates a fixture of the keys and
   placements that `@open-lakehouse/host`'s own test checks, so the two sides can't drift.
   `trestle services <ws>/<env>` lists an instance's services by key, where each runs, and
   its root and UI from the host or (`--from container`) a container, never a credential.
   The Kubernetes binding is in (#486 step 5): `kube` (a kube context and namespace per
   instance, recorded as its `kube` source, the doctor's `kubectl`/`helm`/`kind` gating the
   start) and, with the `kubernetes` feature, an engine over `helm` and `kubectl` behind the
   runner's engine seam. `trestle up --kube-context <context>` binds through it; kind and a
   real cluster differ only in the context.
   The editor's side is in (slice 6): `state` (the store as an environment editor sees it,
   behind `Host`: workspaces, drafts with their draft-version check, releases, commits that
   refuse a draft equal to its head, a rename alone included, revisions, imports and exports,
   and `state_changes`, the feed that picks up the CLI's writes), `vars` (the var sets and
   their secrets, one rule for every front end: a keyring is `trestle key`'s, a key in use
   elsewhere is refused, a dropped secret is forgotten unless a revision or an instance still
   refers to it; and `effective_view`, beside the runner's `effective_env`), `release` (one
   release client: the deploy engine's fetch and the editor's cached `Releases` share the
   sums and version checks; the release a new environment on Neon is pinned to and the
   repository a pin without one names are the front end's `ReleaseDefaults`, like
   `ProjectDefaults`), and `planner` (the editor's catalog, plan and bundle). The planner's
   JSON layer is `olai-stack-topology`'s `projection::editor`, not the host's: the browser's
   wasm planner can't depend on the host (tokio, reqwest, SQLite), and planning is pure, so
   both call it, and the host only adds the release lookup before it plans. A parity test runs
   the wasm build under node against what the native planner records. `trestle var`, `secret
   rotate`, `key` and `env create` / `add-module` / `set-release` / `commit` / `rm` run on the
   same `Host` calls. Trestle no longer names a default release repository or Neon Auth
   web origin: both are the front end's `ReleaseDefaults` (`TRESTLE_RELEASE_REPOSITORY` and
   `TRESTLE_RELEASE_WEB_ORIGIN` for the CLI), and a pin with Neon Functions to deploy and
   no web origin doesn't plan (#566).
   With the six slices in, `Host` became one API ([Host API](#host-api)): one builder with
   the front end's seams, one error type with kinds, async wherever an operation can block,
   the Neon branch operations and the deploy engine on `Host` itself, and specta types for
   every type an operation exchanges. The desktop calls it directly from its commands.
4. **Server and MCP.** The proto contract, the router, the MCP adapter,
   `trestle serve` / `trestle mcp`, and the desktop's in-process mount. The
   factory's agents get the MCP tools.

## In-flight work

| Item | Effect |
|---|---|
| luminescent-lakehouse#304 (`requires`) | Still wanted: the field lands in the trestle-owned schema in step 1 |
| luminescent-lakehouse#301 (workflow template) | Still fix it (users have the template now); the fix carries into `trestle init` |
| luminescent-lakehouse#302 (`init` keeps the config) | Superseded by `trestle init` in step 2 |
| luminescent-lakehouse#298 (Homebrew, binstall for `luminescent`) | Superseded: trestle's formula ships `trestle deploy` |
| luminescent-lakehouse#113 (template repo) | Becomes `trestle init` output for the luminescent distribution |
| luminescent-lakehouse#303, #364 (rendered repo e2e) | Unchanged; run with whichever deploy CLI exists then |
| #497, #498, #499 | Unchanged; #499's manifest-per-revision is step 1's storage |
| #486 step 5 (Kubernetes) | Done as a spike: the renderer in `olai-stack-topology`, the binding and engine in the host |
| luminescent-lakehouse#289's desktop placement item | Becomes "the desktop on `olai-stack-host`" (step 3) |

## Open questions

- **The deploy engine's own crate:** a separate `olai-stack-deploy` once it
  passes about 3k lines or gains non-host consumers (the action)? (Proposed:
  start as a module.)
- **Approval for MCP mutations:** one hook on `Host` that every front end
  implements, or per-tool policy? (Proposed: one hook.)
