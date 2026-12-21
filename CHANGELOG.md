# Changelog

## Unreleased

### Added

- Add CONTRIBUTING.md (2026-12-02, `0b62f48`)
- Add SECURITY.md (2026-12-02, `3bb95a3`)
- Add docs directory (2026-12-02, `0d2fd4f`)
- Add CHANGELOG.md (2026-12-02, `65d93f2`)
- Implement check --files verifying owned files exist on disk (2026-11-29, `49c20f0`)
- Add check command for system consistency verification (2026-11-29, `3de79aa`)
- add remove command to pkg-solver CLI (2026-11-29, `16a84d7`)
- Add default repo path to pkg-solver CLI (2026-11-29, `43729a9`)
- Add `add` subcommand for package tracking (2026-11-29, `e7fa213`)
- Add search command to pkg-solver CLI (2026-11-29, `f2a537c`)
- Add why, list, and info commands to CLI (2026-11-29, `4f89b4c`)
- explain lists candidate versions via Solver::candidates_for (2026-11-28, `90b259d`)
- explain notes held packages (2026-11-28, `e82e783`)
- solve output marks held keeps (2026-11-28, `c8e527d`)
- solve --json output includes held package list (2026-11-28, `2682d01`)

### Fixed

- add shebang and exec bit to tools-sigmaos.sh (2026-11-29, `f1fcd5c`)
- correct remove --recursive to remove orphaned dependencies (2026-11-29, `7fd33c9`)

### Changed

- Update COMPONENT.toml with detailed metadata (2026-11-29, `02fe11d`)
- Initial implementation: backtracking dependency solver (2026-11-28, `234a7d2`)
