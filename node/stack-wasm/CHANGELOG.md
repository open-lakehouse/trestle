# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.0.16](https://github.com/open-lakehouse/trestle/compare/stack-wasm-v0.0.15...stack-wasm-v0.0.16) - 2026-12-18

### Added

- [**breaking**] sign in with Authelia over OpenID Connect (#612)
- use olai-pdp as the gateway's and Unity Catalog's policy engine (#608)
- [**breaking**] let Unity Catalog ask the policy engine (#605)

### Fixed

- draw clients reaching hosted services directly (#603)

## [0.0.15](https://github.com/open-lakehouse/trestle/compare/stack-wasm-v0.0.14...stack-wasm-v0.0.15) - 2026-12-17

### Added

- add the vast hosted object store (#595)

## [0.0.14](https://github.com/open-lakehouse/trestle/compare/stack-wasm-v0.0.13...stack-wasm-v0.0.14) - 2026-12-14

### Added

- [**breaking**] S3-compatible UC storage without the STS shim (#582)
- [**breaking**] target Unity Catalog 0.8 with a schema-upgrade step (#581)

## [0.0.13](https://github.com/open-lakehouse/trestle/compare/stack-wasm-v0.0.12...stack-wasm-v0.0.13) - 2026-12-07

### Added

- [**breaking**] no default web origin (#568)
- the environment editor's planner, shared with the wasm planner (#559)

## [0.0.12](https://github.com/open-lakehouse/trestle/compare/stack-wasm-v0.0.11...stack-wasm-v0.0.12) - 2026-12-04

### Added

- [**breaking**] own the distribution manifest and deploy config (#517)
- [**breaking**] pin neon-hybrid to v0.0.7, check function requires (#504)

## [0.0.11](https://github.com/open-lakehouse/trestle/compare/stack-wasm-v0.0.10...stack-wasm-v0.0.11) - 2026-12-01

### Added

- the Databricks site and asset bundles (#501)
- sites in the plan (#500)
- render a Neon deploy repo for Neon-hosted modules (#494)
- add the olai-pdp policy module (#488)

## [0.0.10](https://github.com/open-lakehouse/trestle/compare/stack-wasm-v0.0.9...stack-wasm-v0.0.10) - 2026-11-22

### Added

- Omnigent MCP registry from egress routes (#452)
- [**breaking**] egress gateway with injected credentials (#446)
- Neon and Databricks groups in the environment graph (#443)

## [0.0.9](https://github.com/open-lakehouse/trestle/compare/stack-wasm-v0.0.8...stack-wasm-v0.0.9) - 2026-11-21

### Added

- [**breaking**] configure platform features and per-service integrations (#432)

### Fixed

- keep AI Gateway endpoints traced, say where traces go (#430)

## [0.0.8](https://github.com/open-lakehouse/trestle/compare/stack-wasm-v0.0.7...stack-wasm-v0.0.8) - 2026-11-18

### Fixed

- [**breaking**] draw Omnigent's MCP edge and let PuppyGraph use any Unity Catalog (#406)

## [0.0.7](https://github.com/open-lakehouse/trestle/compare/stack-wasm-v0.0.6...stack-wasm-v0.0.7) - 2026-11-17

### Added

- [**breaking**] Omnigent without MLflow (#403)
- [**breaking**] MLflow AI Gateway upstreams (#400)
- refresh the default images (#399)

## [0.0.6](https://github.com/open-lakehouse/trestle/compare/stack-wasm-v0.0.5...stack-wasm-v0.0.6) - 2026-11-16

### Fixed

- probe uc-mcp's health (#388)

## [0.0.5](https://github.com/open-lakehouse/trestle/compare/stack-wasm-v0.0.4...stack-wasm-v0.0.5) - 2026-11-16

### Added

- uc-mcp module (#386)

## [0.0.4](https://github.com/open-lakehouse/trestle/compare/stack-wasm-v0.0.3...stack-wasm-v0.0.4) - 2026-11-10

### Fixed

- let MLflow accept an instance's *.localhost name (#353)

## [0.0.3](https://github.com/open-lakehouse/trestle/compare/stack-wasm-v0.0.2...stack-wasm-v0.0.3) - 2026-11-09

### Changed

- [**breaking**] split unity-catalog into unity-catalog-oss and -rs (#343)
- find Unity Catalog by the API it serves (#341)

## [0.0.2](https://github.com/open-lakehouse/trestle/compare/stack-wasm-v0.0.1...stack-wasm-v0.0.2) - 2026-11-06

### Added

- [**breaking**] bump default images to Unity Catalog 0.7 and Postgres 18 (#318)
