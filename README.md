# anix-tui

[![Release](https://img.shields.io/github/v/release/Luthics/anix-tui?style=flat-square)](https://github.com/Luthics/anix-tui/releases/latest)
[![CI](https://img.shields.io/github/actions/workflow/status/Luthics/anix-tui/ci.yml?branch=main&style=flat-square&label=CI)](https://github.com/Luthics/anix-tui/actions/workflows/ci.yml)
[![License](https://img.shields.io/badge/license-Apache--2.0-blue?style=flat-square)](LICENSE)

`anix-tui` is the interactive terminal workbench (Layer 3) for the [Anix](https://github.com/Luthics/anix) agent kernel. It ships as a single static Rust binary for Linux, macOS, and Windows and drives `anix` over external wire protocols without embedding an LLM SDK or storage engine.

## Overview

The UI streams output inline instead of switching to the terminal alternate screen, so native scrollback and wrapped-URL copying keep working. It handles CJK width cleanly, renders Markdown and unified diffs as they stream, displays live `aplan` progress checklists, and lets you customize the status bar with `/statusbar`.

Shell approvals run through `approve-wrap` over a private Unix socket on Unix or a token-authenticated loopback socket on Windows. That keeps `[y] Allow`, `[a] Always`, `[n] Deny`, `[e] Edit`, and live `Shift+Tab` mode switching (`ask`, `auto`, `plan`) out of `/dev/tty` conflicts with child processes.

Sessions sit on Anix Tree WALs and Maildir queues. You can inspect or jump across branches with `/tree`, rewind turns with `/rewind` (or double-`Esc`), search sessions across projects with `/resume`, and import existing Claude Code, Codex, or Antigravity conversations via `/import`. `/spawn --fork` starts parallel Maildir workers with optional Git worktree isolation, and `/workers` (`Ctrl+W`) tracks active `hold` leases. `/model` switches `<provider>/<model>` targets, route aliases, and reasoning effort; `Ctrl+V` pastes clipboard images; `~/.config/anix-tui/models.toml` holds custom context windows and multi-currency pricing rules.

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
anix-tui
```

Common flags:

```sh
anix-tui -r                                 # Resume latest session for this project
anix-tui --model openai-responses/gpt-5.4   # Override <provider>/<model> or [routes] alias
anix-tui --mode auto                        # Start in ask, auto, or plan approval mode
anix-tui ~/.config/anix/agents/bash.agent   # Launch with a specific *.agent script
anix-tui update                             # Self-update both anix-tui and anix
```

## Commands and shortcuts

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

Installer flags (Unix: `sh -s -- ...`; Windows: `.\install.ps1 -TuiOnly` or `$env:ANIX_*`):

- `--tui-only` / `-TuiOnly`: install `anix-tui` without bootstrapping `anix`
- `--with-anix` / `-WithAnix`: install or upgrade `anix` even if already present
- `--version v0.0.5` / `--anix-version v0.0.14`: pin specific release tags
- `--prefix ~/.local` / `-Prefix $HOME\.local`: set a custom install prefix

Standalone Windows executables (`anix-tui-<tag>-x86_64-pc-windows-msvc.exe`) are also attached directly to [GitHub Releases](https://github.com/Luthics/anix-tui/releases).

To build from source (requires `anix` v0.0.14+ in `$PATH` or `~/.local/bin/anix`):

```sh
cargo build --release
install -m 0755 target/release/anix-tui ~/.local/bin/anix-tui
```

## Configuration and data paths

| Path | Purpose |
| :--- | :--- |
| `~/.config/anix/config.toml` | Kernel providers, `[routes]`, and defaults (managed by `anix`) |
| `~/.local/share/anix/sessions/` | Shared Anix conversation sessions and Tree WALs (accessible across Layer 3+ frontends) |
| `~/.config/anix-tui/config.json` | TUI preferences (status bar, approval mode, bang mode, currency/FX) |
| `~/.config/anix-tui/models.toml` | Optional custom context windows, effort profiles, and pricing rules |
| `~/.local/share/anix-tui/` | TUI-local prompt history (`history.jsonl`) and default agent script |

## License

Licensed under the [Apache License, Version 2.0](LICENSE).
