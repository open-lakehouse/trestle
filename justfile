run +cmd:
  cargo run --bin trestle {{ cmd }}

# Regenerate the committed `olai-store/.sqlx/` offline query cache for BOTH sqlx
# backends (SQLite + Postgres).
#
# `cargo sqlx prepare` rewrites the whole `.sqlx/` directory from the queries in a
# single `cargo check`, and a `query!` macro is dialect-bound: SQLite queries can
# only be verified against SQLite and Postgres queries only against Postgres.
# There is no single build that checks both, so we prepare each dialect against
# its own database and take the *union* — safe because every cache entry is a
# hash-named, self-describing (`"db_name"`) file, so the two dialects never
# collide.
#
# Needs sqlx-cli (`cargo install sqlx-cli`) and a reachable Postgres. Connection
# parts default to the throwaway `just test-pg` container; override positionally,
# e.g. `just regen-sqlx myhost 5432 myuser mypass mydb`.
regen-sqlx PG_HOST="localhost" PG_PORT="5433" PG_USER="postgres" PG_PASS="postgres" PG_DB="olai_store":
  #!/usr/bin/env bash
  set -euo pipefail
  cd crates/olai-store
  pg_url="postgres://{{ PG_USER }}:{{ PG_PASS }}@{{ PG_HOST }}:{{ PG_PORT }}/{{ PG_DB }}"
  sqlite_file="$(mktemp -t olai_store_sqlx.XXXXXX).db"
  stash="$(mktemp -d)"
  trap 'rm -rf "$stash" "$sqlite_file"' EXIT

  echo ">> Postgres pass ($pg_url)"
  DATABASE_URL="$pg_url" sqlx migrate run --source ./migrations/postgres
  DATABASE_URL="$pg_url" SQLX_OFFLINE=false \
    cargo sqlx prepare -- --no-default-features --features postgres --lib
  # Stash the Postgres entries before the SQLite pass overwrites `.sqlx/`.
  cp .sqlx/*.json "$stash/"

  echo ">> SQLite pass"
  DATABASE_URL="sqlite://${sqlite_file}" sqlx database create
  DATABASE_URL="sqlite://${sqlite_file}" sqlx migrate run --source ./migrations/sqlite
  DATABASE_URL="sqlite://${sqlite_file}" SQLX_OFFLINE=false \
    cargo sqlx prepare -- --no-default-features --features sqlite --lib

  echo ">> Union: fold the Postgres entries back in"
  cp "$stash"/*.json .sqlx/

  echo ">> Done: $(ls .sqlx/*.json | wc -l | tr -d ' ') entries" \
       "(SQLite $(grep -l '"SQLite"' .sqlx/*.json | wc -l | tr -d ' ')," \
       "PostgreSQL $(grep -l '"PostgreSQL"' .sqlx/*.json | wc -l | tr -d ' '))"

# Spin up a throwaway Postgres in Docker and run the olai-store Postgres
# conformance battery against it. Mirrors the `postgres` CI job locally.
test-pg PG_PORT="5433":
  #!/usr/bin/env bash
  set -euo pipefail
  name=olai-store-pg-test
  user=postgres pass=postgres db=olai_store
  docker rm -f "$name" >/dev/null 2>&1 || true
  docker run -d --name "$name" \
    -e POSTGRES_USER="$user" -e POSTGRES_PASSWORD="$pass" -e POSTGRES_DB="$db" \
    -p {{ PG_PORT }}:5432 postgres:16 >/dev/null
  trap 'docker rm -f "$name" >/dev/null 2>&1 || true' EXIT
  echo ">> waiting for postgres..."
  for _ in $(seq 1 30); do
    docker exec "$name" pg_isready -U "$user" -d "$db" >/dev/null 2>&1 && break
    sleep 1
  done
  export DATABASE_URL_PG="postgres://${user}:${pass}@localhost:{{ PG_PORT }}/${db}"
  SQLX_OFFLINE=true cargo test --locked --lib -p olai-store --features postgres

# Run the olai-stack-state tests with the shared tables on a throwaway Postgres too (each
# test in a schema of its own). Mirrors the `postgres` CI job's stack-state step.
test-state-pg PG_PORT="5435":
  #!/usr/bin/env bash
  set -euo pipefail
  name=olai-stack-state-pg-test
  user=postgres pass=postgres db=trestle_state
  docker rm -f "$name" >/dev/null 2>&1 || true
  docker run -d --name "$name" \
    -e POSTGRES_USER="$user" -e POSTGRES_PASSWORD="$pass" -e POSTGRES_DB="$db" \
    -p {{ PG_PORT }}:5432 postgres:16 >/dev/null
  trap 'docker rm -f "$name" >/dev/null 2>&1 || true' EXIT
  echo ">> waiting for postgres..."
  for _ in $(seq 1 30); do
    docker exec "$name" pg_isready -U "$user" -d "$db" >/dev/null 2>&1 && break
    sleep 1
  done
  export DATABASE_URL_PG="postgres://${user}:${pass}@localhost:{{ PG_PORT }}/${db}"
  cargo test --locked -p olai-stack-state --features postgres
  cargo test --locked -p olai-trestle --features test-engine --test team_state_cli

# Run the olai-auth Postgres tests (authz migrations, API keys, grants, Neon Auth user status) against a throwaway Postgres container.
test-auth-pg PG_PORT="5434":
  #!/usr/bin/env bash
  set -euo pipefail
  name=olai-auth-pg-test
  user=postgres pass=postgres db=olai_auth
  docker rm -f "$name" >/dev/null 2>&1 || true
  docker run -d --name "$name" \
    -e POSTGRES_USER="$user" -e POSTGRES_PASSWORD="$pass" -e POSTGRES_DB="$db" \
    -p {{ PG_PORT }}:5432 postgres:16 >/dev/null
  trap 'docker rm -f "$name" >/dev/null 2>&1 || true' EXIT
  echo ">> waiting for postgres..."
  for _ in $(seq 1 30); do
    docker exec "$name" pg_isready -U "$user" -d "$db" >/dev/null 2>&1 && break
    sleep 1
  done
  export DATABASE_URL_PG="postgres://${user}:${pass}@localhost:{{ PG_PORT }}/${db}"
  cargo test --locked -p olai-auth --features postgres --test postgres --test neon_user_status -- --nocapture

# Regenerate the Homebrew formula for an existing `olai-trestle-v*` release and
# print it (does not push). Downloads the `.sha256` sidecars from that release
# and renders `Formula/trestle.rb` via scripts/gen-homebrew-formula.sh — the same
# path the `bump-homebrew` CI job takes. Useful for eyeballing / `brew style`ing
# the formula locally before cutting a release. Needs `gh` authenticated.
#   just homebrew-formula olai-trestle-v0.0.5
homebrew-formula TAG:
  #!/usr/bin/env bash
  set -euo pipefail
  repo=open-lakehouse/trestle
  version="${TAG#olai-trestle-v}"
  d="$(mktemp -d)"
  trap 'rm -rf "$d"' EXIT
  echo ">> downloading checksums for {{ TAG }}" >&2
  gh release download "{{ TAG }}" --repo "$repo" --dir "$d" --pattern '*.sha256'
  scripts/gen-homebrew-formula.sh \
    --tool trestle --crate olai-trestle --version "$version" \
    --repo "$repo" --tag-prefix olai-trestle-v \
    --desc "Unified CLI for proto-driven code generation and full-project scaffolding" \
    --homepage https://github.com/open-lakehouse/trestle \
    --checksums-dir "$d"

# Run the trestle tool with the given arguments.
tr *args:
  cargo run --bin trestle {{ args }}

# ---------------------------------------------------------------------------
# trestle env scenario fixtures (see test/README.md)
# ---------------------------------------------------------------------------

# List curated scenario names under test/scenarios/.
env-scenarios:
  #!/usr/bin/env bash
  set -euo pipefail
  for d in test/scenarios/*/; do
    basename "$d"
  done

