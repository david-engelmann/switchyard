# Changelog

All notable changes to `switchyard` are recorded in this document.

## 1.0.0

First public stable release of `switchyard`, the atomic worktree, port-span, database-name, and environment orchestrator for parallel coding agents, published as `switchyard-ai` on crates.io and PyPI and as `ghcr.io/david-engelmann/switchyard` at tag `1.0.0` on GitHub Container Registry.

### Added

- Offline local repository attachment through `init --from` and `--branch` backed by validated `switchyard-config.json` state, detached `HEAD` worktree fanout, and repository hook and smudge-filter neutralisation.
- Non-destructive claim release modes through `release --keep-branch` and `release --safe`, alongside stack health auditing and orphan recovery through `doctor` and `doctor --fix`.
- Point-in-time IPv4 and IPv6 loopback host port collision probing through `--probe-ports` across both direct claims and `release` queue offers.
- Enriched `.env.switchyard` convenience variables (`SWITCHYARD_WORKTREE_ABS`, `SWITCHYARD_PORT_COUNT`, indexed `SWITCHYARD_PORT_0` through `SWITCHYARD_PORT_39`, and `SQLITE_PATH`), `SWITCHYARD_`-protected `--env-template` rendering, and SHA-256-verified symlink-safe `.worktreeinclude` file seeding.
- Quarantine-safe expiring claim leases through `--ttl` and `renew` that preserve branches, move dirty expired worktrees in place into `expired/` with zero data loss, record `expired` evidence lines in `switchyard-claims.jsonl`, serve standing waits over freed spans, and prune inspected quarantine entries via `doctor --prune-expired`.
- Async-signal-safe blocking queue waits through `claim --wait --block` and `--poll-ms`, preserving claims furnished during the final poll sleep when `SIGINT` or `SIGTERM` arrives.
- Deterministic single-line `-j` and `--json` output across all seven stack subcommands, read-only per-agent `status` inspection, `SWITCHYARD_STACK` fallback, `-V` and `--version`, shell `completions` for `bash`, `zsh`, and `fish`, and the offline pure Python 3 standard library judge at `examples/reference_judge.py`.
- Full Python binding parity across `init`, `claim`, `claim_profile`, `claim_routed`, `renew`, `release`, `release_with_report`, `status`, `doctor`, `list`, and `queue`, accompanied by PEP 561 `py.typed` and `python/switchyard/__init__.pyi` static type stubs verified at 100 percent completeness under `mypy --strict` and `pyright`.
- Multi-stage non-root `Dockerfile` with `git` runtime support, `cargo-binstall` metadata, and Unix multi-platform release automation building precompiled archives, LF-terminated `SHA256SUMS.txt`, Python `abi3` wheels, source distributions, and multi-architecture container images across Linux (`x86_64` and `aarch64`) and macOS (`arm64` and `x86_64`).

### Changed

- Migrated advisory file locking to Rust 1.89 standard library `File` locking, bounded `git` subprocess pipe reader drains against orphaned descendants, added `sync_all` crash durability to registry and config publication, and added repeatable `--judge-arg` options preserving raw operating system path bytes.
- Isolated the internal `codepoint_scan` helper into `crates/codepoint_scan` with `publish = false` and consolidated Python build configuration into root `pyproject.toml` so `cargo install switchyard-ai` installs the `switchyard` binary alone without binary collisions.
