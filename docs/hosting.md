# Hosting: targets, sites and reachability

Status: design, with steps 1 (reachability), 2 (sites in the model), 3 (the
Neon renderer, for the functions), 4 (the Databricks site) and 5 (the Kubernetes
target, as a spike on kind) of the [order of work](#order-of-work) implemented. Nothing else in this document is implemented beyond what
[Today](#today) lists. It decides where Kubernetes, Databricks and rendered
infrastructure code fit in the planner before any of them is built, and the
check that keeps a plan from wiring a remote service to a local one.

An environment's parts can run in several places: on the laptop, on a Neon
branch, in a Databricks workspace, in a Kubernetes cluster (kind or real), or as
a cloud provider's managed service. The user picks an architecture, which means
modules and where each one runs. The planner rejects one that can't work and
renders what each place needs: compose files, a Neon deployment, a Databricks
asset bundle, Helm values, Terraform. It also renders the steps that apply them.

## Today

- **One deploy target per environment.** `PlanCtx::target` selects a
  [`DeployTarget`](../crates/stack-topology/src/target.rs) (`materialize`,
  `deploy_steps`): `Compose` (the default) or `Kubernetes`. `helm` exists only as
  the unknown id the tests reject.
- **Kubernetes.** `target = "kubernetes"` renders one umbrella Helm chart under
  `kubernetes/` (`render/kubernetes.rs`). Each module's Kubernetes `RenderSpec`
  is a values fragment whose top-level keys are the umbrella's dependency
  aliases. An alias in `catalog/charts.rs` is a pinned upstream chart (RustFS's
  official chart); any other is trestle's generic `workload` chart, rendered into
  `kubernetes/charts/workload/`, which runs each service as a Deployment (a
  StatefulSet when it keeps data) behind a Service of its compose name, each
  one-shot as a post-install hook Job, and waits on dependencies with init
  containers. Config files and the Envoy bootstrap are ConfigMaps built from
  `kubernetes/files/` with `.Files.Get`. Every credential (module env files,
  secret files) is in one Secret, `trestle-launch-env`, which is created before
  the chart is installed: the tree holds it in `kubernetes/launch.env`
  (git-ignored), and a runtime passes it in without writing the file
  (`into_launch_env`). The local core runs there (`postgres`, `rustfs`,
  `unity-catalog-rs`, `mlflow`, `envoy`); every other module is
  `UnsupportedOnTarget`. No secret server runs in the cluster, so
  `unity-catalog-rs` seals under a local key-encryption key (`UC_SERVER_KEK`, a
  minted secret), as it does as a function. The `kubernetes` scenario is its
  golden.
- **Remote parts are hosted resources.** `selection.hosted[id]` gives a module
  a `HostedKind` (Postgres, S3, AzureBlob, Function, App, Service) and a
  `HostedVendor` (Neon, NeonFunction, AwsRds, AzurePostgres, AwsS3,
  AzureStorage, DatabricksApp, DatabricksLakebase, DatabricksWorkspace, Vast,
  Generic). A hosted service is `Placement::External { origin, site }`. The URL
  of each one that serves an API (a function, an app, a workspace's service) is
  `stack.hosted_urls` to templates.
- **Sites.** A hosted resource is on a site (`SiteId`): its cloud (`neon`,
  `databricks`, `aws`, `azure`, or unnamed), and a name when an environment
  uses two of one cloud (`selection.hosted[id].site = "staging"`). The graph
  has one group per site (`GraphNodeDto::group_key`; an unnamed site keeps its
  cloud's group, and a named one is titled `Neon (staging)`). `Plan::sites()`
  lists them, and `Plan::site_requirements(site)` says what one must supply.
  Its cases are a Neon branch (`SiteRequirements::Neon`; `Plan::neon_requirements()`
  is that case across every Neon site) and a Databricks workspace
  (`SiteRequirements::Databricks`: its apps, Lakebase databases, the apps' secret
  keys and the variables its connections read).
- **Functions.** A module that declares `Provides::function`
  (`unity-catalog-rs`, `headwaters`) can be hosted as a Neon Function.
  `FunctionHosted` renders nothing locally, and its `requires()` and `needs()`
  are empty ([multi-env.md](multi-env.md#where-services-run-hybrid-environments)).
  `Plan::neon_requirements()` lists what the branch must supply. With a release
  pin (`[context.neon_release]`) and that luminescent-lakehouse release's
  `manifest.json` (`PlanCtx::release_manifest`, which the CLI reads from
  `neon-manifest.json` beside `env.toml` and an editor's host passes in the
  JSON context), the functions' env and secrets come from the manifest. A plan
  whose functions leave out one a released function `requires` (the manifest's
  per-function `requires`, luminescent-lakehouse#304) fails with
  `PlanError::NeonRelease`. A function on the same branch is reached at its
  `${<SLUG>_FUNCTION_URL}`, as the release writes it, so the deploy repository
  holds no branch's URL. A platform-feature provider listed and hosted as a
  function (`olai-pdp` as `authz`) stays a module: the functions that call it
  authenticate with the branch's Neon Auth, so it doesn't make the stack's gateway a
  policy engine or pull in gateway sign-in. Selecting it as the policy provider
  (`[selection.platform] policy = "olai-pdp"`) wires the functions to it; the
  gateway's sign-in is then [Neon Auth](#identity-on-neon). The
  rendered environment and its download bundle get a deploy repository under
  `neon/` (the bundle also carries `neon-manifest.json`):
  `deploy.toml` (the deploy config, schema 1: `deploy_config`), `neon.ts`,
  `package.json`, `.gitignore` and the deploy workflow, as `trestle init`
  writes them (`neon_deploy`, `render/neon_repo.rs`). The release manifest is
  read as a distribution manifest (`distribution`). One step deploys every function, with `git push` or
  `trestle deploy <branch>`. Without a manifest, a function whose deployment
  doesn't authenticate its callers (`Provides::function_callers` unset) is
  refused, since its URL is public; one that does (olai-pdp, with a token per
  caller) keeps a markdown deploy step that tells the user to run
  `neon functions deploy`. Rendering
  only writes these files and bundles them; fetching the release and running
  the deploy are `trestle deploy`'s (the deploy engine in `olai-stack-host`).
- **Addressing.** The resolver maps a caller's `Vantage` (`InProcess`, `Host`,
  `Container`, `Remote { site }`) and a callee's `Placement` to an address
  (`address/mod.rs`, `direct_target`). `Remote` is a caller on a site, outside
  the stack (a function or an app). It reaches only `External` origins: those on its own
  site, and those elsewhere at their public origin. Anything else is
  `AddressError::Unreachable`. No origin is site-private yet, so the site
  doesn't change what is reachable. An integration's endpoint is resolved from
  the integrating module's vantage (`address::protocol_url`): `Remote` on its
  site for a site-hosted module, `Container` otherwise.
- **Reachability.** `plan/reach.rs` checks every edge of a module hosted on a
  site (a function or an app), as [Reachability](#reachability) describes,
  plus an app's `app.yaml` variables and its database. `SiteHosted`
  (`plan/site_hosted.rs`) keeps its module's integrations and protocols, and
  exposes what it would require as `remote_requires()`. An edge out of reach
  is `PlanError::Unreachable`, with a hint naming the consumer's site.
- **A decision point.** `olai-pdp` (breakwater's `pdp` image) serves
  `olai-authorize`, as a container or as the function `authz`. With
  `unity-catalog-rs` and `olai-pdp` both functions, the Unity Catalog deployment
  gets `AUTHZ_URL=${AUTHZ_FUNCTION_URL}` and the `AUTHZ_TOKEN_UNITYCATALOG`
  secret from the integration (`IntegrationSpec::as_function_env`). The release
  configures Unity Catalog's authorizer and its olai-auth sign-in (Neon Auth's
  issuer and JWKS, its own audience); with [Neon Auth](#identity-on-neon) as the
  stack's identity, a local service's call carries a token it accepts, and the
  decision point decides on that caller.
- **Identity on Neon.** See [Identity on Neon](#identity-on-neon).
- **Rendering.** Compose, the Envoy bootstrap, `LAYOUT.md`, the `README.md`
  deploy steps, and `deploy/*.sh` for hosted Postgres and storage.
- **Databricks.** A module that declares `Provides::app` (an `AppSpec`: name,
  command, env, secrets from a scope, a Lakebase database, volumes, user API
  scopes, files to drop in) can be hosted as a Databricks App
  (`vendor = "databricks-app"`, `connection = { kind = "app" }`). Like a
  function it renders nothing locally, but it keeps its `relational_db`
  demand when its `AppSpec::database` is set, and the provider must be a
  Lakebase in its own workspace (the stack's Postgres is `Unreachable`;
  another site's database is `InvalidHosted`, since no app resource can grant
  it). The workspace's own services are hosted modules too: `lakebase`
  (Postgres), `databricks-unity-catalog` (serves `unity-catalog`; MLflow's
  registry is then `databricks-uc`) and `databricks-mlflow`. Its AI Gateway
  stays MLflow's and Omnigent's `upstream = "databricks"`, drawn in the
  workspace's group. With an app in the plan, the rendered environment gets an
  asset bundle under `databricks/` (`databricks_bundle`,
  `render/databricks_bundle.rs`): `databricks.yml` with one `apps` resource
  per app and its `postgres`, `secret` and `uc_securable` resources (and the
  volumes), each app's `app.yaml` under `apps/<name>/`, and a `.gitignore`.
  One README step validates, deploys and starts it with the Databricks CLI,
  as the profile `[context.databricks] profile` names. The first app is
  luminescent-lakehouse's factory server, which luminescent supplies as a
  module manifest (the `databricks` scenario carries a copy).

### The gap this design closed

Before step 1, a function had no vantage, and nothing checked that what a
function-hosted module called could be reached from where it ran. A policy
provider in compose that served `olai-authorize` would have handed a Unity
Catalog function `http://<service>:<port>`. Modules still work around the
remaining gaps by hand. For example, `unity-catalog-rs`'s function seals with a
local KEK because it can't reach the secret server's socket.

## Model: one orchestrator, any number of sites

The model keeps what exists and names two things that are now implicit:

- **The orchestrator** is the environment's `DeployTarget`, the one place that
  runs the modules' containers on a private network: `compose` today, and later
  `kubernetes`. An environment has exactly one. kind and a real cluster are the
  same target bound to different kube contexts, the way an instance binds a Neon
  branch at `up` time (`NeonBranchSource`). The plan doesn't change between
  them; the binding does.
- **Sites** are the places outside the orchestrator that host modules or
  resources. A site is a hosted vendor with an identity: one Neon branch, one
  Databricks workspace, one cloud account's managed services. An environment has
  zero or more. A module is placed either on the orchestrator (a `Container`
  service) or on a site (`selection.hosted[id]`, as today).

| Site | Hosts modules as | Hosts resources | Binds at `up` |
|---|---|---|---|
| Neon branch | Neon Functions (`Provides::function`) | Postgres, object storage, AI Gateway | `--neon-branch` (exists) |
| Databricks workspace | Databricks Apps (new `Provides::app`) | Lakebase Postgres, UC volumes, AI Gateway; managed Unity Catalog and MLflow as providers | a Databricks CLI profile |
| Cloud (AWS, Azure, GCP) | none | RDS, S3, Azure Postgres, Blob | the provider's credentials |
| Generic | none | any `External` origin | nothing |

The site owns its group in the graph (the cloud groups become site groups) and
its slice of the plan's requirements. `Plan::neon_requirements()` becomes one
case of `Plan::site_requirements(site)`.

A Databricks workspace is mostly a *provider* site. Its Unity Catalog, MLflow and
AI Gateway are modules whose placement is `External` (a `databricks-*`
implementation of the `unity-catalog` API, the MLflow tracking API), the way
`hosted-postgres` stands for a database it doesn't run. Apps are the only thing
the planner deploys there.

## Reachability

A caller placed on a site has a new vantage, `Vantage::Remote { site }`. It is
outside every orchestrator network and reaches what it calls over public
endpoints only.

| Caller \ callee | `Container` | `Host` | `External` on the same site | `External` elsewhere |
|---|---|---|---|---|
| `Container` (compose) | DNS name | `host.docker.internal` | origin | origin |
| `Container` (kubernetes) | Service DNS | **unreachable** (opt-in: `host_access`) | origin | origin |
| `Host`, `InProcess` | published port | loopback | origin | origin |
| `Remote { site }` | **unreachable** | **unreachable** | origin (site-private allowed) | origin |

The planner checks every edge whose consumer is site-placed:

- **Integrations.** A provider's endpoint is resolved from the consumer's vantage
  rather than built from the provider's placement alone. `integrations.rs`
  calls the resolver instead of formatting the URL.
- **APIs a module consumes.** These are its client env references to other
  modules' services (MLflow's registry → Unity Catalog).
- **Function and app env.** Every `${…}` in `function_env` that names another
  module's address.
- **Required modules.** `FunctionHosted` keeps an empty `requires()` for
  *rendering*, so nothing local starts for it. It exposes the inner module's
  edges to the check through a separate `remote_requires()`.

An unreachable edge is `PlanError::Unreachable { consumer, provider, edge,
hint }`. The hint names the fix: place the provider on the consumer's site, use a
site-hosted implementation, or keep the consumer on the orchestrator. Resource
demands stay as they are: a function's deployment owns its database, as now.

Two rules carry over from the networks design ([multi-env.md](multi-env.md#networks)):

- A site-placed module is public. It authenticates its callers itself (Neon
  Auth or olai-auth), and reachability never stands in for authorization.
- The orchestrator's gateway may front a site-placed module (it does for Neon
  Functions). It never makes an orchestrator-internal service reachable from a
  site. Exposing a local service to a site (a tunnel) is out of scope.

### Identity on Neon

An environment that runs partly on Neon signs users in with its branch's Neon
Auth (`neon-auth`, #509), the identity its functions check. Authelia's tokens
come from an issuer on the stack's own origin (`https://<env>.localhost`), which
no function can reach to verify them, so they mean nothing on Neon.

- **Selection.** `[selection.platform] identity = true` picks `neon-auth` when a
  module is hosted by a Neon vendor (`neon`, `neon-function`), and Authelia
  otherwise. `identity = "neon-auth"` or `"authelia"` pins it. An environment
  has one identity provider: listing another one is
  `PlanError::ConflictingRoleProviders`.
- **The module.** `neon-auth` runs nothing. It offers `oidc-jwt` and declares, as
  `oidc_*` extras, the issuer (`${NEON_AUTH_BASE_URL}`), the JWKS
  (`${NEON_AUTH_JWKS_URL}`), the authorization and token endpoints, the
  gateway's client id (`${NEON_AUTH_CLIENT_ID}`) and the variables holding its
  secret and cookie key. The gateway's wiring (`plan/gateway.rs`, `wire_jwt`) is
  generic OpenID Connect; nothing in it is Neon's.
- **The gateway.** It strips client-sent identity headers, runs the code flow for
  browsers (Envoy's `oauth2` filter: PKCE, HTTP Basic client auth, which Neon
  Auth requires, tokens in signed cookies, forwarded as `Authorization: Bearer`),
  lets callers that send a bearer through, and verifies every token
  (`jwt_authn`: signature, `iss`, audience, expiry). It forwards the token, and
  sets `Remote-User` from its `sub` (Neon Auth's tokens carry no e-mail). No
  token is a `401` (a browser is sent to sign in), a token for another audience
  a `403`. The client secret and cookie key reach Envoy from its environment, by
  name, never in a rendered file.
- **Audiences.** The gateway asks for, and accepts, the `oauthResource` of each
  function the environment runs (from the release manifest): one token carries
  all of them (`aud` is an array), so a service that forwards the caller's token
  calls any of the functions as that caller. Without a manifest there is no
  audience, and planning fails.
- **Local services.** Omnigent and Rivers take the user from `Remote-User`.
  MLflow's Unity Catalog registry forwards the caller's bearer to the function
  (`TRESTLE_UC_FORWARD_CALLER_TOKEN`). Policy stays with the functions:
  `olai-pdp` serves no `ext_authz`, so the gateway has no policy engine, and
  Unity Catalog asks the decision point about the caller olai-auth built from
  the forwarded token.
- **Setup.** The release deploy (`trestle deploy`) enables Neon Auth and its
  OAuth server (sign-in and consent pages on the web origin, the functions'
  resources), and adds the gateway's origin, which trestle renders into
  `deploy.toml`'s `[auth] trusted_domains`. The `neon-auth` deploy step
  (`deploy/neon-auth-client.sh`) registers the environment's confidential
  client (`trestle-<env>`, its redirect on the gateway, the audiences, no
  consent page), idempotently, and saves its id and secret, the branch's
  issuer and JWKS, and a cookie key to `secrets.env`. trestle renders it and
  never runs it. A child branch inherits the client and the trusted domain;
  binding it (`trestle up --neon-branch`) supplies its own issuer and JWKS, and
  fails when it has no Neon Auth.
- **Checked live** (2026-12-03, a throwaway project): the rendered gateway
  signed a browser in and forwarded a token whose `sub` it asserted, and
  olai-auth, configured as Unity Catalog's is, accepted that token (and refused
  it for another audience). `crates/stack-topology/tests/neon_auth_envoy.rs`
  (`--features emulator-it`) runs the rendered gateway against forged,
  expired and foreign tokens.

### The first case: a policy decision point

The PDP is the motivating example, so it's the first test:

- An `olai-pdp` module serves `olai-authorize` (olai-auth's PDP wire API). It
  runs as a container, or as a function (`Provides::function`, slug `authz`)
  with the policies as part of its configuration.
- `unity-catalog-rs` on the orchestrator with `olai-pdp` on the orchestrator
  plans as it does today: the endpoint is the container's DNS name.
- `unity-catalog-rs` as a function with `olai-pdp` in compose is `Unreachable`,
  with the hint to host `olai-pdp` on the same branch.
- Both as functions plan. The UC function's `policy.url` is
  `${AUTHZ_FUNCTION_URL}`, which comes from the integration, so the deployment
  no longer derives it from its hostname. The token stays a named
  `function_secret`.
- `opa` (ext_authz over gRPC, Envoy's protocol, and OPA's decision API) stays an
  orchestrator-only policy provider. `olai-pdp` serves OPA's decision API too (#484), on a
  trusted listener that takes no credential, so it offers it only in the stack
  (`ProtocolOffer::in_stack`): a hosted `olai-pdp` is incompatible with UC OSS.

## Rendering per place

Each orchestrator and each site has a renderer. Each renderer adds its own deploy
steps to `README.md` through the existing `deploy_steps` seam, so the rendered
instructions always match the files next to them.

| Place | Renders | Applied with |
|---|---|---|
| Compose (exists) | `compose.yaml`, `modules/*`, `.env`, Envoy | `trestle up` |
| Kubernetes (exists) | one umbrella chart per environment under `kubernetes/`: values per module for upstream charts or trestle's `workload` chart, config files and the Envoy bootstrap as ConfigMaps, credentials in one launch Secret | `trestle up` with a kube context; `helm upgrade --install` by hand |
| Neon branch | the functions' deploy repository (exists, for a pinned release): `deploy.toml`, `neon.ts`, `package.json`, the workflow, with env and secrets from the release's manifest (#364) | `trestle deploy <branch>`, or a push to the repository |
| Databricks workspace | an asset bundle (exists): `databricks.yml` with one `apps` resource per app-placed module, its `app.yaml`, and the Lakebase/volume resources it binds | `databricks bundle deploy` |
| Cloud | Terraform modules for the hosted resources, in place of `deploy/*.sh` | `terraform apply` |

The modules own their per-place specs, the way they own a per-target
`RenderSpec` today. A module with no spec for the place it's put on is
`UnsupportedOnTarget`, as now.

## Order of work

1. **Reachability and the PDP.** `Vantage::Remote`, resolver-based integration
   endpoints, `remote_requires()`, `PlanError::Unreachable`, and the `olai-pdp`
   module with both placements. Tests cover the three PDP cases above and keep the
   neon-hybrid scenario green. This is small, and every later step relies on it.
2. **Sites in the model.** Site identity on hosted resources,
   `Plan::site_requirements`, graph groups per site. Behavior doesn't change
   for existing environments. Done: see [Today](#today).
3. **Neon renderer** (#364). This makes Neon the first site whose deployment is
   fully rendered, and gives downstream deploy repos their input. Done for the
   functions: the deploy repository above. Deploying it through the action waits
   on luminescent-lakehouse#112.
4. **Databricks site.** `Provides::app`, the bundle renderer, and the
   Databricks-provided modules (Unity Catalog, MLflow, Lakebase). Its first
   consumer is a single app (a factory server) with a Lakebase database. Done:
   see [Today](#today). Deploying a bundle to a real workspace is still
   untested.
5. **Kubernetes target.** A spike on kind first: values rendering, the kube-context
   binding, and a stack-runtime engine over `helm` and `kubectl`. The
   reachability table above already covers it. The kube-context binding goes
   into the environment host ([environment-host.md](environment-host.md)), not
   into a front end. Done as a spike: the rendering (see [Today](#today)), the
   kube-context binding and the engine over `helm` and `kubectl` in
   `olai-stack-host` (`kube`, feature `kubernetes`), and `trestle up
   --kube-context`. Checked live on kind: the local core installs, every service
   is healthy, and Unity Catalog and MLflow answer through the gateway.
6. **Terraform** for cloud-hosted resources.

Who runs what this document renders (the environment host, `trestle deploy`,
and the server and MCP over them), and which repository each part lives in, is
[environment-host.md](environment-host.md).

## Open questions

- **`Host` from Kubernetes** (decided). A `Host` (or `InProcess`) service on
  `kubernetes` is `PlanError::HostUnreachable`, unless `[context.kubernetes]
  host_access = true` says the cluster maps the host in; it is then reached at
  `host.docker.internal`, as from compose. The plan stays the same for every
  cluster: binding a kube context checks the claim, and only a kind context
  allows it.
- **Site-private reach.** A Databricks App reaching its workspace's Lakebase
  without a public endpoint is allowed by the table. Does any site need that
  distinction modeled more finely than "same site"?
- **Chart ownership** (decided). Trestle renders the umbrella chart per
  environment and values for the charts upstreams publish, pinned in
  `catalog/charts.rs` like images, and never forks one. It owns one minimal
  chart, `workload`, rendered into each environment beside the umbrella (so
  nothing depends on a chart trestle publishes), for modules with no fitting
  upstream chart and for what an upstream chart's values can't express (RustFS's
  STS shim when it emulates AWS, its bucket init, and a Service by the compose name). Postgres, Envoy
  and Unity Catalog have no upstream chart. MLflow's community chart builds its
  own `mlflow server` arguments and probes `/health` without the static prefix
  the gateway serves MLflow under, so MLflow runs on `workload` too.
- **Identity at the PDP** for callers that send no bearer (UC OSS's OPA
  integration). This belongs to #484 and doesn't change the placement rules.