# Render a scenario manifest into scratch/env/<name>/.
env-render SCENARIO:
  #!/usr/bin/env bash
  set -euo pipefail
  src="test/scenarios/{{ SCENARIO }}/env.toml"
  dst="scratch/env/{{ SCENARIO }}"
  [[ -f "$src" ]] || { echo "unknown scenario: {{ SCENARIO }} (expected $src)" >&2; exit 1; }
  mkdir -p "$dst"
  cp "$src" "$dst/env.toml"
  # Scenario secrets for hosted resources (placeholders), when the scenario has any.
  secrets="test/scenarios/{{ SCENARIO }}/secrets.env"
  if [[ -f "$secrets" ]]; then cp "$secrets" "$dst/secrets.env"; fi
  # The release manifest of the Neon Functions' release, when the scenario pins one.
  release="test/scenarios/{{ SCENARIO }}/neon-manifest.json"
  if [[ -f "$release" ]]; then cp "$release" "$dst/neon-manifest.json"; fi
  # The module manifests the scenario's `[catalog] manifests` lists, kept beside env.toml.
  for manifest in test/scenarios/{{ SCENARIO }}/*.module.yaml; do
    if [[ -f "$manifest" ]]; then cp "$manifest" "$dst/"; fi
  done
  cargo run --bin trestle -- env render "$dst" --force

# Validate rendered compose syntax for a scenario.
env-validate SCENARIO:
  #!/usr/bin/env bash
  set -euo pipefail
  dir="scratch/env/{{ SCENARIO }}"
  [[ -f "$dir/compose.yaml" ]] || { echo "run \`just env-render {{ SCENARIO }}\` first" >&2; exit 1; }
  docker compose -f "$dir/compose.yaml" --project-directory "$dir" config >/dev/null
  echo ">> compose config OK for {{ SCENARIO }}"

# Start a rendered scenario and wait for healthchecks.
env-up SCENARIO:
  #!/usr/bin/env bash
  set -euo pipefail
  dir="scratch/env/{{ SCENARIO }}"
  [[ -f "$dir/compose.yaml" ]] || { echo "run \`just env-render {{ SCENARIO }}\` first" >&2; exit 1; }
  docker compose -f "$dir/compose.yaml" --project-directory "$dir" up -d --wait

# Tear down a running scenario.
env-down SCENARIO:
  #!/usr/bin/env bash
  set -euo pipefail
  dir="scratch/env/{{ SCENARIO }}"
  [[ -f "$dir/compose.yaml" ]] || { echo "nothing to tear down for {{ SCENARIO }}" >&2; exit 0; }
  docker compose -f "$dir/compose.yaml" --project-directory "$dir" down -v

# Check UC S3 credential vending against a running scenario with unity-catalog + rustfs.
env-smoke-s3:
  AWS_ENDPOINT_URL=http://localhost:9100 AWS_ALLOW_HTTP=true uv run test/smoke/uc_s3_vending.py

# Re-render every scenario and refresh test/expected/ golden fixtures.
env-golden-refresh:
  #!/usr/bin/env bash
  set -euo pipefail
  for scenario in test/scenarios/*/; do
    name="$(basename "$scenario")"
    echo ">> rendering $name"
    # Wipe scratch first so relocated/removed artifacts (and preserved operator files)
    # cannot linger from a prior layout and pollute the goldens.
    rm -rf "scratch/env/$name"
    just env-render "$name"
    rm -rf "test/expected/$name"
    mkdir -p "test/expected/$name"
    # Copy only reviewable artifacts. Runtime data, env files, and Compose secret sources
    # are generated and tested in tempdirs but never committed.
    rsync -a \
      --exclude='.data' \
      --exclude='.env' \
      --exclude='.env/' \
      --exclude='secrets/' \
      --exclude='secrets.env' \
      --exclude='launch.env' \
      --exclude='plan.json' \
      --exclude='neon-manifest.json' \
      "scratch/env/$name/" "test/expected/$name/"
  done
  echo ">> golden fixtures refreshed under test/expected/"

