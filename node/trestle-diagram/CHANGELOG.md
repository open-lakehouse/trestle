# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.16.6](https://github.com/open-lakehouse/trestle/compare/trestle-diagram-v0.16.5...trestle-diagram-v0.16.6) - 2026-12-18

### Added

- turn policy on without the gateway or identity (#607)
- [**breaking**] sign in with Authelia over OpenID Connect (#612)
- use olai-pdp as the gateway's and Unity Catalog's policy engine (#608)
- [**breaking**] let Unity Catalog ask the policy engine (#605)

### Fixed

- take the gateway URL's secure host from the plan (#613)
- draw clients reaching hosted services directly (#603)

## [0.16.5](https://github.com/open-lakehouse/trestle/compare/trestle-diagram-v0.16.4...trestle-diagram-v0.16.5) - 2026-12-17

### Added

- add the vast hosted object store (#595)

## [0.16.4](https://github.com/open-lakehouse/trestle/compare/trestle-diagram-v0.16.3...trestle-diagram-v0.16.4) - 2026-12-14

### Added

- [**breaking**] S3-compatible UC storage without the STS shim (#582)
- [**breaking**] target Unity Catalog 0.8 with a schema-upgrade step (#581)

## [0.16.3](https://github.com/open-lakehouse/trestle/compare/trestle-diagram-v0.16.2...trestle-diagram-v0.16.3) - 2026-12-07

### Added

- [**breaking**] no default web origin (#568)
- the environment editor's planner, shared with the wasm planner (#559)

## [0.16.2](https://github.com/open-lakehouse/trestle/compare/trestle-diagram-v0.16.1...trestle-diagram-v0.16.2) - 2026-12-04

### Added

- show Neon Auth as the identity default on Neon (#515)
- [**breaking**] own the distribution manifest and deploy config (#517)
- [**breaking**] pin neon-hybrid to v0.0.7, check function requires (#504)

## [0.16.1](https://github.com/open-lakehouse/trestle/compare/trestle-diagram-v0.16.0...trestle-diagram-v0.16.1) - 2026-12-01

### Added

- the Databricks site and asset bundles (#501)
- sites in the plan (#500)
- render a Neon deploy repo for Neon-hosted modules (#494)
- add the olai-pdp policy module (#488)

## [0.16.0](https://github.com/open-lakehouse/trestle/compare/trestle-diagram-v0.15.1...trestle-diagram-v0.16.0) - 2026-11-22

### Added

- [**breaking**] egress gateway with injected credentials (#446)
- cloud display names and authenticated outside edges (#444)
- Omnigent MCP registry from egress routes (#452)
- Neon and Databricks groups in the environment graph (#443)

## [0.15.1](https://github.com/open-lakehouse/trestle/compare/trestle-diagram-v0.15.0...trestle-diagram-v0.15.1) - 2026-11-22

### Fixed

- close the ⋯ menus at once (#439)

## [0.15.0](https://github.com/open-lakehouse/trestle/compare/trestle-diagram-v0.14.1...trestle-diagram-v0.15.0) - 2026-11-22

### Added

- [**breaking**] run actions, hover cards and a split Commit instead of the header (#437)

## [0.14.1](https://github.com/open-lakehouse/trestle/compare/trestle-diagram-v0.14.0...trestle-diagram-v0.14.1) - 2026-11-22

### Added

- add an editor store and clickable header details (#435)

## [0.14.0](https://github.com/open-lakehouse/trestle/compare/trestle-diagram-v0.13.0...trestle-diagram-v0.14.0) - 2026-11-21

### Added

- add a GitHub-style commit history component (#425)
- [**breaking**] configure platform features and per-service integrations (#432)
- [**breaking**] navigate inside the sidebar, quieter diagram, commit history (#426)

### Fixed

- keep AI Gateway endpoints traced, say where traces go (#430)

## [0.13.0](https://github.com/open-lakehouse/trestle/compare/trestle-diagram-v0.12.0...trestle-diagram-v0.13.0) - 2026-11-18

### Fixed

- [**breaking**] draw Omnigent's MCP edge and let PuppyGraph use any Unity Catalog (#406)

## [0.12.0](https://github.com/open-lakehouse/trestle/compare/trestle-diagram-v0.11.5...trestle-diagram-v0.12.0) - 2026-11-17

### Added

- [**breaking**] Omnigent without MLflow (#403)
- [**breaking**] MLflow AI Gateway upstreams (#400)
- refresh the default images (#399)

## [0.11.5](https://github.com/open-lakehouse/trestle/compare/trestle-diagram-v0.11.4...trestle-diagram-v0.11.5) - 2026-11-16

### Fixed

- probe uc-mcp's health (#388)

## [0.11.4](https://github.com/open-lakehouse/trestle/compare/trestle-diagram-v0.11.3...trestle-diagram-v0.11.4) - 2026-11-16

### Added

- uc-mcp module (#386)

## [0.11.3](https://github.com/open-lakehouse/trestle/compare/trestle-diagram-v0.11.2...trestle-diagram-v0.11.3) - 2026-11-10

### Added

- several host panels in the bottom panel (#360)

## [0.11.2](https://github.com/open-lakehouse/trestle/compare/trestle-diagram-v0.11.1...trestle-diagram-v0.11.2) - 2026-11-10

### Fixed

- adopt renamed module ids, keep diffs on plan failure (#356)
- let MLflow accept an instance's *.localhost name (#353)

## [0.11.1](https://github.com/open-lakehouse/trestle/compare/trestle-diagram-v0.11.0...trestle-diagram-v0.11.1) - 2026-11-10

### Added

- workbench views, environment header details, viewer seams (#352)

## [0.11.0](https://github.com/open-lakehouse/trestle/compare/trestle-diagram-v0.10.1...trestle-diagram-v0.11.0) - 2026-11-09

### Added

- pick a component's implementation and where it runs (#344)

### Changed

- [**breaking**] split unity-catalog into unity-catalog-oss and -rs (#343)
- find Unity Catalog by the API it serves (#341)

## [0.10.1](https://github.com/open-lakehouse/trestle/compare/trestle-diagram-v0.10.0...trestle-diagram-v0.10.1) - 2026-11-08

### Added

- run a service module as a Neon Function from the inspector (#331)

## [0.10.0](https://github.com/open-lakehouse/trestle/compare/trestle-diagram-v0.9.0...trestle-diagram-v0.10.0) - 2026-11-07

### Added

- [**breaking**] activity-bar actions, and no Modules view (#328)

## [0.9.0](https://github.com/open-lakehouse/trestle/compare/trestle-diagram-v0.8.0...trestle-diagram-v0.9.0) - 2026-11-07

### Added

- [**breaking**] command registry, ⌘K palette and Add module… (#325)
- host contributions for side views, status, actions and tabs (#324)

## [0.8.0](https://github.com/open-lakehouse/trestle/compare/trestle-diagram-v0.7.1...trestle-diagram-v0.8.0) - 2026-11-06

### Added

- [**breaking**] bump default images to Unity Catalog 0.7 and Postgres 18 (#318)

### Fixed

- confirm environment removal in-app, not with window.confirm (#319)

## [0.7.1](https://github.com/open-lakehouse/trestle/compare/trestle-diagram-v0.7.0...trestle-diagram-v0.7.1) - 2026-11-03

### Added

- revision-aware WorkspaceStore and publish the editor (#303)
- add @open-lakehouse/host, the shared UI host contract (#302)
- publish the canonical @open-lakehouse/ui-kit (#301)

## [0.7.0](https://github.com/open-lakehouse/trestle/compare/trestle-diagram-v0.6.0...trestle-diagram-v0.7.0) - 2026-11-03

### Added

- [**breaking**] Neon-hosted placement for services and backing resources (#297)

## [0.6.0](https://github.com/open-lakehouse/trestle/compare/trestle-diagram-v0.5.4...trestle-diagram-v0.6.0) - 2026-11-02

### Added

- [**breaking**] split runtime placement from the environment manifest (#284)

## [0.5.4](https://github.com/open-lakehouse/trestle/compare/trestle-diagram-v0.5.3...trestle-diagram-v0.5.4) - 2026-11-01

### Fixed

- surface catalog and layout errors, remove type escapes (#255)

## [0.5.3](https://github.com/open-lakehouse/trestle/compare/trestle-diagram-v0.5.2...trestle-diagram-v0.5.3) - 2026-10-26

### Added

- IDE-style workspace shell with a pluggable workspace store (#170)

## [0.5.2](https://github.com/open-lakehouse/trestle/compare/trestle-diagram-v0.5.1...trestle-diagram-v0.5.2) - 2026-10-25

### Added

- stack lateral partners next to each other in their column (#166)
- route service-to-service edges vertically between peers (#164)

## [0.5.1](https://github.com/open-lakehouse/trestle/compare/trestle-diagram-v0.5.0...trestle-diagram-v0.5.1) - 2026-10-25

### Fixed

- MLflow 3 versioned APIs, proxied artifacts, and the MLflow → Unity Catalog edge (#163)
- keep the expanded diagram open when closing a node's files (#162)

## [0.5.0](https://github.com/open-lakehouse/trestle/compare/trestle-diagram-v0.4.0...trestle-diagram-v0.5.0) - 2026-10-23

### Added

- export environment diagrams as Mermaid for Markdown (#157)
- download the configured environment as a zip with fresh credentials (#156)
- export each deploy step's commands and the shell setup (#154)

### Changed

- [**breaking**] name the Unity Catalog module's model unityCatalogServer (#158)

## [0.4.0](https://github.com/open-lakehouse/trestle/compare/trestle-diagram-v0.3.0...trestle-diagram-v0.4.0) - 2026-10-18

### Added

- [**breaking**] deployment steps README with vendor setup for hosted Postgres and storage (#152)

## [0.3.0](https://github.com/open-lakehouse/trestle/compare/trestle-diagram-v0.2.0...trestle-diagram-v0.3.0) - 2026-10-17

### Added

- [**breaking**] per-node config files modal with highlighting; Authelia users.yml beside a README (#151)
- let hosts add trailing content to a diagram node's header (#149)

## [0.2.0](https://github.com/open-lakehouse/trestle/compare/trestle-diagram-v0.1.2...trestle-diagram-v0.2.0) - 2026-10-17

### Added

- [**breaking**] optional gateway with a direct-ports mode (#147)
- let hosts render a diagram node's name and role lines (#148)
- model refs, shared projection, and plan.json export (#142)
- Rivers orchestration module with gated dedicated listeners (#141)
- [**breaking**] hosted provider modules replace external marking; one provider per role (#136)

### Fixed

- docs aws-sim parity — Envoy 1.38, sts-shim init, bucket region header, publish_admin and bucket knobs (#144)

## [0.1.2](https://github.com/open-lakehouse/trestle/compare/trestle-diagram-v0.1.1...trestle-diagram-v0.1.2) - 2026-10-15

### Added

- PuppyGraph graph queries over Unity Catalog (#133)

### Changed

- name modules by product; drop databricks-emulator-env (#135)

## [0.1.1](https://github.com/open-lakehouse/trestle/compare/trestle-diagram-v0.1.0...trestle-diagram-v0.1.1) - 2026-10-14

### Added

- hosted marimo editor for the Python client workspace (#131)
