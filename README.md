# anix-tui

**Lightweight cross-platform interactive terminal workbench (Layer 3)** for the [Anix](https://github.com/Luthics/anix) OS Agent kernel.

`anix-tui` is the official terminal surface for Anix (alongside future `anix-web` and `anix-gui` frontends). It strictly obeys the Layer 3 boundary: it never embeds LLM SDKs, WAL storage engines, or shell executors. Instead, it drives the pure 3-primitive `anix` kernel (`*.agent` + Tree WAL + Maildir) exclusively through documented external wire protocols across **Linux, macOS, and Windows**:

* **Borderless inline streaming terminal (`CjkSafeBackend` + `DynamicInlineTerminal`)**: zero Alt-Screen hijack, preserving native terminal scrollback and clean URL/text copy (no left gutters), CJK-safe rendering, tree-style streaming (`❯`, `○ Thought`, `● shell(...)` + `⎿`), live Markdown & unified-diff highlighting, live `aplan` progress checklists, and a DIY variable-interpolated status bar (`/statusbar`).
* **Non-conflicting interactive approval (`approve-wrap`)**: wraps the kernel's `--shell` chain (`anix-tui approve-wrap --ipc <endpoint> -- msh`) over a private Unix domain socket (Unix) or token-authenticated loopback IPC (Windows) so interactive `[y] Allow / [a] Always / [n] Deny / [e] Edit` and `Shift+Tab` mode switching (`ask` / `auto` / `plan`) work cleanly without fighting over `/dev/tty`.
* **Tree WAL branching, rewind & session tools**: `/tree` renders the full Tree WAL graph (including cross-file `branch_base` chains) to switch `--leaf <id>` or spawn parallel branches via `anix fork`; `/rewind` (or double-`Esc` on empty prompt) rewinds conversation turns via Tree WAL leaves; `/resume` provides a searchable multi-project conversation picker (`F2` rename, `F4` delete); `/import` imports existing Claude Code, Codex, or Antigravity sessions into Tree WAL; `/export` and `/copy` export Markdown/code; `/compact` triggers online compaction via `Anix-Control: compact`; `/context` displays a Unix token meter, compact watermark, and cache telemetry.
* **Model catalog, reasoning effort & multi-currency billing**: `/model [provider/model] [effort]` switches models and per-model reasoning effort levels; `~/.config/anix-tui/models.toml` supports custom context windows, effort profiles, and per-turn tiered / time-scheduled / expression pricing with multi-currency FX conversion and live TPS tracking.
* **Direct shell, multimodal & Unix input ergonomics**: `! <cmd>` / `!!<cmd>` execute shell commands directly (`attach` [default] / `trigger` / `silent` in `~/.config/anix-tui/config.json`); `Ctrl+R` reverse-searches persistent prompt history (`~/.local/share/anix-tui/history.jsonl`); `Ctrl+V` pastes clipboard images and drag-and-drop attaches local `.png/.jpg/.webp/.gif` paths via `Anix-Media:` headers; alongside `/config`, `/diff`, `/memory`, `Ctrl+G` (`$EDITOR`), `Ctrl+S` prompt stash, `Ctrl+Z` POSIX suspend, `\Enter` newline, `?` shortcut help, and `/` + `@path` live completion.
* **Multi-agent Maildir orchestration & worktree isolation**: `/spawn <agent> [--fork [<leaf>]] [prompt]` launches parallel `--inbox` workers with `--notify` callbacks and optional Git worktree isolation; `/workers` (`Ctrl+W`) monitors workers and active `hold` leases, letting you switch focus or dispatch messages via Maildir.

## Requirements

* `anix` (`v0.0.13+` recommended) installed in `$PATH` or `~/.local/bin/anix` (automatically bootstrapped by the installer from [Luthics/anix](https://github.com/Luthics/anix) if missing).

## Install

### One-Line Installer (Recommended)

Downloads prebuilt static binaries (`macOS arm64/x86_64`, `Linux x86_64/arm64 musl`, `Windows 10 1809+ / 11 x86_64`), verifies `SHA256SUMS.txt`, and bootstraps the `anix` runtime automatically via `anix-tui update --anix-only` if not yet installed:

**Linux / macOS:**

```sh
curl -fsSL https://raw.githubusercontent.com/Luthics/anix-tui/main/install.sh | sh
```

**Windows (PowerShell 5.1 / PowerShell 7):**

```powershell
irm https://raw.githubusercontent.com/Luthics/anix-tui/main/install.ps1 | iex
```

> Standalone Windows binaries (`anix-tui-<tag>-x86_64-pc-windows-msvc.exe`) are also attached directly to GitHub Releases alongside the `.tar.gz` archives.

Useful installer flags (Unix: `sh -s -- ...`; Windows: `.\install.ps1 -TuiOnly` or `$env:ANIX_*`):
* `--tui-only` / `-TuiOnly` — install `anix-tui` only (skip bootstrapping `anix`)
* `--with-anix` / `-WithAnix` — install or upgrade `anix` even if already present
* `--version v0.0.4` / `--anix-version v0.0.13` — pin specific release tags
* `--prefix ~/.local` / `-Prefix $HOME\.local` — custom install prefix

### Build from Source

```sh
cargo build --release
install -m 0755 target/release/anix-tui ~/.local/bin/anix-tui
```

## Quick Start

```sh
# Launch interactive workbench in current directory
anix-tui

# Launch with a specific *.agent script or model override
anix-tui ~/.config/anix/agents/bash.agent --model deepseek-v4.1-flash

# Resume the most recent session for this project
anix-tui -r

# Start directly in Auto or Plan (read-only) approval mode
anix-tui --mode auto
anix-tui --mode plan

# Update both anix-tui and the underlying anix runtime from GitHub Releases
anix-tui update
anix-tui update --check
```

## Slash Commands & Keybindings

| Command / Key | Action |
| :--- | :--- |
| `/help` / `?` | Show available commands and 3-column shortcut cheatsheet |
| `! <cmd>` / `!!<cmd>` | Run direct shell command (`!` follows `bang_mode`: `attach` [default]/`trigger`/`silent`; `!!` forces model trigger) |
| `/resume` / `/sessions` | Searchable multi-project conversation picker (`Tab` Project/All, `F2` rename, `F4` delete) |
| `/rewind` / `/undo` | Rewind conversation via Tree WAL leaves (or press `Esc` twice on an empty prompt) |
| `/tree` | Browse Tree WAL branch graph (`Enter`: switch `--leaf`, `f`: `anix fork`) |
| `/fork [name]` | Fork current branch into an independent WAL branch |
| `/compact` | Trigger online context compaction via Maildir (`Anix-Control: compact`) |
| `/context` | Inspect context memory map, compact watermark, and cache telemetry |
| `/diff [staged\|path]` | Inspect interactive colorized `git diff` overlay |
| `/copy [code\|all]` | Copy last assistant reply (or last code block) to clipboard |
| `/export [path.md\|clipboard]` | Export active conversation branch to Markdown |
| `/import [claude\|codex\|antigravity\|<path>]` | Import an external session into an Anix Tree WAL |
| `/memory [consolidate]` | Inspect & edit project rules, auto-memory, and `pre-context.d` hooks |
| `/config [key] [value]` | Interactive settings panel (`Settings` / `Status` / `Usage`), saved to `~/.config/anix-tui/config.json` |
| `/statusbar [vars\|preset\|<tpl>]` | DIY live variable-interpolated status bar editor (`default` / `minimal` / `full`) |
| `/model [provider/model] [effort]` | Switch provider/model and reasoning effort (`/model effort <lvl>`) |
| `/agent <name\|path>` | Switch focused worker `*.agent` script |
| `/mode <ask\|auto\|plan>` / `Shift+Tab` | Switch approval policy live without restarting `anix` |
| `/spawn <agent> [prompt]` | Spawn a parallel Maildir worker (`--notify` wired to main inbox) |
| `/workers` / `Ctrl+W` | Open worker & active `hold` lease drawer (`Enter`: focus, `k`: stop) |
| `/send <worker> <msg>` | Deliver a Maildir message to a running worker |
| `/inspect <node_id>` | Print full committed Tree WAL node payload into terminal scrollback |
| `/new` / `/clear` | Start a brand-new session (`/clear` also clears the screen) |
| `/quit` / `/exit` / `Ctrl+D` | Gracefully stop managed workers and exit |
| `Ctrl+R` | Reverse incremental search over persistent prompt history |
| `Ctrl+V` | Paste clipboard image as an `[Image #N]` attachment |
| `Ctrl+O` | Toggle expanded/compact tool & thinking output |
| `Ctrl+G` / `Ctrl+S` / `Ctrl+Z` | Edit prompt in `$EDITOR` / stash & pop prompt / POSIX suspend (`SIGTSTP`) |
| `Esc` / `Ctrl+C` | Close overlay, interrupt active turn, or double-`Esc` to clear input / open `/rewind` |
| `\Enter` / `Alt+Enter` / `Ctrl+J` | Insert newline in input box |
| `Tab` | Autocomplete `/` slash commands, custom commands/skills, or `@path` files |

## Configuration & Data Paths

* `~/.config/anix-tui/config.json` — TUI preferences (status bar, approval default, bang mode, currency/FX, notifications)
* `~/.config/anix-tui/models.toml` — Optional user-authored model catalog, effort profiles, and tiered/scheduled pricing rules
* `~/.cache/anix-tui/models-cache.json` — Cached `/models` discovery metadata
* `~/.local/state/anix-tui/state.json` — Recent models and per-model effort selections
* `~/.local/share/anix-tui/` — Saved session metadata, Tree WALs, and `history.jsonl`

## License

Apache-2.0 — see [LICENSE](LICENSE).
