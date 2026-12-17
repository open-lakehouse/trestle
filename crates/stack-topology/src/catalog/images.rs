//! Central registry of default container image references for the baseline catalog.
//!
//! Each default is exposed as a module `image` / `init_image` knob so
//! environments can override a single service's image via `--set` or `env.toml` without
//! editing templates. Bump versions here when refreshing the baseline stack.

/// Envoy gateway proxy.
pub const ENVOY: &str = "envoyproxy/envoy:v1.40-latest";
/// The egress gateway's Envoy. An exact patch release, unlike the ingress: its
/// `credential_injector` filter and both injected-credential extensions are alpha, and the
/// secret server's integration test runs against this release.
pub const EGRESS_ENVOY: &str = "envoyproxy/envoy:v1.40.2";
/// The SDS secret server the egress gateway fetches its credentials from, built from
/// `crates/secret-server`. 0.0.4 can follow a host endpoint as a live source (the `host` source
/// the planner renders for a host-backed environment). 0.0.3 added the `olai.keys.v1` key
/// service, which wraps and unwraps consumers' data keys under keyrings it alone holds. (0.0.2
/// ended open SDS streams on shutdown, so a recreate takes about a second instead of the drain
/// timeout.)
pub const SECRET_SERVER: &str = "ghcr.io/open-lakehouse/trestle-secret-server:0.0.4";
/// Authelia forward-auth provider.
pub const AUTHELIA: &str = "ghcr.io/authelia/authelia:4.39";
/// The init containers that wait for a service in a Kubernetes rendering.
pub const BUSYBOX: &str = "busybox:1.37";
/// Postgres relational database.
pub const POSTGRES: &str = "postgres:18";
/// RustFS S3-compatible object store with STS. Pinned: the STS shim's action list was probed
/// against this release's policy parser.
pub const RUSTFS: &str = "rustfs/rustfs:1.0.6";
/// One-shot S3 bucket initializer for RustFS.
pub const RUSTFS_INIT: &str = "amazon/aws-cli:latest";
/// MinIO AIStor S3-compatible object store with STS (runs on a free single-node license).
pub const AISTOR: &str = "quay.io/minio/aistor/minio:RELEASE.2026-09-19T17-05-25Z";
/// The MinIO client, for MinIO AIStor's one-shot bucket and user init.
pub const AISTOR_MC: &str = "quay.io/minio/aistor/mc:RELEASE.2026-09-19T15-24-59Z";
/// The Python runtime for RustFS's STS policy shim.
pub const STS_SHIM: &str = "python:3.15-alpine";
/// One-shot that mints the gateway's local CA (needs `openssl` and the JDK's `keytool`).
/// Noble, not the floating tag: its Ubuntu 26.04 rebuild segfaults on 6.8 VM kernels.
pub const CERTS: &str = "eclipse-temurin:25-jdk-noble";
/// Azurite Azure Blob emulator.
pub const AZURITE: &str = "mcr.microsoft.com/azure-storage/azurite:3.37.0";
/// One-shot container initializer for Azurite.
pub const AZURITE_INIT: &str = "mcr.microsoft.com/azure-cli:2.93.0";
/// MLflow tracking server with its built-in AI Gateway (the `-full` image carries the gateway
/// provider dependencies).
pub const MLFLOW: &str = "ghcr.io/mlflow/mlflow:v3.18.0-full";
/// Unity Catalog server. The `unity-catalog-oss` module targets 0.8 and later: it runs the
/// `--upgrade-schema` step 0.8 requires before the server starts.
pub const UNITY_CATALOG: &str = "unitycatalog/unitycatalog:v0.8.0";
/// mangrove's Rust Unity Catalog server (migrate + serve + healthcheck), and its `uc` CLI (MCP server).
/// 0.0.24 seals through the secret server's key service (`encryption.provider.key_service`) and
/// serves the encryption admin API (`kek-usage`, `rewrap`).
pub const UNITY_CATALOG_RS: &str = "ghcr.io/open-lakehouse/mangrove:0.0.24";
/// The Python runtime for Unity Catalog's storage registration helper (stdlib only).
pub const UNITY_CATALOG_STORAGE: &str = "python:3.15-alpine";
/// Jaeger all-in-one tracing backend.
pub const JAEGER: &str = "cr.jaegertracing.io/jaegertracing/jaeger:2.23.0";
/// Open Policy Agent with the Envoy ext_authz plugin (the multi-arch `-static` build).
pub const OPA: &str = "openpolicyagent/opa:1.22.4-envoy-static";
/// breakwater's Cedar policy decision point (`pdp serve`, `migrate`, `healthcheck`), serving
/// olai-auth's `/v1/authorize`. 0.0.2 is the newest release; 0.0.3 adds an OPA-compatible route.
pub const OLAI_PDP: &str = "ghcr.io/open-lakehouse/pdp:0.0.2";
/// Headwaters lineage service (migrate + serve).
pub const HEADWATERS: &str = "ghcr.io/open-lakehouse/headwaters:0.0.12";
/// Omnigent agent-platform server (the coordinator: web UI, REST + WebSocket API).
pub const OMNIGENT_SERVER: &str = "ghcr.io/omnigent-ai/omnigent-server:v0.23.0";
/// Omnigent agent host (runs agents; ships the claude / codex / pi harness CLIs).
pub const OMNIGENT_HOST: &str = "ghcr.io/omnigent-ai/omnigent-host:v0.23.0";
/// The uv + Python runtime the hosted marimo editor installs the client workspace into (the
/// workspace's `pyproject.toml` owns the packages, marimo included).
pub const MARIMO: &str = "ghcr.io/astral-sh/uv:0.13.8-python3.14-trixie-slim";
/// PuppyGraph graph query engine (web UI + REST, Gremlin, openCypher over Bolt). Its bundled
/// `python3` also runs the one-shot schema upload.
pub const PUPPYGRAPH: &str = "puppygraph/puppygraph:1.19.1";
/// The uv + Python runtime the Rivers dev server installs the client workspace into (the
/// workspace's `pyproject.toml` carries `rivers`). Rivers publishes no standalone server image.
pub const RIVERS: &str = "ghcr.io/astral-sh/uv:0.13.8-python3.14-trixie-slim";
