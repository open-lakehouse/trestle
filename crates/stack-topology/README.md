# olai-stack-topology

The environment **topology & addressing** framework for Lakehouse
reference-architecture environments.

Two sibling tools stand up the same kind of multi-service Lakehouse dev
environment — [`trestle`](https://github.com/open-lakehouse/trestle) renders a
standalone project at scaffold time; the
[`hydrofoil`](https://github.com/open-lakehouse/hydrofoil) desktop backend
resolves and regenerates one at runtime. Both must answer the same hard question:

> *What URL does service X use to reach service Y?*

The answer depends on where the caller sits relative to the callee — in the same
process, on the host, or in another container — and on whether traffic goes
through the gateway or direct. Computed ad hoc at each call site, those rules
duplicate and drift (and silently produce wrong addresses for in-container
callers). This crate makes the topology a single, tested model:

- **Role / implementation** — a service declares the *role* it fills
  (`data_catalog`, `object_store`, `gateway`, …) independent of *which*
  implementation fills it, so a catalog can be Unity Catalog today and an Iceberg
  REST Catalog tomorrow without a framework change. Implementation names live in catalog
  data. The hosted-provider types are the exception: `HostedVendor` names the managed
  services it knows.
- **API / implementation** — when several implementations serve the same API (two Unity
  Catalog servers), each is its own module and declares the API it serves
  (`Provides::api`). Consumers integrate with the API's server through
  `StackFacts::serves(api)` (`stack.apis[api]` in a template), never by module id. The
  implementations are alternatives: one per environment (`ConflictingApiProviders`), with
  the same service name, port and paths. *Where* one runs (in the stack, or as a function)
  is a choice on the module, not another module.
- **Placement / vantage** — where a service runs and where a caller sits.
- **Endpoint / route intent** — what a service offers (port, scheme) and its
  *intent*, declared once and vantage-free. A module declares only intent, never
  its own prefix and never *how* a base path is applied: `Api` (path-agnostic,
  freely rewritable), `UiPrefixable` (a UI that can serve under a base path the
  planner chooses, so self-referential links resolve), or `UiFixed` (can't take a
  base path → needs its own listener). The link-breaking case is unrepresentable.
- **Route plan** — the **coordinator** assigns the actual prefix, rewrite,
  listener, and chosen base path across *all* modules at once (so paths don't
  collide) into a `RoutePlan`. Prefixes are a planning decision, not a module
  decision.
- **Render handshake** — a module's render produces a `RenderOutput` (a compose
  fragment plus zero or more mountable `RenderFile`s); planner-decided values (the
  chosen base path, assigned ports, mount roots) reach the service uniformly via
  compose env-var substitution (`InjectedEnv`), which both command flags and
  mounted config-file contents can read. *How* a UI applies its base path —
  `--static-prefix`, an env var, a config file — is the template's business, not
  this model's.
- **`address(from, to, endpoint, plan, ctx)`** — the single pure function that
  turns all of the above into one concrete `Url`, routing **through the gateway**
  whenever the plan assigns the endpoint a route. `address_direct(…)` is the explicit escape hatch for the rare
  endpoint that must be reached directly.
- **Surface mode** — the in-process desktop variant is expressed in the model rather than
  forked.

The core (model + resolver) is pure: `serde`, `url`, `thiserror`, no I/O (the `plan.json`
export adds `serde_json` and `sha2`). Rendering is
also pure — it produces artifact strings and relative filenames in memory; the consumer
owns disk I/O — so it is always available and compiles to `wasm32`.

## Deploy targets

Planning is target-neutral: a `Plan` holds each module's typed `ModuleBinding` (knobs,
connections, readiness gates, provisioned objects), never rendered text. A `DeployTarget`
turns it into files:

```rust
let plan = baseline_catalog().plan(&selection, &PlanCtx::default())?; // target: compose
let files = plan.materialize()?;             // render on the plan's own target
let files = plan.materialize_with(&MyTarget)?; // or any `impl DeployTarget`
```

The environment picks its target with `PlanCtx::target` (`[context] target` in `env.toml`,
`trestle env new --target`); Docker Compose (`compose`) is the default, and Kubernetes
(`kubernetes`) renders one umbrella Helm chart under `kubernetes/` (`render::kubernetes`:
values per module for a pinned upstream chart or trestle's generic `workload` chart,
config files as ConfigMaps, every credential in one launch Secret). A module renders per target — `Module::render_for(&TargetId)`, or a
`DataModule`'s `renders: {compose: …}` map — and the planner rejects a module with no
rendering for the environment's target (`PlanError::UnsupportedOnTarget`) instead of
silently dropping it. The Envoy bootstrap (`render::envoy`) is shared by every target: Envoy
is the gateway implementation, not the deploy target.

## Hosted resources

An environment has **one provider per resource role**. A database or object store can run in
the stack, or the stack can use one a cloud already runs:

| Role | In the stack | Hosted |
| --- | --- | --- |
| `relational_db` | `postgres` | `hosted-postgres` (RDS, Azure Database for PostgreSQL, Neon, …) |
| `object_store` | `rustfs`, `minio-aistor`, `azurite` | `aws-s3` (or an S3-compatible endpoint), `neon-storage`, `vast`, `azure-storage` |

Select a hosted provider in place of the in-stack one. Selecting two providers for one role
is a `ConflictingRoleProviders` error. Nothing is rendered for a hosted provider, and the
gateway doesn't front it. Consumers connect straight to its origin. The databases, buckets or
containers they need are created by the provider's [deployment steps](#deployment-steps), which
depend on its `vendor`:

| Kind | `vendor` | Setup steps |
| --- | --- | --- |
| `postgres` | `generic` (default) | describes the server; a `psql` script creates the databases |
| `postgres` | `neon` | `neonctl` creates the project and databases, saves the connection |
| `postgres` | `aws-rds` | `aws rds` creates the instance, saves its host (and a generated password) |
| `postgres` | `azure-postgres` | `az postgres flexible-server` creates the server, saves its host |
| `s3` | `aws-s3` (default) | creates the buckets, and an IAM user with a key scoped to them |
| `s3` | `generic` | creates the buckets through an S3-compatible endpoint |
| `s3` | `vast` (the `vast` module's default) | creates the buckets on a VAST cluster's tenant VIP, with the stack's key unless the AWS CLI has its own |
| `azure_blob` | `azure-storage` (default) | creates the ADLS Gen2 account and containers, saves its connection string |

The managed Postgres vendors connect with `sslmode=require` (set `ssl_mode` on the connection
to override). A vendor also sets the node's `cloud` label when the selection sets none.
Unconfigured, a hosted
provider reads its ecosystem's usual env vars (`PGHOST`/`PGUSER`/`PGPASSWORD`,
`AWS_ACCESS_KEY_ID`/`AWS_SECRET_ACCESS_KEY`, `AZURE_STORAGE_ACCOUNT`/
`AZURE_STORAGE_CONNECTION_STRING`). `neon-storage` and `vast` read their own
(`NEON_S3_*`, and `VAST_S3_ENDPOINT`/`VAST_S3_ACCESS_KEY_ID`/`VAST_S3_SECRET_ACCESS_KEY`). VAST
has no free tier, so bring a cluster's endpoint and an S3 user's keys; its STS answers only over
HTTPS, so a `role_arn` needs an `https://` endpoint. To configure one, add it under
`[selection.hosted]`:

```toml
[selection]
modules = ["hosted-postgres", "aws-s3", "unity-catalog-oss"]

[selection.hosted.hosted-postgres]
vendor = "neon"         # decides the setup steps; the `cloud` label defaults from it

[selection.hosted.hosted-postgres.connection]
kind = "postgres"
host = "ep-cool-name-123456.us-east-2.aws.neon.tech"
username = "lakehouse"
password = "${PG_PASSWORD}"

[selection.hosted.aws-s3.connection]
kind = "s3"
region = "eu-west-1"   # endpoint defaults to https://s3.<region>.amazonaws.com
access_key_id = "${AWS_ACCESS_KEY_ID}"
secret_access_key = "${AWS_SECRET_ACCESS_KEY}"
```

Secrets are `${VAR}` references, so `env.toml` stays committable. `trestle env render` resolves
them from the environment or a git-ignored `secrets.env` beside `env.toml`, and any rendered
file a secret lands in is marked sensitive. A version-2 `env.toml` that marked `postgres`,
`rustfs` or `azurite` as `[selection.external.*]` is migrated to the matching hosted provider
when it's read.

## Deployment steps

Some things an operator does to bring an environment up aren't part of what the deploy target
runs: creating a hosted database, reviewing the sign-in accounts, starting the stack. A module
declares these as `Provides::deploy` (`DeployStepSpec`s: a phase, a title, Markdown
instructions, and optionally a bash script), and the deploy target adds its own
(`DeployTarget::deploy_steps`; Compose adds "supply the secrets" and "start the stack").
Templates render against a `DeployCtx`. It carries a hosted resource's coordinates and the
*names* of its secret variables, never their values, so steps are safe to commit and to show.

The render orders every step by phase (`provision`, `configure`, `start`, `verify`), then
dependencies first, and writes:

- `README.md` at the environment's root: the steps in order, each with the command that runs
  its script;
- `deploy/<module>-<step>.sh`: each script, run from anywhere and safe to re-run. It loads
  `secrets.env` and saves what it creates there (`save_secret`);
- a `deploy` array in `plan.json` and the editor's graph snapshots: the same steps, with each
  script as a path among `files`.

When hosted secrets are still unset, `trestle env render` fails, but it writes the README and
scripts anyway, since running them is how those secrets get created.

### A rendered folder used without trestle

A rendered environment is plain Docker Compose, so it can be shipped and run where trestle
isn't installed. Two `[context]` options make that work:

- `local_secrets = "inline"` writes the stack's own credentials (its fixed development keys)
  as ordinary files, so the folder can be committed and shipped whole. A file a hosted
  resource's secret is resolved into stays sensitive and git-ignored, as does `secrets.env`.
  On Docker Compose this works with hosted modules too. On Kubernetes, where hosted and local
  credentials share `kubernetes/launch.env`, the planner refuses it.
- `instructions = "standalone"` writes the guide for someone with Docker and no trestle CLI.
  Secret steps keep their `export` line and drop the `trestle up` / `trestle var set`
  alternatives. "Set the services' own credentials" says which files to edit instead of
  re-rendering. "Supply the hosted resources' secrets" asks for a render only when a rendered
  file holds one of them, and names that file. A plan made without secrets can't tell, so its
  guide keeps the render. A step with no trestle-free way to do it keeps its trestle command,
  for example a key held in trestle's keychain or a Neon Functions deploy. The default,
  `"trestle"`, is the guide as it was before the option existed.

## Client environment

Besides the stack itself, every render writes what a *client* (an app, notebook, or
engine) loads to reach it: `client/host.env` for callers on the host and
`client/container.env` for callers on the compose network. Each module contributes
entries through `Provides::client_env`, resolved against the settled routes from the
caller's vantage, so ports, gateway prefixes and base-path rewrites are always the ones
the stack serves:

| Module | Variables |
| --- | --- |
| `unity-catalog-oss`, `unity-catalog-rs` | `UNITY_CATALOG_URL` |
| `mlflow` | `MLFLOW_TRACKING_URI`, `MLFLOW_AI_GATEWAY_URL` |
| `headwaters` | `OPENLINEAGE_URL`, `OPENLINEAGE_ENDPOINT` |
| `jaeger` | `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT`, `OTEL_EXPORTER_OTLP_TRACES_PROTOCOL` |
| `rustfs` | `AWS_ENDPOINT_URL_S3`, `AWS_REGION` |
| `omnigent` | `OMNIGENT_URL` |
| `uc-mcp` | `UC_MCP_URL` |
| `puppygraph` | `PUPPYGRAPH_URL`, `PUPPYGRAPH_BOLT_ADDRESS`, `PUPPYGRAPH_GREMLIN_ADDRESS` (`host:port`) |
| `rivers` | `RIVERS_URL` |

The files hold **no credentials**. Clients authenticate through the gateway and read or
write object storage with the temporary credentials Unity Catalog vends. The root `.env`
is different: it only carries values the compose files substitute.

### Python client workspace

