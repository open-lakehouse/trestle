# `trestle env` scenario fixtures

Curated environment manifests for manual smoke-testing and golden render tests.
Each scenario is a source `env.toml` under `scenarios/` (plus a placeholder
`secrets.env` for the hosted ones); rendered compose stacks land in
`scratch/env/<scenario>/` (gitignored), and the committed golden renders are in
`expected/<scenario>/`. `smoke/` holds the S3 vending check behind
`just env-smoke-s3`.

## Scenarios (simple → complex)

| Scenario | Modules | What it exercises |
| --- | --- | --- |
| **minimal** | postgres, rustfs (+ the always-on gateway) | Baseline gateway + relational DB + S3 object store (with STS) |
| **lakehouse** | minimal + unity-catalog, mlflow | Resource demands (auto-created DBs/buckets), multi-route gateway, UC S3 credential vending |
| **lakehouse-rs** | lakehouse on `unity-catalog-rs` (mangrove's Rust server) | A second implementation of the `unity-catalog` API: same service and routes, YAML config, migrate job, KEK passed through from the environment |
| **authenticated** | lakehouse + `[selection.gateway] auth = true` (a v2 file: read as the identity feature) | Authelia pulled in automatically; forward-auth on API/UI routes |
| **authorized** | lakehouse + headwaters, `[selection.gateway] auth = true, policy = true` (a v2 file: read as identity + policy) | Authelia plus OPA policy checks at the gateway (`policies/authz.rego`) |
| **agents** | lakehouse + jaeger, omnigent | The agent runtime on MLflow's AI gateway, with tracing |
| **agents-rs** | lakehouse-rs + omnigent, uc-mcp | Unity Catalog tools for agents over MCP (`uc mcp serve`), at the gateway and in-network |
| **full-azure** | lakehouse modules on Azurite + jaeger, headwaters | Provider substitution (`object_store=azurite`), tracing, lineage UI |
| **hybrid** | lakehouse on the hosted `hosted-postgres` and `aws-s3` providers (AWS RDS + S3) | Hosted resources: nothing rendered for them, consumers bind the hosted connection, `${VAR}` secrets resolved from `secrets.env` (placeholders) |
| **neon-hybrid** | mlflow, omnigent on a Neon branch (`hosted-postgres` vendor `neon`, `neon-storage`); unity-catalog, olai-pdp (`authz`), headwaters as Neon Functions | Hosted modules running as `neon-function`s; `secrets.env` stands in for what binding the branch supplies (`trestle up --neon-branch`); the functions deploy from luminescent-lakehouse v0.0.7 (`[context.neon_release]`, `neon-manifest.json`), so `neon/` holds their deploy repository |
| **aistor** | lakehouse on MinIO AIStor (`minio-aistor`) in place of RustFS | An in-stack S3-compatible store on a license passed through (`AISTOR_LICENSE`, free for one node); the init creates the buckets and a non-root user, whose keys UC vends STS sessions with; `just env-up aistor && just env-smoke-s3` checks vending once the license is set |
| **vast** | lakehouse on a VAST Data cluster's S3-compatible DataStore (`vast`, with a role) | A hosted S3-compatible store: Unity Catalog registers it at its own endpoint, path-style, and vends from VAST's STS (HTTPS only); the bucket script runs against the endpoint; `secrets.env` holds placeholders |
| **databricks** | mlflow on a Databricks workspace's Lakebase (`lakebase`) and Unity Catalog (`databricks-unity-catalog`, the `databricks-uc` registry), `upstream = "databricks"`; luminescent's factory server as a Databricks App | A custom module (`factory-server.module.yaml`, `[catalog] manifests`) with `provides.app`, hosted as `databricks-app`: nothing of it in compose, its Lakebase database granted through an app resource, and `databricks/` holds the asset bundle (`databricks.yml`, the app's `app.yaml`) that `deploy/databricks-deploy.sh` validates and deploys (`[context.databricks] profile`) |
| **kubernetes** | lakehouse-rs on the `kubernetes` target | One umbrella Helm chart under `kubernetes/`: RustFS on its upstream chart, the rest on trestle's `workload` chart, config files and the Envoy bootstrap as ConfigMaps, every credential in `kubernetes/launch.env` (the launch Secret, not committed); Unity Catalog seals under a minted `UC_SERVER_KEK`. `crates/trestle/tests/kubernetes_chart.rs` runs `helm template` on it, and `kubectl apply --dry-run=client` on `TRESTLE_TEST_KUBE_CONTEXT` |

Gateway URL for every scenario: `http://localhost:9080` (dedicated object-store listener: `:9100`).
With auth on (**authenticated**, **authorized**) it is `https://<scenario>.localhost:9080` instead,
signed by the gateway's local CA (`docker compose cp gateway-certs:/certs/ca.pem .`).

## Manual workflow

```bash
# List scenarios
just env-scenarios

# Render one into scratch/env/<name>/
just env-render minimal

# Validate compose syntax
just env-validate minimal

# Start (waits for healthchecks) and tear down
just env-up lakehouse
just env-down lakehouse
```

Re-render after changing a scenario manifest or bumping catalog image defaults:

```bash
just env-render lakehouse
```

## S3 credential vending (RustFS)

By default RustFS is an S3-compatible store to Unity Catalog (0.8 and later). The
`unitycatalog-storage` helper registers an `s3_compatible_access_key` credential (RustFS's keys
and a role) and a location at the store's one endpoint, path-style. UC then vends path-scoped
sessions from RustFS's own STS, with that endpoint, to every client:

```
unitycatalog ──http://s3.lakehouse.localhost:9100 (STS)──▶ envoy :9100 ──▶ rustfs
in-network client ──http://s3.lakehouse.localhost:9100──▶ envoy :9100 ──▶ rustfs
host client ──http://s3.lakehouse.localhost:9100 (loopback)──▶ envoy :9100 ──▶ rustfs
```

The gateway holds `s3.<label>.localhost` as a network alias, and the host resolves every
`*.localhost` name to loopback. The server needs `UC_SERVER_CREDENTIAL_ENCRYPTION_KEY` set to
store RustFS's secret key.

### Emulated AWS (`emulate_aws = true`)

With an `aws_iam_role` credential, Unity Catalog OSS has no S3 or STS endpoint override: it
calls `https://sts.<region>.amazonaws.com` to vend credentials, and its clients then call
`https://<bucket>.s3.<region>.amazonaws.com`. With RustFS's `emulate_aws = true` (on by default
with `puppygraph`), the gateway answers those names inside the compose network:

```
unitycatalog ──https://sts.us-east-1.amazonaws.com──▶ envoy :443 ──▶ sts-shim ──▶ rustfs
in-network client ──https://unity.s3.us-east-1.amazonaws.com──▶ envoy :443 ──▶ rustfs
host client ──http://localhost:9100 (AWS_ENDPOINT_URL)──▶ envoy :9100 ──▶ rustfs
```

- The gateway holds every emulated hostname as a network alias (one per bucket, since
  Compose DNS has no wildcards) and terminates TLS with a CA minted by the one-shot
  `gateway-certs` service into the `gateway-certs` volume.
- UC's `server.properties` holds only its real-AWS master identity (keys, region, role ARN;
  no endpoint). The `unitycatalog-storage` helper registers each bucket in UC's database as
  a storage credential and an external location, and turns healthy once it's done. UC
  trusts the CA through `JAVA_TOOL_OPTIONS`. Other in-network clients that should use the
  AWS names must trust it too: `AWS_CA_BUNDLE=/certs/ca.pem` (botocore) or
  `SSL_CERT_FILE=/certs/ca.pem` (object_store, obstore, delta-rs), with the volume mounted.