# ---------------------------------------------------------------------------
# Web: the environment-editor UI (node/) + its wasm planner (crates/stack-topology-wasm)
# ---------------------------------------------------------------------------

# The wasm-bindgen crate is pinned to `=0.2.126` in the workspace Cargo.toml; the
# installed CLI must match exactly (the ABI schema is version-bound). Bump both
# together if you change it.
WASM_BINDGEN_VERSION := "0.2.126"

# One-time toolchain setup for building the wasm planner.
setup-wasm:
  rustup target add wasm32-unknown-unknown
  cargo install -f wasm-bindgen-cli --version {{ WASM_BINDGEN_VERSION }}

# Build the wasm planner and emit the JS/wasm/.d.ts into node/stack-wasm/pkg/
# (gitignored). Uses `--target web`, which the app consumes via a bare-specifier
# Vite alias — no vite-plugin-wasm needed.
build-stack-wasm:
  cargo build -p stack-topology-wasm --target wasm32-unknown-unknown --release
  wasm-bindgen --target web \
    --out-dir node/stack-wasm/pkg \
    target/wasm32-unknown-unknown/release/stack_topology_wasm.wasm

# The wasm bindings, under node, must give what the native planner recorded in
# crates/stack-topology-wasm/tests/fixtures/editor.json (`BLESS=1 cargo test -p
# stack-topology-wasm --test editor_fixture` re-records it). Needs `just setup-wasm`.
# Run the planner parity test (wasm vs native)
test-stack-wasm:
  CARGO_TARGET_WASM32_UNKNOWN_UNKNOWN_RUNNER=wasm-bindgen-test-runner \
    cargo test -p stack-topology-wasm --target wasm32-unknown-unknown

# Install the node workspace dependencies (Bun).
ui-install:
  cd node && bun install

# Run the demo app against the FIXTURE planner (no wasm build needed) — the
# fastest way to iterate on the UI.
ui-dev:
  cd node && bun run dev

# Build the wasm planner, then run the demo app against the REAL in-browser
# planner (live catalog → plan → render).
ui-dev-wasm: build-stack-wasm
  cd node && VITE_ENABLE_WASM=true bun run dev

# Production build of the demo app against the real wasm planner.
ui-build-wasm: build-stack-wasm
  cd node && VITE_ENABLE_WASM=true bun run build

# Lint + typecheck the whole node workspace (Biome + tsc).
ui-check:
  cd node && bun run lint && bun run typecheck
