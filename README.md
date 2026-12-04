# Achlys Sync (v0.1.0)

Native Windows 10/11 (x86_64) desktop application for low-latency Android screen mirroring, mouse/keyboard control, and zero-IP hybrid USB + Wi-Fi sync. Fully offline with zero cloud dependencies.

## Quick Start for Users

1. **Install or Extract:**
   - **Installer:** Run `Achlys-Sync-Setup-0.1.0.exe` (no administrator privileges required) and launch **Achlys Sync** from the Start Menu or Desktop shortcut.
   - **Portable:** Extract `Achlys-Sync-0.1.0-win64-portable.zip` and double-click `AchlysSync.exe`.
2. **Connect Your Android Device (Android 10+):**
   - **USB:** Enable *USB Debugging* in Android Developer Options, plug in your USB cable, and tap **Allow** on the RSA debugging prompt.
   - **Wi-Fi via USB Hybrid (No IP Needed):** Plug in your phone via USB and click **Enable Wi-Fi via USB**. Achlys Sync detects your phone's LAN address over USB, activates wireless ADB automatically, and keeps both **USB** and **Wi-Fi** active together so you can switch links anytime or unplug USB mid-session with automatic Wi-Fi failover.
   - **Wi-Fi Auto-Discovery (No USB / No IP Needed):** On Android 11+, open *Settings > Developer options > Wireless debugging*. Your phone appears automatically in **Wireless Sync** via mDNS. Click **Connect** (or **Pair** and enter only the 6-digit pairing code).
3. **Start Mirroring:** Click **Start Mirroring** to stream your device screen and control it using mouse, touch-drag simulation, keyboard, and the Home/Back/Recent Apps controls.

## Project Structure

- `src/main.rs` : Application entry point, logging (`tracing`), Tokio runtime, embedded Achlys Sync icon, and `eframe` window
- `src/app.rs` : `egui`/`eframe` desktop UI (Header with Achlys Sync logo, Device Connection & Hybrid USB/Wi-Fi Panel, Mirror Viewer, Settings)
- `src/adb/` : ADB client, zero-IP mDNS & USB+Wi-Fi discovery, and input-validated connections
- `src/mirror/` : Pinned `scrcpy-server` v5.0.1 launcher, binary protocol, H.264 stream receiver, and FFmpeg hardware/software decoder
- `src/input/` : Aspect-ratio viewer mapping and non-blocking mouse/touch/keyboard forwarding
- `src/audio/` : Optional Opus stream decoding and `cpal` Windows audio output
- `src/state/` : Single active session lifecycle, hybrid USB/Wi-Fi failover, deterministic cleanup, and local user preferences
- `assets/` : Achlys Sync app icon assets (`.ico` + `.png` + `.rgba`)
- `resources/` : Bundled ADB, pinned `scrcpy-server` (`5.0.1`), and FFmpeg runtime libraries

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
