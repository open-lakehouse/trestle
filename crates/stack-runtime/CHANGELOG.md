# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.0.28](https://github.com/open-lakehouse/trestle/compare/olai-stack-runtime-v0.0.27...olai-stack-runtime-v0.0.28) - 2026-12-17

### Added

- ship and guide rendered environments without the CLI (#601)

## [0.0.25](https://github.com/open-lakehouse/trestle/compare/olai-stack-runtime-v0.0.24...olai-stack-runtime-v0.0.25) - 2026-12-14

### Added

- report a start's steps (#575)

## [0.0.24](https://github.com/open-lakehouse/trestle/compare/olai-stack-runtime-v0.0.23...olai-stack-runtime-v0.0.24) - 2026-12-07

### Added

- run environments on a kube context (#547)

## [0.0.23](https://github.com/open-lakehouse/trestle/compare/olai-stack-runtime-v0.0.22...olai-stack-runtime-v0.0.23) - 2026-12-05

### Added

- FakeNeon with a named default branch (#527)

## [0.0.22](https://github.com/open-lakehouse/trestle/compare/olai-stack-runtime-v0.0.21...olai-stack-runtime-v0.0.22) - 2026-12-04

### Added

- [**breaking**] trestle init, deploy and secrets check (#521)
- [**breaking**] own the distribution manifest and deploy config (#517)
- [**breaking**] sign in with Neon Auth on Neon (neon-auth) (#514)
- [**breaking**] supply the branch's Neon Auth URLs when binding (#513)
- [**breaking**] pin neon-hybrid to v0.0.7, check function requires (#504)

### Fixed

- plan with the release manifest, keep function env off argv (#506)

## [0.0.21](https://github.com/open-lakehouse/trestle/compare/olai-stack-runtime-v0.0.20...olai-stack-runtime-v0.0.21) - 2026-12-01

### Added

- deploy, function env and Neon Auth on NeonControl (#493)

### Documentation

- fix broken intra-doc links across the workspace (#492)

## [0.0.20](https://github.com/open-lakehouse/trestle/compare/olai-stack-runtime-v0.0.19...olai-stack-runtime-v0.0.20) - 2026-11-25

### Added

- unity-catalog-rs seals through the key service (#479)

### Fixed

- pin the secret server image at 0.0.4 (#478)

## [0.0.19](https://github.com/open-lakehouse/trestle/compare/olai-stack-runtime-v0.0.18...olai-stack-runtime-v0.0.19) - 2026-11-25

### Added

- register host-source instances with a host secret endpoint (#475)
- keyrings for module keys, with add-only updates (#468)

## [0.0.17](https://github.com/open-lakehouse/trestle/compare/olai-stack-runtime-v0.0.16...olai-stack-runtime-v0.0.17) - 2026-11-22

### Added

- module-declared SDS secrets on the secret server (#456)

## [0.0.16](https://github.com/open-lakehouse/trestle/compare/olai-stack-runtime-v0.0.15...olai-stack-runtime-v0.0.16) - 2026-11-22

### Added

- recreate a service and scope egress secrets to the secret server (#449)

## [0.0.15](https://github.com/open-lakehouse/trestle/compare/olai-stack-runtime-v0.0.14...olai-stack-runtime-v0.0.15) - 2026-11-21

### Added

- [**breaking**] run instances of a team's shared store (#415)

## [0.0.13](https://github.com/open-lakehouse/trestle/compare/olai-stack-runtime-v0.0.12...olai-stack-runtime-v0.0.13) - 2026-11-17

### Added

- Neon AI Gateway variables and required secrets (#401)
- [**breaking**] MLflow AI Gateway upstreams (#400)

## [0.0.7](https://github.com/open-lakehouse/trestle/compare/olai-stack-runtime-v0.0.6...olai-stack-runtime-v0.0.7) - 2026-11-09

### Added

- run mangrove's Unity Catalog as unity-catalog-rs (#342)

### Changed

- [**breaking**] split unity-catalog into unity-catalog-oss and -rs (#343)

## [0.0.4](https://github.com/open-lakehouse/trestle/compare/olai-stack-runtime-v0.0.3...olai-stack-runtime-v0.0.4) - 2026-11-04

### Fixed

- re-render an instance's tree in place (#314)

## [0.0.3](https://github.com/open-lakehouse/trestle/compare/olai-stack-runtime-v0.0.2...olai-stack-runtime-v0.0.3) - 2026-11-03

### Fixed

- name the database and owner on shared Neon branches (#310)

## [0.0.2](https://github.com/open-lakehouse/trestle/compare/olai-stack-runtime-v0.0.1...olai-stack-runtime-v0.0.2) - 2026-11-03

### Added

- Neon branch source via the Neon CLI (#298)
- [**breaking**] source bindings, environment delete, revision export (#294)

## [0.0.1](https://github.com/open-lakehouse/trestle/releases/tag/olai-stack-runtime-v0.0.1) - 2026-11-02

### Added

- instances, layered environment and secret providers (#289)
- extract compose orchestration into a library crate (#285)
