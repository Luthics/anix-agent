# `desktop-view` — Anix POSIX Remote Desktop Plugin (v0.3.0)

An orthogonal, zero-core-bloat POSIX plugin for ultra-low-latency 1-hop WebRTC UDP & hardware H.264 remote desktop and single-window ("Ghost Surface") streaming with real-time cursor sync and 60Hz pointer/keyboard control over Anix Hive.

## Architecture (v0.3.0)

- **1-Hop Direct WebRTC UDP Transport (`str0m 0.26` pure Rust)** signaled over the existing authenticated `/ws` channel:
  - Full ICE with per-interface ephemeral UDP sockets (`if-addrs`), excluding Clash/mihomo fake-IP `198.18.0.0/15` and link-local addresses while prioritizing Tailscale (`100.64.0.0/10`) and RFC1918 LAN.
  - Streams Annex-B H.264 directly over SRTP/UDP to browser `<video>` (hardware-composited, zero JS decode) + dual SCTP DataChannels (`anix-ctrl` reliable for clicks/keys/cursor shape, `anix-hover` unreliable `maxRetransmits: 0` for 60Hz hover & cursor position).
  - Automatic seamless fallback within 2.5s to multiplexed WebCodecs-over-WS (`AX` v1 binary packets) when direct UDP is blocked.
  - **Zero Idle Burn & Strict Lifetime Coupling**: capture, hardware encoding, and WebRTC UDP sockets run ONLY while an authenticated `/ws` viewer is active and tear down immediately on disconnect, pause, or permission revocation.
- **Native Zero-Copy Hardware Capture & Encode**:
  - **Windows**: 100% GPU Zero-Copy DXGI `IDXGIOutputDuplication` -> `ID3D11VideoProcessor` (hardware BGRA->NV12 + single-window crop/scale on GPU) -> `MFCreateDXGISurfaceBuffer` -> D3D11-aware Media Foundation Hardware H.264 MFT (`mf_h264_d3d11`, 2–5ms/frame at 60fps), real-time DXGI hardware cursor position/shape sync, and Per-Monitor DPI Awareness V2 (`SetProcessDpiAwarenessContext`).
  - **macOS**: Zero-copy `ScreenCaptureKit` (`SCStream`) + `VideoToolbox` (`VTCompressionSession`) hardware H.264 (RealTime, zero B-frames, closed GOP, NV12 IOSurface -> Annex-B), with structured Screen Recording + Accessibility TCC guidance.
  - **Linux / Other**: `xcap` + JPEG fallback over the same binary WS protocol.
- **Browser Client (`ui/index.html`)**:
  - Default-ON 60Hz interaction whenever `control` scope is granted (with topbar view-only safety lock), hardware-accelerated remote cursor overlay (`translate3d`), seamless `<video>` (WebRTC UDP) / `<canvas>` (WebCodecs WS) switching, rate-limited real error toasts, and live `RTCPeerConnection.getStats()` telemetry HUD.

## Security & Permission Model

Declared host-local permission scopes in `manifest.json`:
- **`view`** (`access: "read"`, enabled by default): discover displays/windows (`/info`) and stream live frames (`/ws` + WebRTC video).
- **`control`** (`access: "write"`, **OFF by default**): pointer hover/click/drag/scroll & keyboard input over WebRTC DataChannel and `/ws`.

Every HTTP & WS upgrade verifies `X-Anix-Plugin-Token == ANIX_PLUGIN_TOKEN` in constant time, and every `input` frame strictly enforces `control` scope on BOTH WebSocket AND WebRTC DataChannel.

```bash
anix-agent plugin perms desktop-view
anix-agent plugin grant desktop-view control    # allow remote mouse/keyboard on THIS host
anix-agent plugin revoke desktop-view control   # lock back to view-only immediately (closes active WS + WebRTC)
```

## Build & Install

```bash
cd examples/plugins/desktop-view/service
cargo build --release
mkdir -p ../bin
cp target/release/anix-desktop-view ../bin/   # Windows: copy target\release\anix-desktop-view.exe ..\bin\
anix-agent plugin install ..
```
