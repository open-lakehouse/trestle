# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.0.38](https://github.com/open-lakehouse/trestle/compare/olai-stack-topology-v0.0.37...olai-stack-topology-v0.0.38) - 2026-12-22

### Added

- set Omnigent's release features (#617)
- [**breaking**] sign in with Authelia over OpenID Connect (#612)
- use olai-pdp as the gateway's and Unity Catalog's policy engine (#608)
- [**breaking**] let Unity Catalog ask the policy engine (#605)

### Fixed

- map host.docker.internal on Linux engines (#619)
- draw clients reaching hosted services directly (#603)

## [0.0.37](https://github.com/open-lakehouse/trestle/compare/olai-stack-topology-v0.0.36...olai-stack-topology-v0.0.37) - 2026-12-17

### Added

- ship and guide rendered environments without the CLI (#601)

## [0.0.36](https://github.com/open-lakehouse/trestle/compare/olai-stack-topology-v0.0.35...olai-stack-topology-v0.0.36) - 2026-12-17

### Added

- add the minio-aistor in-stack object store (#596)
- add the vast hosted object store (#595)
- register hosted S3-compatible stores in Unity Catalog (#594)

### Fixed

- keep Omnigent's database password out of its URI (#587)

## [0.0.35](https://github.com/open-lakehouse/trestle/compare/olai-stack-topology-v0.0.34...olai-stack-topology-v0.0.35) - 2026-12-14

### Fixed

- [**breaking**] UC 0.8 follow-ups for S3-compatible RustFS (#585)

## [0.0.34](https://github.com/open-lakehouse/trestle/compare/olai-stack-topology-v0.0.33...olai-stack-topology-v0.0.34) - 2026-12-14

### Added

- [**breaking**] S3-compatible UC storage without the STS shim (#582)
- [**breaking**] target Unity Catalog 0.8 with a schema-upgrade step (#581)

## [0.0.33](https://github.com/open-lakehouse/trestle/compare/olai-stack-topology-v0.0.32...olai-stack-topology-v0.0.33) - 2026-12-07

### Added

- [**breaking**] no default web origin (#568)
- [**breaking**] no default release repository (#560)
- the environment editor's planner, shared with the wasm planner (#559)
- the origin of each gateway listener per vantage (#554)
- a Kubernetes deploy target (#546)

## [0.0.32](https://github.com/open-lakehouse/trestle/compare/olai-stack-topology-v0.0.31...olai-stack-topology-v0.0.32) - 2026-12-05

### Added

- optionalSecrets, schema owners and @default (#526)

## [0.0.31](https://github.com/open-lakehouse/trestle/compare/olai-stack-topology-v0.0.30...olai-stack-topology-v0.0.31) - 2026-12-04

### Added

- [**breaking**] refuse a Neon Function that doesn't authenticate its callers (#525)
- [**breaking**] release auth and callers, one deploy-repo template (#519)
- [**breaking**] own the distribution manifest and deploy config (#517)
- [**breaking**] sign in with Neon Auth on Neon (neon-auth) (#514)
- [**breaking**] pin neon-hybrid to v0.0.7, check function requires (#504)

## [0.0.30](https://github.com/open-lakehouse/trestle/compare/olai-stack-topology-v0.0.29...olai-stack-topology-v0.0.30) - 2026-12-01

### Added

- the Databricks site and asset bundles (#501)
- sites in the plan (#500)
- render a Neon deploy repo for Neon-hosted modules (#494)
- add the olai-pdp policy module (#488)
- reject unreachable edges from function-hosted modules (#487)

### Documentation

- fix broken intra-doc links (#490)

## [0.0.29](https://github.com/open-lakehouse/trestle/compare/olai-stack-topology-v0.0.28...olai-stack-topology-v0.0.29) - 2026-11-25

### Added

- unity-catalog-rs seals through the key service (#479)

### Fixed

- pin the secret server image at 0.0.4 (#478)

## [0.0.28](https://github.com/open-lakehouse/trestle/compare/olai-stack-topology-v0.0.27...olai-stack-topology-v0.0.28) - 2026-11-25

### Added

- let the secret server take its values from a host source (#474)
- let modules seal under keys the secret server holds (#467)

### Fixed

- pin the secret server image at 0.0.3 (#466)

## [0.0.27](https://github.com/open-lakehouse/trestle/compare/olai-stack-topology-v0.0.26...olai-stack-topology-v0.0.27) - 2026-11-24

### Fixed

- pin the secret server image at 0.0.2 (#459)

## [0.0.26](https://github.com/open-lakehouse/trestle/compare/olai-stack-topology-v0.0.25...olai-stack-topology-v0.0.26) - 2026-11-22

### Added

- module-declared SDS secrets on the secret server (#456)

## [0.0.25](https://github.com/open-lakehouse/trestle/compare/olai-stack-topology-v0.0.24...olai-stack-topology-v0.0.25) - 2026-11-22

### Added

- Omnigent MCP registry from egress routes (#452)
- [**breaking**] egress gateway with injected credentials (#446)
- Neon and Databricks groups in the environment graph (#443)

### Fixed

- pin the secret server image at 0.0.1 (#448)

## [0.0.24](https://github.com/open-lakehouse/trestle/compare/olai-stack-topology-v0.0.23...olai-stack-topology-v0.0.24) - 2026-11-21

### Added

- [**breaking**] configure platform features and per-service integrations (#432)
- [**breaking**] model identity, policy and observability as platform features (#431)

### Fixed

- keep AI Gateway endpoints traced, say where traces go (#430)

## [0.0.23](https://github.com/open-lakehouse/trestle/compare/olai-stack-topology-v0.0.22...olai-stack-topology-v0.0.23) - 2026-11-18

### Fixed

- point PuppyGraph and uc-mcp at a UC function (#410)
- trust *.localhost origins in Omnigent's local mode (#409)
- [**breaking**] draw Omnigent's MCP edge and let PuppyGraph use any Unity Catalog (#406)

## [0.0.22](https://github.com/open-lakehouse/trestle/compare/olai-stack-topology-v0.0.21...olai-stack-topology-v0.0.22) - 2026-11-17

### Added

- [**breaking**] Omnigent without MLflow (#403)
- [**breaking**] MLflow AI Gateway upstreams (#400)
- refresh the default images (#399)

## [0.0.21](https://github.com/open-lakehouse/trestle/compare/olai-stack-topology-v0.0.20...olai-stack-topology-v0.0.21) - 2026-11-16

### Fixed

- probe uc-mcp's health (#388)

## [0.0.20](https://github.com/open-lakehouse/trestle/compare/olai-stack-topology-v0.0.19...olai-stack-topology-v0.0.20) - 2026-11-16

### Added

- uc-mcp module (#386)

## [0.0.19](https://github.com/open-lakehouse/trestle/compare/olai-stack-topology-v0.0.18...olai-stack-topology-v0.0.19) - 2026-11-10

### Fixed

- name unresolved function URLs in envoy.yaml (#355)
- migrate selections without losing edits (#354)
- let MLflow accept an instance's *.localhost name (#353)

## [0.0.18](https://github.com/open-lakehouse/trestle/compare/olai-stack-topology-v0.0.17...olai-stack-topology-v0.0.18) - 2026-11-10

### Added

- health-check envoy, opa and jaeger (#349)

## [0.0.17](https://github.com/open-lakehouse/trestle/compare/olai-stack-topology-v0.0.16...olai-stack-topology-v0.0.17) - 2026-11-09

### Added

- [**breaking**] front Neon Functions at the gateway, draw their database (#347)

## [0.0.16](https://github.com/open-lakehouse/trestle/compare/olai-stack-topology-v0.0.15...olai-stack-topology-v0.0.16) - 2026-11-09

### Added

- run mangrove's Unity Catalog as unity-catalog-rs (#342)

### Changed

- [**breaking**] split unity-catalog into unity-catalog-oss and -rs (#343)
- find Unity Catalog by the API it serves (#341)

## [0.0.15](https://github.com/open-lakehouse/trestle/compare/olai-stack-topology-v0.0.14...olai-stack-topology-v0.0.15) - 2026-11-06

### Added

- [**breaking**] bump default images to Unity Catalog 0.7 and Postgres 18 (#318)

## [0.0.14](https://github.com/open-lakehouse/trestle/compare/olai-stack-topology-v0.0.13...olai-stack-topology-v0.0.14) - 2026-11-03

### Added

- [**breaking**] Neon-hosted placement for services and backing resources (#297)

## [0.0.13](https://github.com/open-lakehouse/trestle/compare/olai-stack-topology-v0.0.12...olai-stack-topology-v0.0.13) - 2026-11-02

### Added

- render without credentials on disk (#288)
- [**breaking**] split runtime placement from the environment manifest (#284)

## [0.0.12](https://github.com/open-lakehouse/trestle/compare/olai-stack-topology-v0.0.11...olai-stack-topology-v0.0.12) - 2026-11-01

### Changed

- remove AI slop from docs, helpers and tests (#248)

### Fixed

- expect planner invariants in topology projection (#249)

## [0.0.11](https://github.com/open-lakehouse/trestle/compare/olai-stack-topology-v0.0.10...olai-stack-topology-v0.0.11) - 2026-10-26

### Added

- IDE-style workspace shell with a pluggable workspace store (#170)
- *(trestle)* trestle workspace commands for side-by-side environments (#169)
- workspace model for side-by-side environments (#168)

## [0.0.10](https://github.com/open-lakehouse/trestle/compare/olai-stack-topology-v0.0.9...olai-stack-topology-v0.0.10) - 2026-10-25

### Fixed

- MLflow 3 versioned APIs, proxied artifacts, and the MLflow → Unity Catalog edge (#163)
- make MLflow + Unity Catalog stacks start and register models from the host (#159)

## [0.0.9](https://github.com/open-lakehouse/trestle/compare/olai-stack-topology-v0.0.8...olai-stack-topology-v0.0.9) - 2026-10-23

### Added

- export environment diagrams as Mermaid for Markdown (#157)
- download the configured environment as a zip with fresh credentials (#156)
- export each deploy step's commands and the shell setup (#154)

### Changed

- [**breaking**] name the Unity Catalog module's model unityCatalogServer (#158)

## [0.0.8](https://github.com/open-lakehouse/trestle/compare/olai-stack-topology-v0.0.7...olai-stack-topology-v0.0.8) - 2026-10-18

### Added

- [**breaking**] deployment steps README with vendor setup for hosted Postgres and storage (#152)

## [0.0.7](https://github.com/open-lakehouse/trestle/compare/olai-stack-topology-v0.0.6...olai-stack-topology-v0.0.7) - 2026-10-17

### Added

- [**breaking**] per-node config files modal with highlighting; Authelia users.yml beside a README (#151)

## [0.0.6](https://github.com/open-lakehouse/trestle/compare/olai-stack-topology-v0.0.5...olai-stack-topology-v0.0.6) - 2026-10-17

### Added

- [**breaking**] optional gateway with a direct-ports mode (#147)
- add a postgres `data` knob for isolated test runs (#146)
- add a unity-catalog `writable_mounts` knob (#145)
- [**breaking**] P3b — UC knobs, DB-registered storage, inline secrets, endpoint aliases (#143)
- model refs, shared projection, and plan.json export (#142)
- Rivers orchestration module with gated dedicated listeners (#141)
- serve MLflow's model registry from Unity Catalog (#138)
- [**breaking**] hosted provider modules replace external marking; one provider per role (#136)

### Fixed

- docs aws-sim parity — Envoy 1.38, sts-shim init, bucket region header, publish_admin and bucket knobs (#144)
- let marimo install from a package-index mirror (#140)

## [0.0.5](https://github.com/open-lakehouse/trestle/compare/olai-stack-topology-v0.0.4...olai-stack-topology-v0.0.5) - 2026-10-15

### Added

- PuppyGraph graph queries over Unity Catalog (#133)

### Changed

- name modules by product; drop databricks-emulator-env (#135)

## [0.0.4](https://github.com/open-lakehouse/trestle/compare/olai-stack-topology-v0.0.3...olai-stack-topology-v0.0.4) - 2026-10-14

### Added

- hosted marimo editor for the Python client workspace (#131)
- [**breaking**] always-on gateway with sign-in and policy as gateway settings (#127)
- defaults-first quick start for `trestle env new` (#125)
- Python client workspace (uv + marimo notebooks) for trestle env (#126)
- external (cloud-provided) resources in hybrid environments (#123)
- [**breaking**] pluggable deploy targets (DeployTarget trait + Compose target) (#122)
- edit the environment on the topology canvas; databases and buckets in provider cards (#118)
- [**breaking**] Omnigent agent platform with MLflow 3.17's AI Gateway (#117)
- client env, OPA authorization, and gateway auth fixes (#115)
- [**breaking**] functional environment topology with the gateway's API surface (#114)
- [**breaking**] vend UC S3 credentials via RustFS and emulated AWS (#113)
- *(env)* harden trestle env scenarios, knobs, and Compose secrets (#110)

### Changed

- [**breaking**] split planning from rendering ahead of pluggable deploy targets (#121)

### Fixed

- serve auth-enabled stacks over HTTPS so Authelia boots (#120)
- validate resource names and prefer selected providers in the planner; Azurite containers label (#119)

## [0.0.3](https://github.com/open-lakehouse/trestle/compare/olai-stack-topology-v0.0.2...olai-stack-topology-v0.0.3) - 2026-07-14

### Added

- snake_case JSON field names for buffa models (#95)

## [0.0.2](https://github.com/open-lakehouse/trestle/compare/olai-stack-topology-v0.0.1...olai-stack-topology-v0.0.2) - 2026-06-30

### Added

- headwaters migrate init job + environment-level extra resources (#71)
- persist environment choices (EnvManifest) + layout report (#70)
- Authelia forward-auth for the gateway via ENVOY_AUTH knob (#66)
- headwaters knobs, generated config.toml + healthcheck (#64)
- add headwaters lineage module (#63)
- network-only backends + configurable gateway ports (#62)
- mount config files via compose configs: aliases (#61)
- typed connection model + credential-aware rendering (#56)
- materialized artifacts, resource demands, and provider choice (#55)
- module catalog + collision-free route planner (#54)

### Changed

- [**breaking**] ergonomic phase-oriented API + module regrouping (#69)
- [**breaking**] collapse single-variant RenderSpec to a struct (#68)
- [**breaking**] drop dead public API (#67)
- [**breaking**] make Module a trait with knob-computed topology (#65)
- unify the render engine and concretize compose wiring (#58)
- self-contained module templates + object-store gateway routing (#57)
