# Achlys Sync (v0.4.0)

Native Windows 10/11 (x86_64) desktop application for low-latency Android screen mirroring (up to 120 FPS / H.264 & H.265 with OpenGL YUV/NV12 GPU shader rendering), mouse/keyboard control, selectable Windows audio output, streamer controls, and Tri-Link USB + Wi-Fi + Bluetooth sync. Fully offline with zero cloud dependencies.

## Quick Start for Users

1. **Install or Extract:**
   - **Installer:** Run `Achlys-Sync-Setup-0.4.0.exe` (no administrator privileges required) and launch **Achlys Sync** from the Start Menu or Desktop shortcut.
   - **Portable:** Extract `Achlys-Sync-0.4.0-win64-portable.zip` and double-click `AchlysSync.exe`.
2. **Connect Your Android Device (Android 10+):**
   - **USB:** Enable *USB Debugging* in Android Developer Options, plug in your USB cable, and tap **Allow** on the RSA debugging prompt.
   - **Tri-Link USB + Wi-Fi + Bluetooth (No IP Needed):** Plug in via USB and click **Combine USB + Wi-Fi (+BT)**. Achlys Sync detects Wi-Fi and active Bluetooth PAN tethering automatically. When both USB and Wi-Fi are connected, **Dual-Link Offload** keeps Video + Control on USB while offloading Audio to Wi-Fi concurrently, with automatic link failover if a link drops.
   - **Wi-Fi Auto-Discovery (No USB / No IP Needed):** On Android 11+, open *Settings > Developer options > Wireless debugging*. Your phone appears automatically in **Wireless & Bluetooth Links** via mDNS. Click **Connect** (or **Pair** and enter only the 6-digit pairing code).
3. **Start Mirroring & Streamer Controls:** Click **Start Mirroring** to stream your device up to 120 FPS (requires a 120Hz+ Android display and monitor). Use **Stream Mode (`F10` / `Ctrl+Shift+S`, clean windowed view for OBS)**, **To Back (`Ctrl+Shift+H`, OBS Background Mode: moves the clean window behind other apps without taskbar-minimizing so OBS Window Capture stays 100% live; restore from the Windows taskbar anytime)**, **Fullscreen (`F11` / `Ctrl+Shift+F`, borderless fullscreen with no title bar; exit with `Esc` or top-right hover button)**, **Fit Window**, **Lock Input (`Ctrl+Shift+L`)**, **Privacy Shield (`Ctrl+Shift+B`)**, **Phone Screen Off**, **Paste Clip (`Ctrl+Shift+V`)**, **Always on Top (`Ctrl+Shift+T`)**, **Mute (`Ctrl+M`)**, **Reset Video**, and **Perf** (real-time offline pipeline telemetry & anonymized benchmark JSON snapshot export).

## Project Structure

- `src/main.rs` : Application entry point, logging (`tracing`), Tokio runtime, embedded Achlys Sync icon, and `eframe` window
- `src/app.rs` & `src/app/` : Modular `egui`/`eframe` desktop UI (`theme.rs`, `header.rs`, `devices.rs`, `viewer.rs`, `settings.rs`)
- `src/win32_window.c` : Native Win32 window Z-order helper (`To Back` / Background Mode for OBS Window Capture)
- `src/adb/` : ADB client, zero-IP mDNS, Windows Bluetooth API integration (`bt_bridge.c`), BT PAN / Wi-Fi / USB discovery, and RTT latency checks
- `src/mirror/` : Pinned `scrcpy-server` v5.0.1 launcher (supporting dual-link Video+Control / Audio-only split scopes), binary protocol, H.264/H.265 receiver with PacketPool, FFmpeg hardware/software decoder, and OpenGL YUV/NV12 fragment shader renderer
- `src/input/` : Aspect-ratio viewer mapping, input lock mode, display power/clipboard/reset controls, and non-blocking mouse/touch/keyboard forwarding
- `src/audio/` : Optional Opus stream decoding, selectable Windows `cpal` audio output device, and latency buffer tuning
- `src/state/` : Single active session lifecycle, lock-free pipeline/Win32 metrics (`metrics.rs`), concurrent USB + Wi-Fi Dual-Link Offload + link failover, deterministic cleanup, and quality presets
- `assets/` : Achlys Sync app icon assets (`.ico` + `.rgba`)
- `resources/` : Bundled ADB, pinned `scrcpy-server` (`5.0.1`), and FFmpeg runtime libraries (`9.1`)
- `CHANGELOG.md` : Version history and release notes

## Building from Source (Windows 10/11 x64)

Prerequisites:
- Rust stable (`x86_64-pc-windows-msvc`)
- Visual Studio Build Tools (MSVC C++ + Windows SDK)
- Inno Setup 6 (optional, for building the `.exe` installer)

Build and package:

```powershell
cargo test
.\scripts\build-dist.ps1
```

## Licensing & Bundled Components

- **scrcpy-server (v5.0.1):** Included in `resources/scrcpy-server` under Apache-2.0 / GPLv3 notices (`resources/scrcpy-server.LICENSE.txt`).
- **FFmpeg (9.1 shared):** Bundled in `resources/ffmpeg/` under **GPLv3** (`resources/ffmpeg/LICENSE`).
- **Android Platform Tools (ADB):** Bundled in `resources/adb/` (`resources/adb/NOTICE.txt`).


### Dukungan

Jika Achlys Sync bermanfaat bagi Anda, Anda dapat mendukung pengembangannya melalui Saweria:

[Dukung achlysmoros | Saweria](https://saweria.co/achlysmoros)
