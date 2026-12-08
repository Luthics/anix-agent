# anix-agent

[![Release](https://img.shields.io/github/v/release/Luthics/anix-tui?style=flat-square)](https://github.com/Luthics/anix-tui/releases/latest)
[![CI](https://img.shields.io/github/actions/workflow/status/Luthics/anix-tui/ci.yml?branch=main&style=flat-square&label=CI)](https://github.com/Luthics/anix-tui/actions/workflows/ci.yml)
[![License](https://img.shields.io/badge/license-Apache--2.0-blue?style=flat-square)](LICENSE)

`anix-agent` is the unified Layer 3–4 Agent Workbench & Mesh platform built on top of [Anix](https://github.com/Luthics/anix). It ships as a single static binary for Linux, macOS, and Windows, bundling:

- **Interactive TUI (`anix-agent`)** — inline streaming replies that preserve your terminal's native scrollback and text selection, with IPC-backed shell approvals (`ask`, `auto`, `plan`), Tree WAL branching/rewinding, and parallel Maildir workers.
- **Headless Host Daemon (`anix-agent daemon`)** — owns live worker sessions over a local attach socket so TUI and WebUI clients can attach, detach, and reconnect seamlessly.
- **Desktop & Mobile WebUI (`anix-agent web`)** — embedded React workbench with token-protected remote access, mobile-first layout, remote device/folder switching, and live Honeycomb Hive topology canvas.
- **Hive Agent Mesh (`anix-agent hive`)** — decentralized P2P & Relay mesh with built-in agent spawning, federated topology discovery, and remote Workbench proxying across machines.
- **ACP Bridge (`anix-agent acp`)** — Agent Client Protocol adapter for connecting external coding agents (Claude Code, Codex, Antigravity, Gemini) with `session/load` and elicitation support.

Conversation history is stored in shared Anix session files under `~/.local/share/anix/sessions/`, supporting branching, rewinding, parallel workers, and importing sessions from Claude Code, Codex, and Antigravity.

## Getting started

The installer verifies `SHA256SUMS.txt` and bootstraps the `anix` runtime automatically if it is missing.

Install on macOS or Linux:

```sh
curl -fsSL https://raw.githubusercontent.com/Luthics/anix-tui/main/install.sh | sh
```

Install on Windows (PowerShell 5.1 or 7):

```powershell
irm https://raw.githubusercontent.com/Luthics/anix-tui/main/install.ps1 | iex
```

Start in a project directory:

```sh
cd /path/to/project
anix-agent
```

Common subcommands and flags:

```sh
anix-agent -r                                 # Resume latest session for this project
anix-agent --model openai-responses/gpt-5.4   # Override <provider>/<model> or [routes] alias
anix-agent --mode auto                        # Start in ask, auto, or plan approval mode
anix-agent ~/.config/anix/agents/bash.agent   # Launch with a specific *.agent script

anix-agent daemon                             # Start headless host daemon (+ embedded Hive gateway)
anix-agent web                                # Start / manage the WebUI workbench (desktop + mobile)
anix-agent hive status                        # Inspect Hive mesh peers, topology, and invitations
anix-agent acp --help                         # Run ACP peer bridge, probe, or orchestrator MCP
anix-agent update                             # Self-update both anix-agent and anix
```

## TUI commands and shortcuts

| Command / Key | Action |
| :--- | :--- |
| `/help`, `?` | Show commands and shortcut cheatsheet |
| `/model [target] [effort]` | Switch `<provider>/<model>`, route alias, or reasoning effort |
| `/mode <ask\|auto\|plan>`, `Shift+Tab` | Switch shell approval mode live |
| `/resume` | Search and resume sessions across projects (`Tab` scope, `F2` rename, `F4` delete) |
| `/tree`, `/fork`, `/rewind` | Browse Tree WAL branches, fork parallel branches, or rewind turns |
| `/spawn`, `/workers` (`Ctrl+W`) | Launch and manage parallel Maildir workers |
| `/diff`, `/compact`, `/context` | View git diff, compact context, or inspect token and cache telemetry |
| `! <cmd>`, `!!<cmd>` | Run shell commands directly (`attach`, `trigger`, or `silent`) |
| `Ctrl+R`, `Ctrl+V`, `Tab` | Reverse history search, paste image, autocomplete `/` and `@path` |

<details>
<summary>All slash commands and keybindings</summary>

| Command / Key | Action |
| :--- | :--- |
| `/agent <name\|path>` | Switch focused worker `*.agent` script |
| `/send <worker> <msg>` | Deliver a Maildir message to a running worker |
| `/import [claude\|codex\|antigravity\|<path>]` | Import an external session into an Anix Tree WAL |
| `/export [path.md\|clipboard]` | Export active conversation branch to Markdown |
| `/copy [code\|all]` | Copy last reply or last fenced code block to clipboard |
| `/memory [consolidate]` | Inspect and edit project rules, auto-memory, and `pre-context.d` hooks |
| `/config [key] [value]` | Open settings panel (`Settings`, `Status`, `Usage`) |
| `/statusbar [vars\|preset\|<tpl>]` | Edit status bar template (`default`, `minimal`, `full`) |
| `/inspect <node_id>` | Print committed Tree WAL node payload to scrollback |
| `/new`, `/clear` | Start a new session (`/clear` also clears the screen) |
| `/quit`, `/exit`, `Ctrl+D` | Stop managed workers gracefully and exit |
| `Ctrl+O` | Toggle expanded or compact tool and thinking output |
| `Ctrl+G`, `Ctrl+S`, `Ctrl+Z` | Edit prompt in `$EDITOR`, stash/pop prompt, or POSIX suspend (`SIGTSTP`) |
| `Esc`, `Ctrl+C` | Close overlay, interrupt active turn, or double-`Esc` to clear or rewind |
| `\Enter`, `Alt+Enter`, `Ctrl+J` | Insert newline in the input box |

</details>

## Installer options and building from source

Installer flags (Unix: `sh -s -- ...`; Windows: `.\install.ps1 -AgentOnly` or `$env:ANIX_*`):

- `--agent-only` / `-AgentOnly` (legacy alias: `--tui-only` / `-TuiOnly`): install `anix-agent` without bootstrapping `anix`
- `--with-anix` / `-WithAnix`: install or upgrade `anix` even if already present
- `--version v0.0.6` / `--anix-version v0.0.14`: pin specific release tags
- `--prefix ~/.local` / `-Prefix $HOME\.local`: set a custom install prefix

Standalone Windows executables (`anix-agent-<tag>-x86_64-pc-windows-msvc.exe`) are also attached directly to [GitHub Releases](https://github.com/Luthics/anix-tui/releases).

To build from source (requires Rust 1.85+ and `anix` v0.0.14+ in `$PATH` or `~/.local/bin/anix`):

```sh
# Optional: rebuild embedded WebUI assets (only needed when editing crates/anix-web/web)
(cd crates/anix-web/web && pnpm install --frozen-lockfile && pnpm run build)

cargo build --release
install -m 0755 target/release/anix-agent ~/.local/bin/anix-agent
```

Development builds automatically embed the commit hash in `--version` (`0.0.6-dev.<hash>`). Release tags are guarded by [`scripts/check-release-version.sh`](scripts/check-release-version.sh) and [`scripts/release-tag.sh`](scripts/release-tag.sh) so `-dev` versions cannot be tagged or published.

## Configuration and data paths

| Path | Purpose |
| :--- | :--- |
| `~/.config/anix/config.toml` | Kernel providers, `[routes]`, and defaults (managed by `anix`) |
| `~/.local/share/anix/sessions/` | Shared Anix conversation sessions and Tree WALs (accessible across Layer 3+ frontends) |
| `~/.config/anix-agent/config.json` | Workbench preferences (status bar, approval mode, bang mode, currency/FX) |
| `~/.config/anix-agent/models.toml` | Optional custom context windows, effort profiles, and pricing rules |
| `~/.config/anix-agent/hive.toml` | Optional Hive mesh gateway settings (auto-falls back from legacy paths) |
| `~/.local/share/anix-agent/` | Local prompt history (`history.jsonl`) and default agent script |
| `~/.local/state/anix-agent/` | Host daemon attach socket, WebUI runtime state, and Hive node state (`hive/`) |
| `~/.cache/anix-agent/models-cache.json` | Cached model discovery metadata |

## License

Licensed under the [Apache License, Version 2.0](LICENSE).
