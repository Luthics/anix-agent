# `desktop-view` — Anix POSIX Remote Desktop Plugin (v0.2.0)

An orthogonal, zero-core-bloat POSIX plugin for ultra-low-latency hardware H.264 remote desktop and single-window ("Ghost Surface") streaming with optional 60Hz pointer/keyboard control over Anix Hive.

## Architecture (v0.2.0)

- **Multiplexed Binary WebSocket Protocol** (`/ws/plugins/desktop-view/service/ws` locally, `/ws/nodes/{node_id}/plugins/desktop-view/service/ws` cross-node over Hive):
  - Compact 20-byte big-endian `AX` v1 frame packets carrying Annex-B H.264 Access Units (with SPS + PPS prepended on every IDR keyframe) or JPEG fallback payloads.
  - Multiplexed JSON control messages (`subscribe`, `unsubscribe`, `refresh_targets`, `keyframe`, `ping`/`pong`, `input`).
  - **Zero Idle Burn**: capture & hardware encoding start lazily on `subscribe` and stop immediately when the last viewer unsubscribes or disconnects.
- **Native Hardware Capture & Encode**:
  - **macOS**: Zero-copy `ScreenCaptureKit` (`SCStream`) + `VideoToolbox` (`VTCompressionSession`) hardware H.264 (RealTime, zero B-frames, closed GOP, NV12 IOSurface -> Annex-B), supporting full displays and desktop-independent single windows.
  - **Windows**: Persistent D3D11 + DXGI `IDXGIOutputDuplication` (zero-dirty-rect idle skip + `DXGI_ERROR_ACCESS_LOST` recovery) + Windows Media Foundation Hardware H.264 MFT (Async HW & Sync MFT with low-latency CBR & zero B-frames, automatic JPEG fallback) + single-window DWM bounds cropping.
  - **Linux / Other**: `xcap` + JPEG fallback over the same binary WS protocol.
- **Browser Client (`ui/index.html`)**:
  - Native WebCodecs `VideoDecoder` (`optimizeForLatency: true`, `hardwareAcceleration: "prefer-hardware"`, dynamic SPS `avc1.PPCCLL` parsing, immediate `VideoFrame.close()`), seamless `createImageBitmap` JPEG fallback, Display & Window switcher, real-time 60Hz hover coalesced on `requestAnimationFrame`, and live telemetry HUD.

## Security & Permission Model

Declared host-local permission scopes in `manifest.json`:
- **`view`** (`access: "read"`, enabled by default): discover displays/windows (`/info`) and stream live frames (`/ws`).
- **`control`** (`access: "write"`, **OFF by default**): pointer hover/click/drag/scroll & keyboard input over `/ws`.

Every HTTP & WS upgrade verifies `X-Anix-Plugin-Token == ANIX_PLUGIN_TOKEN` in constant time, and every `input` frame checks `X-Anix-Plugin-Scopes` for `control`.

```bash
anix-agent plugin perms desktop-view
anix-agent plugin grant desktop-view control    # allow remote mouse/keyboard on THIS host
anix-agent plugin revoke desktop-view control   # lock back to view-only immediately (closes active WS)
```

## Build & Install

```bash
cd examples/plugins/desktop-view/service
cargo build --release
mkdir -p ../bin
cp target/release/anix-desktop-view ../bin/   # Windows: copy target\release\anix-desktop-view.exe ..\bin\
anix-agent plugin install ..
```
