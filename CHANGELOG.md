# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.4.0](https://github.com/edera-dev/ocirender/compare/v0.3.0...v0.4.0) - 2026-12-22

### Added

- *(layer)* [**breaking**] limit the decompressed size of a layer
- *(cli)* add the convert-layer-squashfs subcommand
- *(layer)* write one layer as an overlayfs-ready image

### Fixed

- *(layer)* keep one record for each repeated link or whiteout
- *(layer)* move suppressed files past 64 MiB to disk
- *(layer)* share a suppressed file between its hard links
- *(layer)* write the bytes after the name of a GNU or V7 header clear
- *(layer)* keep a size record from splitting a long path
- *(layer)* write the size and path of an entry from the entry
- *(layer)* reject data after an entry that is not a file
- *(layer)* reject entries that hold no file
- *(cargo)* make repository != homepage in Cargo.toml

### Other

- *(deps)* bump step-security/harden-runner from 2.22.4 to 2.24.1
- *(deps)* bump release-plz/action from 0.5.148 to 0.5.149
- *(deps)* bump tar from 0.4.46 to 0.4.47
- *(deps)* bump tokio from 1.54.1 to 1.54.2
- *(deps)* bump serde from 1.0.229 to 1.0.230
- *(deps)* bump sha2 from 0.11.2 to 0.11.3
- use GitHub OIDC for the app token ([#104](https://github.com/edera-dev/ocirender/pull/104))
- *(deps)* bump serde_json from 1.0.154 to 1.0.157
- *(cargo)* update locked dependencies
- *(deps)* bump github actions pins
- *(cargo)* bump rust dependencies
- Scope cultivator token to contents and pull-requests ([#77](https://github.com/edera-dev/ocirender/pull/77))

## [0.3.0](https://github.com/edera-dev/ocirender/compare/v0.2.3...v0.3.0) - 2026-10-05

### Added

- [**breaking**] take any Stream of layers in the streaming conversion API
- [**breaking**] return a typed ocirender::Error instead of anyhow::Error

### Fixed

- *(overlay)* reject out-of-range and duplicate layer indices

### Other

- [**breaking**] make the library's internal modules private

## [0.2.3](https://github.com/edera-dev/ocirender/compare/v0.2.2...v0.2.3) - 2026-10-05

### Added

- *(image)* accept a bare image manifest as manifest.json
- *(ci)* add 'cargo hack check --rust-version' to checks

### Fixed

- *(overlay)* emit deferred hardlinks with their resolved target
- *(canonical)* keep link targets from GNU long-link records
- *(overlay)* expand PAX-format sparse files into regular files
- *(overlay)* emit old-GNU sparse entries as regular files
- *(canonical)* drop owner names so ownership follows uid/gid
- *(canonical)* write 100-byte hardlink paths in full
- *(canonical)* clear stale ustar prefix when re-emitting entries

### Other

- *(deps)* bump step-security/harden-runner from 2.20.0 to 2.21.1
- *(deps)* bump release-plz/action from 0.5.131 to 0.5.139
- lint test targets with clippy
- fix clippy lints in test code
- *(cargo)* update dependencies, set rust-version in Cargo.toml

## [0.2.2](https://github.com/edera-dev/ocirender/compare/v0.2.1...v0.2.2) - 2026-07-24

### Fixed

- *(squashfs)* retry mksquashfs spawn on ETXTBSY and sharpen spawn errors

### Other

- *(cargo)* update dependencies

## [0.2.1](https://github.com/edera-dev/ocirender/compare/v0.2.0...v0.2.1) - 2026-04-21

### Fixed

- *(overlay)* handle case where symlink replaces a directory

### Other
- *(cargo)* update sha2 dependency
- *(cargo)* dependency updates

## [0.2.0](https://github.com/edera-dev/ocirender/compare/v0.1.2...v0.2.0) - 2026-03-18

### Added

- *(cli)* implement registry pull/fetch support

### Fixed

- *(cli)* add doc=false for the cargo-cli bin output
- *(cli)* use better 'about' string
- *(Cargo.toml)* always optimize dependencies
- *(canonical)* don't assume PAX values are UTF-8

## [0.1.2](https://github.com/edera-dev/ocirender/compare/v0.1.1...v0.1.2) - 2026-03-14

### Fixed

- *(overlay)* handle top-level `.` directory entry
- *(squashfs)* capture stderr from squashfs in error output
- *(image)* handle docker-centric media types for manifests

### Other

- Merge pull request #4 from edera-dev/dependabot/github_actions/step-security/harden-runner-2.15.1
- *(deps)* bump step-security/harden-runner from 2.14.2 to 2.15.1

## [0.1.1](https://github.com/edera-dev/ocirender/compare/v0.1.0...v0.1.1) - 2026-03-13

### Other

- re-enable aarch64 testing
