<div align="center">

# anix-tui

**A lightweight, POSIX-native terminal coding workbench for [Anix](https://github.com/Luthics/anix).**

[![Release](https://img.shields.io/github/v/release/Luthics/anix-tui?style=flat-square)](https://github.com/Luthics/anix-tui/releases/latest)
[![CI](https://img.shields.io/github/actions/workflow/status/Luthics/anix-tui/ci.yml?branch=main&style=flat-square&label=CI)](https://github.com/Luthics/anix-tui/actions/workflows/ci.yml)
[![License](https://img.shields.io/badge/license-Apache--2.0-blue?style=flat-square)](LICENSE)

</div>

`anix-tui` is the official interactive terminal interface (Layer 3) for the **[Anix](https://github.com/Luthics/anix)** agent kernel. It ships as a single static Rust binary for **Linux, macOS, and Windows** — zero Node.js, zero Alt-Screen hijack, and zero coupling to any LLM SDK or database.

---

## Quickstart

### Install

The installer verifies `SHA256SUMS.txt` and automatically bootstraps the `anix` runtime if it is not yet installed.

**macOS / Linux:**

```sh
curl -fsSL https://raw.githubusercontent.com/Luthics/anix-tui/main/install.sh | sh
```

**Windows (PowerShell 5.1 / 7):**

```powershell
irm https://raw.githubusercontent.com/Luthics/anix-tui/main/install.ps1 | iex
```

### Run

Navigate to your project directory and launch:

```sh
cd /path/to/project
anix-tui
```

Common launch flags:

```sh
anix-tui -r                                           # Resume latest session for this project
anix-tui --model openai-responses/gpt-5.4             # Override <provider>/<model> or [routes] alias
anix-tui --mode auto                                  # Start in ask | auto | plan approval mode
anix-tui ~/.config/anix/agents/bash.agent             # Launch with a specific *.agent script
anix-tui update                                       # Self-update both anix-tui and anix
```

---

## Highlights

- **Borderless inline streaming** — Never hijacks your terminal's alternate screen. Preserves native scrollback and clean wrapped-URL copy, renders live Markdown & unified diffs with CJK-safe alignment, displays ephemeral `aplan` checklists, and supports a customizable `/statusbar`.
- **Non-conflicting approval (`approve-wrap`)** — Wraps the kernel shell chain over a private Unix socket / loopback IPC so `[y] Allow / [a] Always / [n] Deny / [e] Edit` and live `Shift+Tab` mode switching (`ask` / `auto` / `plan`) never fight over `/dev/tty`.
- **Tree WAL branching, rewind & import** — Visualize and jump across branches with `/tree`, rewind turns with `/rewind` (or double-`Esc`), search multi-project history with `/resume`, and `/import` existing **Claude Code**, **Codex**, or **Antigravity** sessions into Anix Tree WALs.
- **Multi-agent Maildir workers & worktrees** — Spawn parallel background workers (`/spawn --fork`) with optional Git worktree isolation and monitor live `hold` leases in `/workers` (`Ctrl+W`).
- **Multi-provider catalog & billing** — Switch `<provider>/<model>` targets and reasoning effort with `/model`, paste images with `Ctrl+V`, and configure custom context windows and multi-currency tiered/scheduled pricing in `~/.config/anix-tui/models.toml`.

---

## Essential Commands & Shortcuts

| Command / Key | Action |
| :--- | :--- |
| `/help` · `?` | Show commands and shortcut cheatsheet |
| `/model [target] [effort]` | Switch `<provider>/<model>`, route alias, or reasoning effort |
| `/mode <ask\|auto\|plan>` · `Shift+Tab` | Toggle shell approval mode live |
| `/resume` | Search & resume sessions across projects (`Tab` scope, `F2` rename, `F4` delete) |
| `/tree` · `/fork` · `/rewind` | Browse Tree WAL branches, fork parallel branches, or rewind turns |
| `/spawn` · `/workers` (`Ctrl+W`) | Launch and manage parallel Maildir workers |
| `/diff` · `/compact` · `/context` | Inspect git diff, compact context, or view token/cache telemetry |
| `! <cmd>` · `!!<cmd>` | Run shell commands directly (`attach` / `trigger` / `silent`) |
| `Ctrl+R` · `Ctrl+V` · `Tab` | Reverse history search · paste image · autocomplete `/` & `@path` |

<details>
<summary>All slash commands & keybindings</summary>

| Command / Key | Action |
| :--- | :--- |
| `/agent <name\|path>` | Switch focused worker `*.agent` script |
| `/send <worker> <msg>` | Deliver a Maildir message to a running worker |
| `/import [claude\|codex\|antigravity\|<path>]` | Import an external session into an Anix Tree WAL |
| `/export [path.md\|clipboard]` | Export active conversation branch to Markdown |
| `/copy [code\|all]` | Copy last reply or last fenced code block to clipboard |
| `/memory [consolidate]` | Inspect & edit project rules, auto-memory, and `pre-context.d` hooks |
| `/config [key] [value]` | Interactive settings panel (`Settings` / `Status` / `Usage`) |
| `/statusbar [vars\|preset\|<tpl>]` | Live status bar template editor (`default` / `minimal` / `full`) |
| `/inspect <node_id>` | Print full committed Tree WAL node payload into scrollback |
| `/new` · `/clear` | Start a new session (`/clear` also clears the screen) |
| `/quit` · `/exit` · `Ctrl+D` | Gracefully stop managed workers and exit |
| `Ctrl+O` | Toggle expanded/compact tool & thinking output |
| `Ctrl+G` · `Ctrl+S` · `Ctrl+Z` | Edit prompt in `$EDITOR` · stash/pop prompt · POSIX suspend (`SIGTSTP`) |
| `Esc` · `Ctrl+C` | Close overlay, interrupt active turn, or double-`Esc` to clear / rewind |
| `\Enter` · `Alt+Enter` · `Ctrl+J` | Insert newline in input box |

</details>

---

## Installer Options & Source Build

Installer flags (Unix: `sh -s -- ...`; Windows: `.\install.ps1 -TuiOnly` or `$env:ANIX_*`):

- `--tui-only` / `-TuiOnly` — install `anix-tui` without bootstrapping `anix`
- `--with-anix` / `-WithAnix` — install or upgrade `anix` even if already present
- `--version v0.0.5` / `--anix-version v0.0.14` — pin specific release tags
- `--prefix ~/.local` / `-Prefix $HOME\.local` — custom install prefix

Standalone Windows executables (`anix-tui-<tag>-x86_64-pc-windows-msvc.exe`) are also published directly on [GitHub Releases](https://github.com/Luthics/anix-tui/releases).

```sh
# Build from source (requires anix v0.0.14+ on $PATH or ~/.local/bin/anix)
cargo build --release
install -m 0755 target/release/anix-tui ~/.local/bin/anix-tui
```

## Configuration & Data Paths

| Path | Purpose |
| :--- | :--- |
| `~/.config/anix/config.toml` | Kernel providers, `[routes]`, and defaults (managed by `anix`) |
| `~/.config/anix-tui/config.json` | TUI preferences (status bar, approval mode, bang mode, currency/FX) |
| `~/.config/anix-tui/models.toml` | Optional custom context windows, effort profiles, and pricing rules |
| `~/.local/share/anix-tui/` | Saved sessions, Tree WALs, and persistent `history.jsonl` |

## License

Licensed under the [Apache License, Version 2.0](LICENSE).