Set `Selection::client` (`[selection.client]` in `env.toml`, or `trestle env new --client`)
to also write a [uv](https://docs.astral.sh/uv/) project with [marimo](https://marimo.io)
notebooks into `client/`:

```bash
cd client && uv sync && uv run marimo edit notebooks
```

Notebooks read `host.env` at runtime through marimo's `dotenv` setting, so they are plain
Python with no templating. Modules contribute through `Provides::python`: PEP 508
dependencies, merged into `pyproject.toml`, and example notebooks, written only when
`examples` is set (`--client-examples`). Every workspace gets `00_connect.py`, which checks
each endpoint answers. `pyproject.toml` is regenerated on every render. Notebooks are
written once, so local edits survive.

| Module | Dependencies | Example notebook |
| --- | --- | --- |
| `mlflow` | `mlflow`, `scikit-learn` | `mlflow_quickstart.py`: train a model, track it in MLflow |
| `puppygraph` | `neo4j`, `gremlinpython` | `puppygraph_quickstart.py`: the same graph query in Cypher and Gremlin |
| `rivers` | `rivers[delta]` | `rivers_quickstart.py`: define assets and materialize them in-process |

## AI Gateway (MLflow)

The `mlflow` module also serves MLflow's built-in AI Gateway, fronted at `/ai-gateway`
(`MLFLOW_AI_GATEWAY_URL`). Clients pick the provider surface they speak below it:

| Surface | Path | Speaks |
| --- | --- | --- |
| Anthropic | `/ai-gateway/anthropic/v1/messages` | Anthropic Messages (e.g. Claude Code via `ANTHROPIC_BASE_URL=$MLFLOW_AI_GATEWAY_URL/anthropic`) |
| OpenAI | `/ai-gateway/openai/v1/{responses,chat/completions}` | OpenAI Responses / Chat Completions |
| Unified | `/ai-gateway/mlflow/v1/chat/completions` | OpenAI-compatible, any configured provider |

The `model` a client sends is the name of a gateway endpoint. On every `docker compose up`, a
one-shot `mlflow-gateway-init` creates one endpoint per entry in the `mlflow.ai_gateway_models`
knob (`provider:model` pairs), each named after the model id and with usage tracking on. Clients
send no key of their own: the gateway route drops caller credentials, so MLflow always uses the
credential it stores, encrypted in its database and never written into the rendered stack.

The `mlflow.upstream` knob picks where the gateway calls models, and the default models with it
(the Claude Opus, Sonnet and Haiku models, under the same endpoint names whatever the upstream):

| `upstream` | Calls | Credentials, from the process that runs `up` |
| --- | --- | --- |
| `keys` (default) | the providers | `ANTHROPIC_API_KEY`, `OPENAI_API_KEY`, `GEMINI_API_KEY` |
| `databricks` | a workspace's serving endpoints (`databricks:databricks-claude-opus-5-5` serves `claude-opus-5-5`) | `DATABRICKS_HOST`, and `DATABRICKS_METADATA_SERVICE_URL` or `DATABRICKS_TOKEN` |
| `neon` | the Neon AI Gateway of the environment's branch | `NEON_AI_GATEWAY_BASE_URL`, `NEON_AI_GATEWAY_TOKEN` |

- **Databricks.** With `DATABRICKS_METADATA_SERVICE_URL` (a Databricks SDK metadata-service
  token endpoint, which the desktop serves for a CLI profile), the stored secret holds no token:
  the MLflow server's Databricks SDK fetches tokens from the endpoint and refreshes them before
  they expire. From the CLI, `export DATABRICKS_TOKEN="$(databricks auth token -p <profile> |
  jq -r .access_token)"` works until the token expires; re-run `up` with a fresh one.
- **Neon.** A Neon instance whose branch has the AI Gateway enabled gets both variables from
  its Neon source. Its models are the gateway's (`GET $NEON_AI_GATEWAY_BASE_URL/v1/models`).

Every module declares the secrets it reads (`Provides::secrets`, in `plan.json` as `secrets`), so
a launcher resolves them from its secret providers by name. One is required:
`MLFLOW_CRYPTO_KEK_PASSPHRASE` seals the stored credentials. Generate it once and keep it (the
README's key passphrase step):

```bash
export MLFLOW_CRYPTO_KEK_PASSPHRASE="$(openssl rand -base64 32)"
export ANTHROPIC_API_KEY=...
docker compose up -d
```

A stack rendered before it was required sealed its keys under `lakehouse-dev-kek`: set that to
keep them. A pair whose credential is missing is skipped with a log line. Endpoints the job
made follow the upstream when it changes; endpoints made in the MLflow UI (`/mlflow/#/gateway`)
are left alone.

Upgrading a stack created with an older MLflow image: MLflow refuses an out-of-date schema. Back up
`.data/`, then run `docker compose run --rm mlflow sh -c 'mlflow db upgrade "$MLFLOW_BACKEND_STORE_URI"'`
once (or start from an empty `.data/`).

## Agents (Omnigent)

The `omnigent` module runs the [Omnigent](https://github.com/omnigent-ai/omnigent) agent
platform as part of the stack, with the relational store it needs. Its agents' models come
from the upstream the `omnigent.upstream` knob picks:

| `upstream` | The host's harnesses call | Credentials, from the process that runs `up` |
| --- | --- | --- |
| `auto` (default), `mlflow` | MLflow's AI Gateway (add `mlflow`; it traces every call) | none in the host: MLflow holds them |
| `neon` | the Neon AI Gateway of the environment's branch | `NEON_AI_GATEWAY_BASE_URL`, `NEON_AI_GATEWAY_TOKEN` |
| `databricks` | a workspace's serving endpoints (`databricks-<model>`) | `DATABRICKS_HOST`, and `DATABRICKS_METADATA_SERVICE_URL` or `DATABRICKS_TOKEN` |
| `keys` | the providers | `ANTHROPIC_API_KEY`, `OPENAI_API_KEY` |

Without `mlflow` in the stack, `auto` is a plan error: pick an upstream. Under `databricks`, the
host installs an Omnigent provider config (`modules/omnigent/databricks/config.yaml`, no
credential in it) whose key helper fetches a token from the metadata-service endpoint whenever
Claude needs one, so tokens refresh on their own.

- **Server.** The web UI and API are fronted at `/omnigent` (`OMNIGENT_URL`), with no request
  timeout so session streams stay open. Its state lives in the stack's Postgres.
- **Agent host** (knob `omnigent.host`, on by default). A container on the stack's network
  that runs the agents. It loads `client/container.env` and forwards every key to the agents,
  so they see `UNITY_CATALOG_URL`, `MLFLOW_TRACKING_URI`, `AWS_ENDPOINT_URL_S3`, the OTLP
  endpoint, and the rest of the selected modules' addresses. Its harnesses (Claude Code, Codex,
  …) call the upstream. Through MLflow's AI Gateway
  (`ANTHROPIC_BASE_URL=$MLFLOW_AI_GATEWAY_URL/anthropic`) the host holds no provider key.
  `omnigent.model` / `omnigent.fast_model` pick the models the harness uses (the gateway's
  endpoint names). With MLflow, export the passphrase and a provider key before `up` so the
  gateway is seeded:

  ```bash
  export MLFLOW_CRYPTO_KEK_PASSPHRASE="$(openssl rand -base64 32)" ANTHROPIC_API_KEY=...
  docker compose up -d
  open http://localhost:9080/omnigent/
  ```

- **Your own host.** Agents can also run on your machine against the stack's server:
  `omnigent host "$OMNIGENT_URL"` or `omnigent run --server "$OMNIGENT_URL"`, with
  `client/host.env` loaded.
- **MCP servers through the egress gateway.** Every [egress route](../../docs/egress-gateway.md)
  with `mcp` set and `omnigent` among its `consumers` becomes a service in Omnigent's MCP
  registry. The registry is rendered to `modules/omnigent/mcp-registry.yaml`, mounted into the
  server, and named by `OMNIGENT_MCP_REGISTRY`. Each service's id is the route's name,
  its `url` is the route's `http://egress-gateway:<port><path>`, and its `tools` are the route's
  `mcp.tools`. Each service also has `auth: none` and `allow_http: true`: the egress gateway
  adds the route's credential and does the TLS, so neither the registry nor any Omnigent
  container holds the key. A session selects services by id
  (`mcp_registry_services: ["<route>"]`). Omnigent's rules apply at plan time: an MCP route
  for Omnigent is named in lowercase letters, digits, `-` and `_`, starts with a letter, has
  at most 40 characters and no `__`, and lists at least one tool. Without such a route there
  is no registry file and no variable.

  ```toml
  [[selection.egress.routes]]
  name = "tickets"
  upstream = "https://tickets.example.com"
  path = "/mcp"
  consumers = ["omnigent"]
  credential = { kind = "bearer", secret = "TICKETS_API_KEY" }
  mcp = { title = "Tickets", tools = ["search", "read_ticket"] }
  ```

**Auth.** With the gateway open (the default), Omnigent runs single-user, like the rest of the
stack. With gateway sign-in on, Omnigent trusts the identity the gateway asserts (`Remote-Email`):
its users are the Authelia users, and with policy on the policy applies (chatting needs `writers` or
`admins`). An agent host can't present that identity, so the in-stack host is not rendered
while the gateway authenticates.

### Unity Catalog tools over MCP (`uc-mcp`)

The `uc-mcp` module runs mangrove's `uc mcp serve` (from the `unity-catalog-rs` image) over
Streamable HTTP, so agents get Unity Catalog tools. It requires `unity-catalog-rs`, since
principal search uses mangrove's SCIM API, and calls that server directly on the compose network.

- **Addresses.** At the gateway it is `<gateway>/uc-mcp/mcp` (`UC_MCP_URL`; the route has no
  request timeout, for the event streams). In-network it is `http://uc-mcp:8090/uc-mcp/mcp`,
  which an agent bundle running on the in-stack host can name directly.
- **Tools.** Tools that only an MCP App's UI should call are offered only to clients that declare
  the `io.modelcontextprotocol/ui` extension when they initialize.
- **Auth.** The server does no inbound authentication; the gateway is its only boundary (its
  sign-in gates the route when on). It calls the catalog with no token, because the local server
  is anonymous. It accepts only these `Host` values: `localhost`, `127.0.0.1`, `uc-mcp`, and the
  gateway's host-side and in-network names (`envoy`, or `<env>.localhost` and `<env>.internal`
  under sign-in).

## Unity Catalog OSS (`unity-catalog-oss`)

The `unity-catalog-oss` module runs the open-source Java server
(`unitycatalog/unitycatalog`) and needs **Unity Catalog 0.8 or later**. An `image` override
must be a 0.8 or later build too.

- **Schema.** From 0.8 the server never changes its own database schema, and it refuses to
  start on a database that isn't at its release's schema version. With a `relational_db` (any
  setup except `embedded_metadata = true`), a one-shot `unitycatalog-schema` runs
  `bin/start-uc-server --upgrade-schema` against the same `server.properties` and
  `hibernate.properties` once the database is healthy, and the server waits for it to exit 0.
  The step sets up an empty database, upgrades an older one and does nothing on a current one,
  so it runs on every `up`.
- **Hosted Postgres.** Point `hosted-postgres` at a direct host, not a PgBouncer pooler in
  transaction mode: the upgrade holds a session lock the pooler can't keep.
- **Embedded metadata.** With `embedded_metadata = true` the server keeps its own H2 file, and
  there is no schema step.
- **Storage.** With `storage_bootstrap = "api"` (the default), `unitycatalog-storage` registers a
  storage credential and an external location per bucket. Which kind follows the object store:
  - **S3-compatible** (RustFS by default, `minio-aistor`, or a hosted store at an endpoint outside
    `amazonaws.com`): an `s3_compatible_access_key` credential with the store's keys and its
    role, and a location at the store's endpoint with path-style access. UC vends path-scoped
    sessions straight from the store's STS, with no shim. A hosted store without a `role_arn`
    (no STS) is registered with its keys alone, and UC vends engines the endpoint only, or the
    keys themselves with `static_key_vending = true` (not scoped to a path or operation).
  - **AWS IAM role** (RustFS with `emulate_aws = true`, or `aws-s3` on Amazon S3): an `aws_iam_role`
    credential. UC calls the AWS STS and S3 hostnames, which RustFS answers in-network through
    the gateway's TLS listener and an STS shim. The session policies keep their KMS statements.
- **MinIO AIStor.** `minio-aistor` is an in-stack alternative to RustFS, reached the same way.
  AIStor denies every S3 call without a license; its free one covers a single node. Set it as
  `AISTOR_LICENSE` (README.md says where to get it), which Compose passes through to the
  server. MinIO refuses STS `AssumeRole` with the root keys, so its init creates the buckets and
  a user allowed only them, and consumers get that user's keys. It doesn't answer the AWS
  hostnames, so it conflicts with `puppygraph`.
- **Credential encryption key.** UC seals the stored storage secrets under
  `UC_SERVER_CREDENTIAL_ENCRYPTION_KEY` (32 random bytes, base64), read from the environment of
  the process that starts the stack. `trestle up` generates one the first time and keeps it.
  With plain `docker compose`, export it yourself (README.md says how). If the stack
  registers an S3-compatible store and the key isn't set, the server refuses to store the
  store's keys, and `unitycatalog-storage` exits with that error and a pointer to README.md.
  Trestle doesn't wrap the server's entrypoint, so the server runs as the image sets it up
  (its `ENTRYPOINT` and user).

### One endpoint for an S3-compatible store

UC vends one endpoint per location to every client: the server, other containers, and host-side
tools. So RustFS is reached at a name all of them resolve,
`http://s3.<label>.localhost:<port>`. `<label>` is the env's host label (its name by default),
and `<port>` is the store's dedicated gateway listener, which is the same on the host and in the
network.

- **In the network,** the gateway holds the name as a network alias. Without a gateway, RustFS
  holds it itself and is published and listens on the same port inside and out (its direct host
  port, `9000` plus any `port_offset`).
- **On the host,** every `*.localhost` name resolves to loopback. macOS, systemd-resolved,
  browsers and curl do this with no setup, so host clients need nothing. On a resolver that
  doesn't, add `127.0.0.1 s3.<label>.localhost` to `/etc/hosts`.
- **Clients** must use the vended endpoint and path style
  (`external_location_settings.s3_compatible`), not the AWS defaults.
- **Limits.** curl inside a container skips DNS for `*.localhost`, but S3 SDKs (boto3, the AWS
  CLI, Java, `object_store`, DuckDB) don't. On Kubernetes the store keeps its in-network address,
  which host clients can't reach.
- **Bucket region.** S3 clients that look a bucket's region up with HeadBucket (MLflow, before
  it uploads a model) read it from `x-amz-bucket-region`, which RustFS doesn't send. The
  gateway adds it on the store's listener. Without a gateway nothing adds it, so MLflow can't
  upload to a gateway-less S3-compatible store. Enable the gateway, or set `emulate_aws = true`.
