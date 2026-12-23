# Changelog

All notable changes to **Achlys Sync** are documented in this file.

## [0.5.0] - 2026-12-23

Added native **iPhone / iOS (USB, iOS 17+)** mirroring, control, explicit DDI downloader, and system audio routing alongside the existing Android backend. Android behavior, toolbar, Tri-Link/Dual-Link, and audio remain unchanged.

### iOS Mirroring Backend (`src/ios/`)
- **USB CoreDevice `DisplayService` Streaming:** Plaintext HEVC (H.265) video over RemoteXPC tunnel (`idevice =0.1.68`, isolated to `src/ios/`) decoded into the shared `LatestFrameSlot` via FFmpeg (D3D11VA/DXVA2) and OpenGL YUV/NV12 shader renderer.
- **AMFI Developer Mode Check & Reveal:** Detects Developer Mode status and sends reveal requests via `com.apple.amfi.lockdown` with clear UI guidance.
- **Persistent Per-User Pairing & Auto-Reconnect:** Stores pairing records per-user under `%APPDATA%\AchlysSync\pairing\` with restricted ACLs, detects USB unplug/replug automatically, and recovers sessions without re-prompting Trust.
- **Explicit DDI Downloader & Manual Import (`src/ios/ddi.rs`):** Consent modal before downloading (source, size, `%APPDATA%\AchlysSync\ddi\<build>\`, TSS note), streaming HTTPS `.part` downloads with SHA-256 + size verification and atomic rename, plus Win32 folder picker for manual DDI import (`IFileOpenDialog`).
- **HID Control & Live Rotation (`src/ios/hid.rs`, `src/input/controller.rs`):** Touch/swipe/drag, keyboard typing, and Indigo Home button (Back/Recent omitted in iOS mode), `SpringBoardServices` live orientation polling with portrait/landscape inverse coordinate mapping, and pointer state cleanup guards across lock, rotation/resize, overlay hover, and privacy shield.
- **Swipe Reliability Fixes:** Release at actual `Up` coordinate, send final `CONTACT` before `RELEASE` (matching `idevice::drag`), release orphaned contacts before new `DOWN`, and log `dropped_moves`.

### iOS System Audio & Routing (`src/ios/audio.rs`, `src/mirror/ffmpeg_bridge.c`)
- **AAC-ELD 48 kHz Stereo Pipeline:** Extended `ffmpeg_bridge.c` with `rm_audio_decoder_create_ext` for raw AAC-ELD (`PT=101`, `AudioSpecificConfig=[0xF8, 0xE6, 0x50, 0x00]`, 480 samples / 10 ms) feeding the shared `cpal` `AudioPlayer` with drift high-watermark trimming and isolated error handling (audio failures never kill video).
- **Audio Routing Modes (Saved in `settings.json`):**
  - **Suara di PC saja** *(default)*: lowers iPhone speaker to 0 via HID Volume Down (`0x0C/0xEA` × 16) while keeping pre-volume PC audio at full level; restores ~50% (Volume Up × 8) on Stop/mode switch.
  - **Suara di PC dan iPhone**: audio plays on both.
  - **Suara di iPhone saja**: PC mirror audio stopped while iPhone plays normally.
- Shared `Audio: On/Off`, `Mute`/`Unmute`, `Vol` slider, `Ctrl+M` shortcut, honest footer audio status, and `AAC-ELD` telemetry in **Perf**.

### Verification
- `cargo fmt --check`: passed (0 diffs)
- `cargo clippy --all-targets -- -D warnings`: passed (0 warnings)
- `cargo test`: **51/51** passed (`27` lib, `15` core, `9` reliability)
- Physically verified on iPhone 12 (`iOS 27.2`, `24B119`, Lightning USB): video, swipe, audio, and `Suara di PC saja` routing confirmed.

## [0.4.0] - 2026-12-05

Reliability, performance instrumentation, security hardening, and release quality update. Strictly offline-first with zero telemetry, cloud, or web dependencies.

### Security Hardening
- **Safe DLL & Resource Loading:** Replaced bare `LoadLibraryW` and process-global `SetDllDirectoryW` calls in `src/mirror/ffmpeg_bridge.c` and `src/adb/bt_bridge.c` with explicit `LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32` / `LOAD_LIBRARY_SEARCH_SYSTEM32` loading and cleanup on partial init failure (`cleanup_ffmpeg_modules`).
- **Removed Untrusted Binary Discovery:** Removed relative CWD (`resources\...`) and unscoped system `PATH` fallback for ADB and FFmpeg binaries in `src/adb/client.rs` and `src/mirror/ffmpeg_bridge.c`. Runtime assets now resolve relative to the signed/installed executable directory (plus explicit `target\` dev workspace checks when `Cargo.toml` is present).
- **Integer Overflow & Slice Bounds Hardening:** Added `RM_MAX_FRAME_DIM` (8192 px), `RM_MAX_FRAME_BYTES` (128 MiB), `RM_MAX_MEDIA_BYTES` (32 MiB), and negative/short `src_stride` guards in `src/mirror/ffmpeg_bridge.c`, alongside `c_int::try_from` and checked arithmetic in `src/mirror/decoder.rs` and `src/mirror/gl_renderer.rs`.
- **Tightened Input Validation & Secret Zeroization:** Disallowed leading `-`, leading `.`, `..`, underscores in host labels, and control characters in `validate_ip_or_host` and `validate_serial` (`src/adb/connection.rs`). Added volatile memory wiping (`zeroize_bytes`, `zeroize_string`) for wireless pairing codes across UI cancel/switch/pair/exit transitions and ADB pairing stdin buffers.
- **Process Ownership:** Applied `kill_on_drop(true)` to ADB child process invocations in `src/adb/client.rs` and checked absolute path existence before `kill_server_blocking`.

### Reliability Engineering
- **Bounded Deterministic Session Cleanup:** Bounded `SessionManager::stop_session_sync` wait time (350 ms) with explicit coordinator abort fallback on stall so window close and disconnect never block the `egui` UI thread or orphan tasks.
- **Scrcpy Server Launch Cancellation Guard:** Added RAII `LaunchCleanupGuard` in `src/mirror/server.rs` so cancelling mid-launch terminates child processes, aborts log readers, removes ADB forward tunnels, and issues remote `kill_remote_scrcpy_scid`.
- **Video Pipeline Recovery & Backpressure:** Recycled superseded SPS/PPS config packets back to `PacketPool` cleanly (`ConfigPacketMerger::replace_config` / `take_config`), bounded stalled non-keyframe sends with 350 ms timeout before returning buffers to `PacketPool`, added explicit `VideoEvent::FlushDecoder`, and implemented automatic mid-stream D3D11VA/DXVA2-to-software decoder fallback after 12 consecutive errors (`HW_MIDSTREAM_ERROR_FALLBACK_THRESHOLD`) with `BridgeCallbackState::Drop` spare buffer return.
- **OpenGL & Win32 Robustness:** Added automatic OpenGL shader/texture recovery reset after 3 consecutive GL errors (`src/mirror/gl_renderer.rs`) and desktop/enabled window validation before `HWND_BOTTOM` placement (`rm_send_window_to_back` in `src/win32_window.c`).
- **Audio Drift Safeguards:** Added >85% ring buffer high-watermark trim safeguard in `src/audio/player.rs` so clock drift never accumulates multi-second audio lag while preserving zero audio-thread allocation and non-blocking isolation from video.

### Performance Instrumentation & Benchmarking
- **Lock-Free Pipeline & Process Telemetry (`src/state/metrics.rs`, `src/win32_window.c`):** Added relaxed atomic counters across video receive/decode/render FPS, stale drops, backpressure drops, decode/presentation intervals, `PacketPool` reuse %, GL resets, HW->SW fallbacks, audio occupancy/underruns/overflows/estimated latency, plus zero-dependency Win32 process CPU %, RAM working/private commit MB, and thread count (`rm_query_process_metrics`).
- **Viewer Perf Strip & Offline Snapshot Export:** Added a **Perf** toggle and **Save Snapshot** action in the viewer bottom bar (`src/app/viewer.rs`) exporting anonymized JSON metrics (`BenchmarkSnapshot`, zero serials) to `%APPDATA%\AchlysSync\benchmarks\`.

### Testing, Code Quality & CI
- **Clean Architecture & Zero Lint Overrides:** Removed legacy `#[allow(...)]` attributes, extracted `VideoReceiver::run_stream` and `AudioPipeline::run_stream` over `AsyncRead` for in-memory duplex testing, and enforced `cargo fmt --check` and `cargo clippy --all-targets -- -D warnings`.
- **Expanded Automated Suite (`tests/reliability_tests.rs`):** Added 9 automated tests covering validation/zeroization, malformed & oversized scrcpy headers, in-memory socket cancellation/EOF/backpressure, concurrent `LatestFrameSlot` + `PacketPool` accounting, corrupt H.264 decoder recovery, audio unavailability/drop, repeated session restarts, and Win32 telemetry/snapshot serialization.
- **Windows GitHub Actions CI (`.github/workflows/ci.yml`):** Automated formatting, strict clippy, hardware-independent test suites, and Windows x86_64 release builds.

