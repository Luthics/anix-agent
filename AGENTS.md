# AGENTS.md — anix-agent (Layer 3–4 Unified Workbench & Mesh)

> Keep this file a concise architectural map. Mechanical rules belong in deterministic checks
> ([scripts/harness-check.sh](scripts/harness-check.sh), [tests/harness_architecture.rs](tests/harness_architecture.rs),
> [crates/anix-web/tests/harness_http.rs](crates/anix-web/tests/harness_http.rs), and [.agents/hooks.json](.agents/hooks.json)), not prose.

## Architecture & Single Source of Truth

* **Strict Layer 3–4 boundary**: Built on top of [Luthics/anix](https://github.com/Luthics/anix). All LLM HTTP belongs in Layer 1 (`anix`); never add LLM HTTP clients here.
* **Daemon owns state; UIs render**: `workbench-host` + `workbench-core` are the single source of truth for sessions, normalization, models, plans, queues, and tool metadata. Do not duplicate business state or backend special-cases in `crates/anix-web/web`.
* **0.0.x Breaking-Clean Rule**: Do NOT add backward-compatibility shims, legacy config/launcher parsers, or transition flags. Prefer clean, minimal breaking refactors directly.
* **Branch Discipline**: Keep work on local feature/refactor branches; never push, merge into `main`, or tag a release unless explicitly asked.

## Workspace Map (Root + 11 Crates)

| Crate | Role |
| :--- | :--- |
| `src/` (`anix-agent`) | CLI entrypoints + Ratatui inline TUI |
| `crates/workbench-proto` | Pure wire/attach DTOs, `PROTOCOL_VERSION`, build-time `APP_VERSION` |
| `crates/workbench-core` | Session store, Tree WAL reader, runtime/timeline projection, pricing, retention, platform IPC |
| `crates/workbench-client` | Attach client for local/proxied `anix-agent daemon` |
| `crates/workbench-host` | Multi-session `WorkbenchEngine`, host daemon, local attach server |
| `crates/acp-codec` | Sans-I/O ACP JSON-RPC wire codec |
| `crates/anix-acp` | ACP bridge (`session/load`, capability probe, `AcpMuxPool`) |
| `crates/hive-router` | Decentralized Hive mesh routing & gossip |
| `crates/hive-wire` | Shared Hive wire & device capability schemas |
| `crates/hive-auth` | Post-quantum certificates, transport, Blind-E2E relay sessions, WebUI pairing auth |
| `crates/anix-hive` | Hive gateway daemon, Blind-E2E Relay, HTTP mesh transport |
| `crates/anix-web` | Embedded React/Vite WebUI (`crates/anix-web/web`) + Axum HTTP/WS server + Fleet push |

## Deterministic Verification Gates

Run before finishing any code change:

```sh
./scripts/harness-check.sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
(cd crates/anix-web/web && bun install --frozen-lockfile && bun test && bun run build)
```

* Release tags (`vX.Y.Z`) are validated by `scripts/check-release-version.sh`, `scripts/release-tag.sh`, `.githooks/pre-push`, and `.github/workflows/release.yml`.
* Use Conventional Commits (GPG-signed when configured).
