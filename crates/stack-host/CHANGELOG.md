# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.0.8](https://github.com/open-lakehouse/trestle/compare/olai-stack-host-v0.0.7...olai-stack-host-v0.0.8) - 2026-12-22

### Fixed

- *(trestle)* doctor hints per tool and one tool lookup (#616)

## [0.0.4](https://github.com/open-lakehouse/trestle/compare/olai-stack-host-v0.0.3...olai-stack-host-v0.0.4) - 2026-12-14

### Added

- [**breaking**] S3-compatible UC storage without the STS shim (#582)
- start progress events (#576)

### Fixed

- need a keychain only for secrets nothing sets (#583)
- models choice moves its vars with the knob (#574)

## [0.0.3](https://github.com/open-lakehouse/trestle/compare/olai-stack-host-v0.0.2...olai-stack-host-v0.0.3) - 2026-12-07

### Added

- [**breaking**] no default web origin (#568)
- [**breaking**] one Host API with a builder, one error and specta types (#567)
- variables and the effective view behind Host (#563)
- the environment editor's state and planner behind Host (#562)
- one release client (#561)
- [**breaking**] the service directory and proxy behind Host (#555)
- run environments on a kube context (#547)
- trestle env models (#544)
- the Models choice behind Host (#543)
- the instance runner behind Host (#540)
- Neon binding behind Host (#537)
- trestle doctor (#534)
- toolchain doctor, Databricks profiles and token endpoint (#533)

## [0.0.2](https://github.com/open-lakehouse/trestle/compare/olai-stack-host-v0.0.1...olai-stack-host-v0.0.2) - 2026-12-05

### Added

- @default branches and release-optional secrets (#528)
- optionalSecrets, schema owners and @default (#526)

## [0.0.1](https://github.com/open-lakehouse/trestle/releases/tag/olai-stack-host-v0.0.1) - 2026-12-04

### Added

- the deploy engine (#520)
- add the environment host crate (#518)