- **PuppyGraph** reads storage only at the AWS hostnames, so with `puppygraph` RustFS emulates
  AWS by default, and `emulate_aws = false` is rejected.

## Unity Catalog in Rust (`unity-catalog-rs`)

The `unity-catalog-rs` module runs mangrove's Unity Catalog server, another implementation of the
`unity-catalog` API (`unity-catalog-oss` is the other). It runs in a container or, with
`[selection.hosted.unity-catalog-rs] vendor = "neon-function"`, as a Neon Function. The two
placements share one configuration document except for how the server seals what it stores:

- **In a container** it seals through the secret server's key service, under the keyring of its
  key `server-kek` (`Provides::keys`). The container gets the socket (`TRESTLE_SDS_SOCKET`) and the
  key's name (`TRESTLE_KEY_SERVER_KEK`), never a key-encryption key. The keyring is held by
  `TRESTLE_KEYRING_UNITY_CATALOG_RS__SERVER_KEK`, which only the secret server's launch
  environment has. `trestle key rotate <ws>/<env> unity-catalog-rs/server-kek` mints it for a new
  environment and adds versions while the server runs. For an environment that ran on
  `UC_SERVER_KEK` before, `trestle up` imports that key once as version 1, aliased `kek-1`
  (`Provides::key_imports`), or `trestle key import … --from UC_SERVER_KEK --alias kek-1` does it
  by hand. The environment gets the egress module for the secret server.
