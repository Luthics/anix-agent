# `desktop-view` — Anix POSIX Remote Desktop Plugin

An orthogonal, zero-core-bloat POSIX plugin for viewing and (optionally) interacting with any Hive node's desktop directly inside Anix WebUI.

## Security & Permission Model

This plugin declares two explicit host-local permission scopes in `manifest.json`:
- **`view`** (`access: "read"`, enabled by default): capture & stream live display frames (`GET /api/plugins/desktop-view/service/frame`, `/info`).
- **`control`** (`access: "write"`, **OFF by default**): pointer move/click/drag/scroll & keyboard input (`POST /api/plugins/desktop-view/service/input`).

Granting or revoking `control` is strictly **local-host-only** (blocked remotely even for cluster admins):
```bash
anix-agent plugin perms desktop-view
anix-agent plugin grant desktop-view control    # allow remote clicks/typing on THIS host
anix-agent plugin revoke desktop-view control   # lock back to view-only immediately
```

Additionally, Hive PQ ACLs can further restrict remote peers (`plugin:desktop-view:read` vs `plugin:desktop-view:write`).

## Build & Install

```bash
cd examples/plugins/desktop-view/service
cargo build --release
mkdir -p ../bin
cp target/release/anix-desktop-view ../bin/   # on Windows: target\release\anix-desktop-view.exe
anix-agent plugin install ..
```
