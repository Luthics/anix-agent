# AGENTS.md — anix-agent (Layer 3–4 Unified Workbench & Mesh) Engineering Guide

## Architecture Boundary (Strict Layer 3–4)

* `anix-agent` is a Layer 3–4 human-facing workbench and multi-machine agent mesh built strictly on top of [Luthics/anix](https://github.com/Luthics/anix) (`anix-core` RFC v0.4.0).
* **MUST NOT** embed LLM HTTP clients, reimplement WAL writing, or bypass `anix`'s external protocols.
* **MUST** drive `anix` exclusively via POSIX subprocess contracts: `--inbox`, `--trace-fd`, `-c`/`--leaf`, `anix fork`/`fsck`/`log`, Maildir `Anix-*` envelopes, and the `--shell` wrapper chain (`anix-agent approve-wrap --ipc <sock> -- <shell>`).
* Keep the binary self-contained and static-musl friendly across Linux, macOS, and Windows.

## Workspace Layout

Root binary crate (`anix-agent`, `src/`) orchestrates 9 internal crates under `crates/`:

| Crate | Responsibility |
| :--- | :--- |
| `crates/workbench-proto` | Shared attach protocol types, `PROTOCOL_VERSION`, and build-time `APP_VERSION` injection |
| `crates/workbench-core` | Worker/session management, Tree WAL readers, pricing/models catalog, importers, platform IPC |
| `crates/workbench-client` | Attach client for talking to a local or proxied `anix-agent daemon` |
| `crates/workbench-host` | Multi-session `WorkbenchEngine`, host daemon, local Unix/named-pipe attach server |
| `crates/acp-codec` | Agent Client Protocol (ACP) JSON-RPC wire codec |
| `crates/anix-acp` | ACP peer bridge (`session/load`, elicitation, capability probe, orchestrator MCP) |
| `crates/hive-router` | Decentralized Hive mesh routing, gossip, and identity primitives |
| `crates/anix-hive` | Hive gateway, builtin agent spawner, federated topology crawler, remote Workbench proxy |
| `crates/anix-web` | Embedded React/Vite WebUI (`crates/anix-web/web`) + HTTP/WS/SSE server |

## Versioning, Compatibility & Release Guards

* **0.0.x Breaking-Clean Rule**: While on `0.0.x`, **DO NOT** preserve backward compatibility shims, legacy command aliases, or transition switches. Prefer clean, minimal breaking refactors directly.
* **Branch / PR Discipline**: Do NOT automatically open PRs or merge into `main`; keep work on local feature/refactor branches until the user explicitly asks to open a PR or merge.
* All workspace crates share `[workspace.package] version` in root `Cargo.toml`.
* Development builds use `-dev` (e.g. `0.0.6-dev`); `crates/workbench-proto/build.rs` injects the 7-char git hash into `APP_VERSION` (`0.0.6-dev.<hash>`).
* Release tags (`vX.Y.Z`) are blocked if `Cargo.toml` still has a `-dev` suffix or mismatches the tag via:
  * [`scripts/check-release-version.sh`](scripts/check-release-version.sh)
  * [`scripts/release-tag.sh`](scripts/release-tag.sh)
  * `.githooks/pre-push` (enable locally with `git config core.hooksPath .githooks`)
  * `.github/workflows/release.yml` CI verification step

## Quality Gates

Before committing:
1. `cargo fmt --all -- --check`
2. `cargo clippy --workspace --all-targets -- -D warnings`
3. `cargo test --workspace`
4. When modifying `crates/anix-web/web`: `(cd crates/anix-web/web && bun install --frozen-lockfile && bun run build)` and commit the updated `crates/anix-web/web/dist/` assets.
5. Verify shell scripts when modified: `sh -n install.sh && bash -n scripts/*.sh .githooks/pre-push`
6. Use Conventional Commits (GPG-signed with `git commit -S` when configured).