- **As a Neon Function** it can't reach the socket, so `UC_SERVER_CONFIG_YAML` keeps a local
  key-encryption key (`encryption.active`, `kek-1`), read from `UC_SERVER_KEK`, which the
  function's deployment sets (`function_secrets`).

Its deployment doesn't authenticate its callers, and a function's URL is public, so as a Neon
Function it runs only from a release (`[context.neon_release]`), whose manifest says how each
function authenticates its callers (`callers`). Outside a release the plan refuses it.

mangrove's admin API sweeps and counts the sealed values: `POST /api/admin/v1/encryption/rewrap`
and `GET /api/admin/v1/encryption/kek-usage`. The local server is anonymous with an allow-all
policy, so any caller on the environment's network may use them. The gateway doesn't route them.
The generated README's deploy step walks through the keyring.

## Graph queries (PuppyGraph)

The `puppygraph` module runs [PuppyGraph](https://docs.puppygraph.com), which answers
openCypher and Gremlin queries over Unity Catalog's Delta tables in place, with no copy into a
graph store. Selecting it pulls in `unity-catalog-oss` (the OSS server, whose storage
registration it reads through) and the stores it needs. PuppyGraph needs
a lot of memory: give Docker about 8 GB.

- **Schema.** Which tables are nodes and edges lives in `graphs/puppygraph/schema.json`, next
  to `compose.yaml`. It's yours to edit and is written only once. Point each mapping at catalog
  `uc` (the Unity Catalog catalog named by the `puppygraph.catalog` knob, default `unity`):

  ```json
  {
    "node": [{
      "label": "person",
      "dataSourceGroup": {"externalDataSource": {
        "enabled": true, "catalog": "uc", "schema": "default", "table": "person",
        "mappedField": [{"sourceFieldName": "id", "targetFieldName": "id"},
                        {"sourceFieldName": "name", "targetFieldName": "name"}]
      }},
      "id": [{"name": "id", "type": "STRING"}],
      "attribute": [{"name": "name", "type": "STRING"}]
    }],
    "edge": []
  }
  ```

  On every `up`, the one-shot `puppygraph-schema` merges in the generated connection
  (`modules/puppygraph/catalog.json`, the UC metastore) and uploads the result. PuppyGraph
  checks every mapping against the tables before it accepts the schema. While no nodes are mapped it skips the upload, so a
  schema built in the web UI is kept. After editing, run
  `docker compose up puppygraph-schema`.
- **Connections.** PuppyGraph calls Unity Catalog directly on the compose network
  (`puppygraph.uc_url`), not through the gateway, so gateway sign-in doesn't block it. It reads
  the Delta files with temporary credentials UC vends, so it holds no storage keys. Those reads
  go to the AWS S3 hostnames the gateway answers for RustFS (PuppyGraph turns RustFS's
  `emulate_aws` on), so the container trusts the
  gateway's local CA, in its JVM and in the OS store its native engine uses. That's why it
  starts as root (as all of PuppyGraph's processes do). UC vends nothing for Azurite, so the
  graph can't read table data on an Azure store.
- **Endpoints.** The web UI has its own gateway listener (`PUPPYGRAPH_URL`), because it only
  serves at `/`. Bolt (7687) and Gremlin (8182) are published directly, shifted by
  `port_offset` (see [Several environments on one host](#several-environments-on-one-host)). All three use
  PuppyGraph's login, `puppygraph` / `puppygraph.password` (default `puppygraph123`). Gateway
  sign-in does not cover them, so set your own password if others can reach those ports.
  Omnigent's agents get the addresses through `client/container.env`, like every other
  module's.

## Orchestration (Rivers)

The `rivers` module runs [Rivers](https://orchestrator.rs), an asset-based orchestrator:
pipelines are Python functions decorated with `@rs.Asset`, collected in a `CodeRepository`,
and scheduled and run by its Rust core. It fills the `orchestration` role.

- **One process.** The container runs `rivers dev`: the web UI, the scheduler and the code
  location, with SurrealDB embedded. That storage doesn't outlive the container, so run
  history resets when it restarts.
- **Pipelines.** The code location is `pipelines/rivers/`, next to `compose.yaml`. It is
  written once (a two-asset `quickstart.py`) and then yours to edit; reload the code location
  from the UI to pick up changes. The `rivers.module` knob (default `quickstart`) names the
  module whose `repo` is loaded.
- **Packages.** Selecting it generates the client workspace, which carries `rivers[delta]`
  (and every other selected module's client packages). The server installs the workspace into
  its own virtualenv, as `marimo` does. `client/pyproject.toml` is regenerated on render, so
  pipelines can't add packages of their own yet. Pipelines read the stack's in-network
  addresses from `client/container.env`.
- **Endpoints.** The web UI only serves at `/`, so it has its own gateway listener
  (`RIVERS_URL`). With gateway auth on, that listener is behind sign-in (on the same
  `https://<env>.localhost` origin, at its own port) and Rivers runs in forward-auth mode,
  taking the user from the `Remote-*` headers the gateway sets from the verified token.

## Platform features: identity, policy, observability

Some capabilities belong to the whole environment rather than to one service. Each is filled
by one provider module, and every module that can work with it does:

```toml
[selection.platform]
identity = true        # sign-in (the `auth`-role provider, Authelia); needs the gateway
policy = "opa"         # authorization (the `policy`-role provider: `opa` or `olai-pdp`)
observability = true   # traces (the `tracing`-role provider, Jaeger)
```

Policy needs neither the gateway nor identity. Each integration says what it needs: the
gateway's check decides on the identity sign-in asserts, so it stays off without identity,
while a service that authenticates its own callers still asks the engine.

`true` picks the catalog's provider; a module id picks that one. `trestle env new --identity`
/ `--policy` / `--observability` set these (`--policy=opa` names a provider), and the wizard
asks for them. The providers join the environment on their own, so they are not modules to
pick.

**Integrations.** A module declares what it can integrate with, and over which protocols
(`Provides::integrations`), and a provider declares the protocols it serves
(`Provides::protocols`). Wherever a selected feature's provider speaks one of a module's
protocols, the integration is on. A selection opts a module out:

```toml
[selection.integrations.opa]
observability = false
```

The plan lists every integration (`Plan::integrations`, `integrations` in `plan.json`) as
`active` (with its protocol and in-network endpoint), `disabled`, or `incompatible` with a
reason. A module's templates read its active ones as `integrations.<feature>`. In the
baseline:

| Module | Integrates with | Over |
|---|---|---|
| `envoy` (the gateway) | identity, policy (needs identity), observability | OpenID Connect (`authelia`, `neon-auth`) or forward-auth, Envoy gRPC `ext_authz` (served by `opa`, and by `olai-pdp` in the stack), OTLP/gRPC |
| `opa` | observability | OTLP/gRPC (`distributed_tracing`) |
| `omnigent`, `rivers` | identity, from the gateway's `Remote-*` headers | — |
| `unity-catalog-oss` | identity and policy, each needing the other | OpenID Connect tokens (`authelia`, `neon-auth`; forward-auth is incompatible), OPA's decision API (`POST /v1/data/uc/authz`, served by `opa` and by `olai-pdp` in the stack) |
| `unity-catalog-rs` | policy | olai-auth's `/v1/authorize`, served by `olai-pdp` (OPA doesn't serve it: incompatible) |

Manifests before version 7 configured sign-in and policy on the gateway
(`[selection.gateway] auth / policy`, the `envoy` `auth` knob, or `authelia` / `opa` /
`jaeger` in `modules`). They still plan the same; reading one migrates it
(`migrate_platform`).

### Identity and policy at the gateway

- **Authentication**: identity fronts every API and UI route on the shared listener with
  OpenID Connect. With Authelia (the default outside Neon) the gateway runs the
  authorization code flow against it (Envoy's `oauth2` filter, session cookies) and verifies
  every request's JWT access token (`jwt_authn`: signature, `iss`, `aud`, expiry). API
  clients send an Authelia access token as `Authorization: Bearer`; scripts and jobs get one
  from Authelia's client-credentials client (`trestle-service`). The verified claims reach
  upstreams as `Remote-User` (`preferred_username`) / `Remote-Email` / `Remote-Name` /
  `Remote-Groups` (comma-joined). Client-supplied copies are stripped before any check runs.
  Authelia still serves forward-auth (`ext_authz`, the same headers) to a provider-agnostic
  gateway that asks for it.
- **Authelia as the issuer**: its issuer is `https://<env>.localhost:<port>/authelia`. The
  gateway routes its pages and endpoints there (sign-in off on that route), holds
  `<env>.localhost` as a network alias, and also listens on the host port in the container,
  so services in the stack fetch its discovery document and keys at the URL browsers use,
  trusting the gateway's CA. Its signing key and its clients' secret digests are minted
  into the `authelia-keys` volume by a one-shot; `OIDC_HMAC_SECRET`,
  `OIDC_GATEWAY_CLIENT_SECRET`, `OIDC_SERVICE_CLIENT_SECRET` and `OIDC_COOKIE_KEY` are
  minted once per environment and passed by name, never written to the render.
- **Managing users**: with identity on, accounts live in `modules/authelia/users.yml`, and a step
  in the environment's deployment `README.md` explains how to edit them: add a block per user with an
  argon2id password hash, then `docker compose restart authelia`. The file starts with one
  demo account (`demo` / `authelia`) and is written on the first render only, so later
  `trestle env render` runs keep your edits; delete it and re-render to restore the default.
  Environments rendered before the file moved had it at the root; the next render moves that
  copy into place.
- **HTTPS under auth**: Authelia only issues sessions for a dotted cookie domain on a secure
  origin (and OpenID Connect needs HTTPS), so with auth on the shared listener serves
  `https://<env>.localhost:<port>` from
  the host (browsers resolve `*.localhost` to loopback; no `/etc/hosts` entry needed). The
  certificate comes from the gateway's local CA. Fetch it with
  `docker compose cp gateway-certs:/certs/ca.pem .` and trust it in your browser, or pass
  `curl --cacert ca.pem`. In-network callers keep plain HTTP at the gateway's
  `<env>.internal` network alias. `client/*.env` already points at both. Without auth, the
  gateway stays on `http://localhost:<port>`.
- **Authorization**: policy adds an Open Policy Agent check after
  authentication (Envoy gRPC `ext_authz`, failing closed). The
  policy is `policies/authz.rego`, written once and then yours to edit. By default any
  signed-in user may read and the `writers` or `admins` group may write. Check changes with
  `opa test policies/`, and roll them out with `--set opa.dry_run=true` first: every
  request is allowed and each decision is logged (`docker compose logs opa`).

### Unity Catalog (OSS) and a policy engine

With identity and policy on, `unity-catalog-oss` (0.8 or later) authorizes its callers
(`server.authorization=enable`), with Authelia in a local stack or Neon Auth on a branch. It
trusts the gateway's OpenID Connect issuer (`UC_SERVER_ALLOWED_ISSUERS`, `…_JWKS_URIS`,
`…_AUDIENCES`): a client exchanges its token for one of Unity Catalog's own at
`/api/1.0/unity-control/auth/tokens`, as a Unity Catalog user that already exists (by the
token's `email`, else its client id as the user's external id). Every privilege check then
goes to the engine over OPA's decision API (`server.authorization.provider=opa`), and Unity
Catalog's own grants don't decide.

- `opa` answers at `http://opa:8181/v1/data/uc/authz` from `policies/uc_authz.rego`, which
  **allows everything** until you replace it. It is written once and then yours, like
  `authz.rego`. OPA's REST API answers only that decision and `/health`
  (`system_authz.rego`, re-rendered), so nothing on the network can read or replace policies.
- The server's probe moves to its observability port (`/readyz` on 8090). The server makes
  its own `admin`, which can't sign in with an identity provider's token, so the bootstrap
  signs in as it with a token the `unitycatalog-admin-token` one-shot signs
  (`bin/uc-admin-token`): `unitycatalog-storage` registers storage, and `unitycatalog-users`
  adds the identity provider's users. The server's signing key stays in the
  `unitycatalog-conf` volume.
- With Authelia, `unitycatalog-users` adds every enabled account in
  `modules/authelia/users.yml` (by email) and the service client (external id
  `trestle-service`) on every `up`. The server trusts the gateway's CA and resolves the
  `*.localhost` issuer through the JDK (its HTTP client would resolve it to loopback). With
  Neon Auth the deployment `README.md` gets a step to add users (`bin/uc … user create`).
- Through the gateway a caller presents the identity provider's token, which Unity Catalog
  doesn't accept: call it with a Unity Catalog token in the network (or as a function).

A forward-auth provider asserts identity only in headers, which Unity Catalog doesn't read:
with one, the integrations are incompatible and the server stays open.

### A decision point for services: `olai-pdp`

`olai-pdp` is breakwater's Cedar policy decision point
(`ghcr.io/open-lakehouse/pdp`), serving olai-auth's `POST /v1/authorize` and OPA's
decision API, and, in the stack, Envoy's gRPC `ext_authz`. With `policy = "olai-pdp"`,
`unity-catalog-rs` asks it over `/v1/authorize`, `unity-catalog-oss` over OPA's decision
API, and the gateway over `ext_authz`.

- **In the stack** it runs as `http://olai-pdp:8080` on its own `authz`
  database, which a one-shot `pdp migrate` prepares. It decides with breakwater's
  built-in `Lakehouse` policies plus `policies/olai-pdp.cedar`, which is written
  once and then yours. Unity Catalog's `UnityCatalog` namespace needs its schema
  fragments and policies there. Unity Catalog presents the minted
  `AUTHZ_TOKEN_UNITYCATALOG`.
- **OPA's decision API** runs on a trusted listener,
  `http://olai-pdp:8181/v1/data/uc/authz`, because Unity Catalog's Java server sends no
  credential. The listener takes none and decides every check as `UCJAVA`, in the image's
  privilege-level `UnityCatalogOpa` namespace, with `policies/olai-pdp-uc.cedar`. That file
  allows everything until you replace it. The stack network is the listener's boundary, so
  the offer is stack-only (`ProtocolOffer::in_stack`): a hosted `olai-pdp` doesn't serve it.
- **The gateway** asks it over `ext_authz` on `olai-pdp:9191`, as the `GATEWAY` caller in the
  image's `Gateway` namespace, with `policies/olai-pdp-gateway.cedar` (allows every signed-in
  request until you replace it). It presents the minted `AUTHZ_TOKEN_GATEWAY` in the call's
  metadata (`ProtocolOffer::bearer`). `envoy.yaml` holds only a placeholder
  (`@AUTHZ_TOKEN_GATEWAY@`), which the gateway's start command fills from its environment, so
  the secret is never written to the render. With Neon Auth's EdDSA tokens the decision
  point verifies the forwarded token again (`PDP_EXT_AUTHZ_JWT_*`). It verifies EdDSA only,
  so with Authelia's RS256 tokens it takes the identity headers the gateway set from the
  token it verified.
- **Principals.** In the stack there is no Neon Auth user source, so the decision point decides
  for the identities its callers assert as bare users (`PDP_UNRESOLVED_PRINCIPALS=user`),
  matched by id: `Lakehouse::User::"admin"` is Unity Catalog's admin, `"demo"` Authelia's demo
  user at the gateway, `"trestle-service"` its service client in Unity Catalog. It resolves
  principals only from Neon Auth's users, not from verified token claims or a trusted
  caller's assertion, so the setting stays until breakwater's decision point can.
- **As a Neon Function** (slug `authz`, `${AUTHZ_FUNCTION_URL}`), its deployment
  brings the policies, and the token is a named function secret.
- **Reachability.** A function can't call a container. A `unity-catalog-rs`
  function with `olai-pdp` in the stack is `PlanError::Unreachable`. With both
  as functions, the Unity Catalog deployment gets
  `AUTHZ_URL=${AUTHZ_FUNCTION_URL}` and the `AUTHZ_TOKEN_UNITYCATALOG` secret
  from the plan (`Plan::neon_requirements()`).

Dedicated listeners are not gated by default: resource backends (object stores) and UIs with
their own login (PuppyGraph) stay open. An endpoint opts in with `RouteOptions::gated`
(`rivers` does): its listener then gets the same sign-in and HTTPS as the shared one, and
its origin is one of the gateway client's callbacks.

## Environments without a gateway

A bare deployment (a service and its backends, say Unity Catalog with Postgres and an
object store) can skip the gateway:

```toml
[selection.gateway]
enabled = false   # `trestle env new --no-gateway`, or "No gateway" in the wizard
```

The planner then assigns no routes. Each container's surface endpoints are published on
their own host port: the endpoint's declared host port, else its internal port (Unity Catalog
at `localhost:8080`, RustFS at `:9000`, Azurite at `:10000`, MLflow at `:5000`). If another
service already holds that port, the endpoint gets the next one from
`dedicated_listener_ports` / `dedicated_listener_port_base`. An endpoint's address is the path
its service serves, which is the gateway prefix after the rewrite the gateway would have
applied (MLflow's tracking API is at `/mlflow/api/2.0/mlflow`). Connections, `client/*.env`
and `LAYOUT.md` all use these direct addresses. A module template publishes its ports from
`published_ports`, as the gateway's does.

A module that answers public hostnames in-network (RustFS's AWS S3/STS hostnames with
`emulate_aws = true`, which Unity Catalog vends credentials against) still needs the gateway's TLS listener. So Envoy runs for
that listener alone: it publishes no port and fronts no endpoint, and `Plan::has_gateway` is
false. Sign-in, policy, an app upstream and selecting the gateway module explicitly all need
the gateway, so planning rejects them with `PlanError::GatewayRequired`.

## Several environments on one host

Each environment is its own compose project, so networks, named volumes and the gateway's CA
are already separate. What two environments share is the host's ports. A
[`WorkspaceManifest`](src/workspace.rs) (`trestle-workspace.toml`) lists member environments
and gives each a slot. A member's `RuntimePlacement` (`WorkspaceManifest::placement`) is where
it runs, and `RuntimePlacement::apply` writes it into the member's `PlanCtx` at plan time. The
`EnvManifest` never persists it, so one environment can be placed twice:

- `gateway_host_port`, `gateway_admin_port` and `dedicated_listener_port_base`: the
  manifest's own values shifted by `slot × 1000` (slot 1 serves the gateway on `10080`).
- `port_offset`: the same shift for host ports a module declares itself (PuppyGraph's Bolt and
  Gremlin, and the direct publishes of an env without a gateway).
- `project_name`: `<workspace>-<env>`, the compose `name:`.
- `host_label`: `<workspace>-<env>` too, the label of the hostnames (`demo-prod.localhost`)
  and so of the sign-in cookie domain. Hosted resource names keep following `env_name`.
- `mesh_network`: with `mesh = true`, `trestle-<workspace>-mesh`. The gateway, and only the
  gateway, joins it under the alias `<label>.mesh`, so cross-environment traffic always passes
  through an Envoy.

The CLI drives it:

```bash
trestle workspace init demo --mesh   # writes demo/trestle-workspace.toml
cd demo
trestle workspace add dev -y         # every `trestle env new` flag works here
trestle workspace add prod --identity -y # slot 1: gateway on https://demo-prod.localhost:10080
trestle workspace list               # slot, project, gateway, and whether it runs
trestle workspace render             # re-render all, then check no port is bound twice
trestle workspace up [ENV…]          # docker compose up -d --wait, per member
trestle workspace down [ENV…]        # --volumes to drop their data too
```

`trestle env render` inside a member applies the workspace's placement too; `env.toml` stays
as it is.

`Plan::host_ports` lists every host port a plan binds. Planning rejects one that is bound twice
(`PlanError::HostPortCollision`), and `port_conflicts` finds the ports two planned members
share. The design and the road to SPIFFE/SPIRE are in
[`docs/multi-env.md`](../../docs/multi-env.md).

## Model refs and `plan.json`

A module can name the implementation it packages as an element of an external architecture
model (`model: postgresql` in a manifest, `Module::model()` in code). It's identity only:
the planner never reads it, and only its shape is checked (dot-separated identifiers).
Every baseline module carries one, and the plan projection repeats it on each graph node.

`trestle env render` (and `env new`) write `plan.json` beside `compose.yaml`: the settled
plan as a versioned, credential-free document for tools that join the environment to
something else. It holds the functional graph (nodes with model refs, edges with stable
`kind:from→to:qualifier` keys), every container with its component (services plus each
module's declared `helpers`), the gateway layout, the host and container client environments,
the file manifest without contents, and provenance (digests of the catalog and the recipe).
Identical inputs give identical bytes. The schema is
[`schema/plan.v1.schema.json`](schema/plan.v1.schema.json), and
`tests/fixtures/plan/` holds examples.

`trestle env list-modules --json` prints the catalog the same way, with its identity;
`--dir <env>` includes the module manifests that environment's `env.toml` lists under
`[catalog] manifests` (paths relative to the `env.toml`, merged over the baseline).

## Mermaid diagram

`graph_mermaid` renders the functional graph as a Mermaid flowchart for Markdown: components
by name and role, hosted providers grouped by cloud, and each edge labelled with the port,
routed prefixes or protocol and resources. The generated root `README.md` embeds it under
**Architecture**, `trestle env diagram [--fenced] <env>` prints it, and the browser planner
returns it as `PlanResult.mermaid`.

## Seeing the rendered output

To materialize and print every artifact a selection produces (the Envoy gateway config,
`compose.yaml`, `.env`, the Postgres init script, and each module's compose fragment):

```bash
cargo run -p olai-stack-topology --features std-io --example render_stack
# choose modules (by their short ids):
cargo run -p olai-stack-topology --features std-io --example render_stack -- envoy postgres rustfs jaeger
# prefer Azurite over RustFS for the object_store role:
cargo run -p olai-stack-topology --features std-io --example render_stack -- --azurite
```