## [0.3.0] - 2026-12-04

- Modularized UI under `src/app/` (`theme.rs`, `header.rs`, `devices.rs`, `viewer.rs`, `settings.rs`) and extracted Dual-Link/failover orchestration methods in `src/state/session.rs`.
- Added OBS Background Mode (`To Back`, `Ctrl+Shift+H`) using `SetWindowPos(..., HWND_BOTTOM, ...)` so OBS Window Capture stays live behind other desktop windows without taskbar-minimizing.
- Upgraded `scrcpy-server` 5.0.1 and FFmpeg 9.1 integration (`D3D11VA` / `DXVA2` with OpenGL YUV/NV12 shaders) alongside Tri-Link USB + Wi-Fi + Bluetooth PAN grouping and Dual-Link Audio Offload.

## [0.2.0] - 2026-12-03

- Added streamer controls (`Stream Mode`, `Fullscreen`, `Lock Input`, `Privacy Shield`, `Phone Screen Off`, `Paste Clip`, `Reset Video`, `Always on Top`).
- Added selectable Windows audio output device and Opus playback (`cpal` + `ringbuf`).
- Added Dark/Light theme support and settings persistence (`%APPDATA%\AchlysSync`).

## [0.1.0] - 2026-12-02

- Initial native Windows Rust release (`egui`/`eframe` + `tokio` + ADB + `scrcpy-server` + FFmpeg) for 1-device USB/Wi-Fi mirroring and touch/keyboard input control.
