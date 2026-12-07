# @open-lakehouse/stack-wasm

The in-browser planner for the environment editor: a thin TypeScript wrapper over
the `stack-topology-wasm` Rust crate (the pure `olai-stack-topology` planner
compiled to `wasm32`). Exposes a `Planner` — `catalog()`, `plan(selection)` and
`bundle(selection, target, credentials)` (every file, for a download) —
that the `@open-lakehouse/env-editor` component consumes through its planner seam.

## Entries

- **`.`** (`index.ts`) — `createWasmPlanner()`, backed by the real wasm module. It
  imports the wasm-bindgen artifact via the bare specifier
  `"stack-topology-wasm-pkg"` (typed by `pkg.d.ts`), which the app's Vite config
  aliases to the built `pkg/` when `VITE_ENABLE_WASM=true`.
- **`./stub`** (`stub.ts`) — a fixture-backed `createWasmPlanner()` with no wasm
  dependency. **Default builds and Storybook alias the whole package here**, so a
  plain `bun install && bun run dev` works before the wasm artifact is built.
- **`./types`** (`types.ts`) — the DTO + `Planner` TypeScript types (the single
  source of truth, hand-kept in sync with `crates/stack-topology/src/projection/mod.rs`).

## Published package

`@open-lakehouse/stack-wasm` on npmjs.com and GitHub Packages carries `./types`,
`./stub` and `./fixtures`: the planner's TypeScript surface, for hosts that
implement a `Planner` themselves (the desktop's native planner) and for tests and
stories. The `.` entry (the wasm planner) resolves inside this workspace only,
because the wasm build isn't published yet.

## One planner, two builds

The wasm bindings and a native host's planner (`olai-stack-host`'s `planner`, behind
the desktop's commands) both go through `olai_stack_topology::projection::editor`,
and the bindings serialize JSON-compatibly: a map is a plain object (never a JS
`Map`), `None` is `null`. So the editor gets the same values from either. A parity
test holds them to it: `crates/stack-topology-wasm/tests/editor_fixture.rs` records
the native planner's outputs in `tests/fixtures/editor.json`, and `tests/parity.rs`
runs the same cases through the wasm bindings under node:

```bash
just test-stack-wasm                                            # the wasm half (needs `just setup-wasm`)
BLESS=1 cargo test -p stack-topology-wasm --test editor_fixture  # re-record after a planner change
```

## Building the wasm artifact

```bash
just build-stack-wasm      # cargo build --target wasm32 + wasm-bindgen --target web
VITE_ENABLE_WASM=true just ui-dev   # run the app against the real planner
```

The output lands in `pkg/` (gitignored). Fresh clones run the stub until built.

## Regenerating the fixtures

`src/fixtures.ts` is captured from the real planner so the stub and Storybook
render true output (do not hand-edit). Two ignored tests in
`crates/stack-topology/src/projection/mod.rs` print the JSON to paste back:

```bash
# FIXTURE_CATALOG, plus FIXTURE_PLAN's graph / mermaid / services / gateway
cargo test -p olai-stack-topology --lib dump_fixture_plan_json -- --ignored --nocapture
# FIXTURE_FILES (src/fixture-files.ts)
cargo test -p olai-stack-topology --lib dump_fixture_files_json -- --ignored --nocapture
```

Then run `bun run lint:fix` to normalize the pasted JSON into the repo's style.
