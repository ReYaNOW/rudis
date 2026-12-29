# Rudis — Design Brief for Stage 1 Spec

Context carried over from the initial architecture session so Stage 1 brainstorming starts without re-deciding settled choices.

## Product goal

A fast, minimal, self-hosted (home server "in a closet") native replacement for Discord/Vesktop focused strictly on **personal chats (DMs)** and **group chats** with **voice, webcam, and later screen sharing**. No servers/guilds, no text/voice channels, no bloat.

## Hard requirements (all 4 are mandatory)

1. **Minimal audio latency** (and good low latency for video and screen sharing).
2. **Minimal resource consumption** both before a call (idle: tens of MB RAM, ~0% CPU, media engine dormant) and during a call (hardware video codecs where available, no Electron/WebView).
3. **100% native builds** for Windows, Linux, macOS (Stage 1–2), then Android (Stage 3).
4. **Reliable, fast voice and video even on degraded networks** (packet loss, jitter spikes, Wi-Fi ↔ 4G handoffs, strict NAT, networks blocking UDP).

## Settled architecture decisions

- **Client UI & core (Desktop):** 100% native Rust (`rudis-draw`, `rudis-gl`, `rudis-text`, `rudis-media`, `rudis-platform`, `rudis-desktop`). No browser, Electron, or Tauri. Shared pure-Rust chat/state core so Stage 3 Android can reuse it under a native Kotlin/Compose UI.
- **Chat backend (home server):** 100% pure Rust single binary (accounts, DMs, groups, message history, attachments/files, presence, LiveKit room token issuance).
- **Media plane (voice, webcam, later screen share):** Self-hosted **LiveKit** server (Go, Apache 2.0, fully autonomous in the home server — no LiveKit Cloud) + native **LiveKit Rust SDK** (`libwebrtc` without browser) on desktop and **LiveKit Android SDK** in Stage 3. Chosen specifically to satisfy requirement #4 (NetEQ adaptive jitter buffer, Opus FEC/DTX, AEC3, GCC congestion control, simulcast, TURN over TLS 443) and #3 (4 platforms including Android).
- **Visual verification standard:** User's main monitor is **QHD 2560×1440 @ scale 1.333**. All UI changes must pass headless tests and be visually inspected via `rudis-headless` PNG renders at `2560x1440 --scale 1.333`.

## Stage breakdown

- **Stage 0 (done, commit `cf8c297`):** Clean workspace `/home/reyan/projects/rudis` with `rudis-draw`, `rudis-gl` (dual desktop GL 3.3 Core + GLES 3.0 shaders), `rudis-media`, `rudis-text`, `rudis-platform`, `rudis-desktop`, `rudis-headless`, build/RSS scripts, `AGENTS.md`/`CLAUDE.md`. 135 tests passing, clippy clean.
- **Stage 1 (current target for spec):** Home-server Rust backend + self-hosted LiveKit + native Windows/Linux/macOS desktop client with everything except screen sharing: auth/invites, DMs, group chats, attachments/images, voice calls, webcam calls, audio/video device selection, notifications/unread state, network resilience.
- **Stage 2 (future):** Screen sharing with game/application audio on Linux (Wayland/PipeWire), Windows (WGC/DXGI + WASAPI loopback), and macOS (ScreenCaptureKit) into the same LiveKit rooms.
- **Stage 3 (future):** Native Android client reusing the Rust chat core + LiveKit Android SDK.

## Open questions to clarify during Stage 1 brainstorming

- Home server networking & exposure (public IP + domain/TLS vs WireGuard/Tailscale vs reverse proxy + TURN).
- User onboarding / auth model (invite codes, admin CLI, password vs passkey/keypair, multi-device).
- Scope of chat features for Stage 1 (message editing/deletion, replies, reactions, search, file size limits, encryption at rest/in transit).
- Call UX in DMs and groups (ringing vs joinable room, mute/deafen, per-user volume, webcam layout, push-to-talk vs VAD).
- LiveKit Rust SDK early verification probe (confirming clean build/link on Linux/Windows/macOS and checking hardware video codec behavior on Linux before committing to full implementation).