- `sts-shim` exists because RustFS rejects UC's AssumeRole session policy (mid-word action
  wildcards such as `s3:GetO*`, and `kms:*` condition keys). It expands the wildcards, drops
  the KMS statements, and re-signs. RustFS then enforces the policy, so vended credentials
  stay inside the volume or table prefix.
- Envoy logs one line per request (`<host> <method> <path> -> <cluster> <status>`). A request
  missing from `docker compose logs envoy` went somewhere else, possibly real AWS.

End-to-end check, on either path (UC vends write/read credentials; writes outside the prefix
are denied). On the S3-compatible path the client uses the vended endpoint, and
`AWS_ENDPOINT_URL` is ignored:

```bash
just env-render lakehouse && just env-up lakehouse
just env-smoke-s3
```

## Image overrides

Every service image is a module knob (`image`, plus `init_image` where
needed). Bump defaults centrally in
`crates/stack-topology/src/catalog/images.rs`, or override per environment:

```bash
trestle env new myenv --select postgres,rustfs \
  --set postgres.image=postgres:17 \
  --out-dir scratch/env/custom --force
```

Knobs persist in `env.toml` under `[selection.knob_overrides.<module>]`.
Legacy SCREAMING_SNAKE names (`POSTGRES_IMAGE`, …) are still accepted as
aliases when resolving overrides. Sign-in, policy and tracing are not knobs: they are
platform features, under `[selection.platform]` (`identity`, `policy`, `observability`).
Files before version 7 kept the first two in `[selection.gateway]` (`auth`, `policy`), which
still reads.

## Configurable today vs structural

**Configurable** (CLI / `env.toml` / knobs):

- Module selection and `object_store` provider preference
- Gateway host/admin ports, dedicated listener base, `data_root`
- `auth`, `serve_ui`, and image knobs (`image`, `init_image`, `sts_shim_image`, `certs_image`)

**Structural** (not exposed as knobs yet):

- Internal service ports and gateway route prefixes (planner-derived)
- Postgres/S3/Azure/Authelia credentials (typed connection data; changing them
  requires coordinated catalog updates, not a single env var)

## Runtime environment and secrets

Rendered stacks keep container configuration out of Compose YAML:

- Per-service variables are written under `modules/<module>/.env/` and loaded with
  `env_file` using Compose's raw parser, so URLs and connection strings are not
  reinterpreted.
- Postgres and Authelia use top-level Compose `secrets` plus their native `*_FILE`
  variables. Other images without a file-secret contract keep credentials in ignored
  service env files.
- Generated `.env`, module `.env/` and `secrets/` directories, and `.data/` are covered by
  the generated environment-root `.gitignore`. Sensitive files are written with mode `0600`
  on Unix.
- Operator-owned files such as Authelia's `modules/authelia/users.yml` (explained by the
  `README.md` beside it) and OPA's `policies/authz.rego` are **not** overwritten on
  subsequent renders. Delete the file and re-render to restore the catalog default.

An env file prevents credentials from landing in committed YAML; it does not hide them from
the container process environment. Commands such as `docker compose config` may display the
resolved environment, so treat that output as sensitive.

## Golden tests

`cargo test -p olai-trestle --test env_render` renders every scenario manifest
and compares deterministic non-sensitive artifacts against `test/expected/<scenario>/`.
Sensitive env and secret files are generated only in temporary directories and checked
structurally (existence, references, ignore rules, and file permissions).
Refresh goldens after intentional catalog changes:

```bash
just env-golden-refresh
```
