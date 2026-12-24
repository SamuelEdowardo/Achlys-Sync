# Achlys Sync (v0.5.0)

Native Windows 10/11 (x86_64) desktop application for low-latency **Android** and **iPhone (iOS 17+)** screen mirroring (H.264 / H.265 with OpenGL YUV/NV12 GPU shader rendering), mouse/keyboard control, selectable Windows audio output, streamer controls, and Tri-Link USB + Wi-Fi + Bluetooth sync for Android. Offline-first with zero cloud backend, zero telemetry, and no web runtime.

## Quick Start for Users

1. **Install or Extract:**
   - **Installer:** Run `Achlys-Sync-Setup-0.5.0.exe` (no administrator privileges required) and launch **Achlys Sync** from the Start Menu or Desktop shortcut.
   - **Portable:** Extract `Achlys-Sync-0.5.0-win64-portable.zip` and double-click `AchlysSync.exe`.

2. **Connect Your Android Device (Android 10+):**
   - **USB:** Enable *USB Debugging* in Android Developer Options, plug in your USB cable, and tap **Allow** on the RSA debugging prompt.
   - **Tri-Link USB + Wi-Fi + Bluetooth (No IP Needed):** Plug in via USB and click **Combine USB + Wi-Fi (+BT)**. Achlys Sync detects Wi-Fi and active Bluetooth PAN tethering automatically. When both USB and Wi-Fi are connected, **Dual-Link Offload** keeps Video + Control on USB while offloading Audio to Wi-Fi concurrently, with automatic link failover if a link drops.
   - **Wi-Fi Auto-Discovery (No USB / No IP Needed):** On Android 11+, open *Settings > Developer options > Wireless debugging*. Your phone appears automatically in **Wireless & Bluetooth Links** via mDNS. Click **Connect** (or **Pair** and enter only the 6-digit pairing code).

3. **Connect Your iPhone (USB, iOS 17+ — tested on iPhone 12 iOS 27.2 / 24B119):**
   - Plug in via Lightning/USB cable, unlock your iPhone, and tap **Trust** on the first pairing (pairing records are stored securely per-user under `%APPDATA%\AchlysSync\pairing\` with restricted permissions).
   - **Developer Mode:** If Developer Mode is off, Achlys Sync sends the reveal request via `com.apple.amfi.lockdown` and guides you to enable *Settings > Privacy & Security > Developer Mode*.
   - **Developer Disk Image (DDI):** Never bundled in the installer and never downloaded silently. When needed, Achlys Sync asks for explicit consent (showing source, size, destination `%APPDATA%\AchlysSync\ddi\<build>\`, and Apple TSS note), verifies SHA-256 checksums, or lets you **Import DDI Folder...** manually.
   - **Video, Control & Rotation:** Plaintext HEVC video over CoreDevice `DisplayService` (D3D11VA/DXVA2), live orientation polling (`SpringBoardServices`), HID touch/swipe/keyboard/Home control, and automatic USB unplug/replug reconnect.
   - **iOS System Audio & Routing:** Raw **AAC-ELD (48 kHz stereo, 480 samples/frame)** decoded via bundled FFmpeg and played through `cpal`. Choose live between:
     - **Suara di PC saja** *(default)* — lowers the iPhone speaker to 0 via HID Volume Down (`0x0C/0xEA` × 16) while keeping pre-volume PC audio at full level; restores ~50% (Volume Up × 8) on Stop/mode switch *(note: iOS does not allow reading exact pre-session volume or sending restore commands after a sudden cable unplug)*.
     - **Suara di PC dan iPhone** — plays audio on both.
     - **Suara di iPhone saja** — silences PC mirror audio while the iPhone plays normally.

4. **Start Mirroring & Streamer Controls:** Click **Start Mirroring** (Android up to 120 FPS on 120Hz+ displays). Use **Stream Mode (`F10` / `Ctrl+Shift+S`, clean windowed view for OBS)**, **To Back (`Ctrl+Shift+H`, OBS Background Mode behind other apps so OBS Window Capture stays live)**, **Fullscreen (`F11` / `Ctrl+Shift+F`)**, **Fit Window**, **Lock Input (`Ctrl+Shift+L`)**, **Privacy Shield (`Ctrl+Shift+B`)**, **Phone Screen Off** *(Android)*, **Paste Clip (`Ctrl+Shift+V`)** *(Android)*, **Always on Top (`Ctrl+Shift+T`)**, **Mute (`Ctrl+M`)**, **Reset Video**, and **Perf** (real-time offline pipeline telemetry & anonymized JSON snapshot export).

## Project Structure

- `src/main.rs` : Application entry point, logging (`tracing`), Tokio runtime, embedded Achlys Sync icon, and `eframe` window
- `src/app.rs` & `src/app/` : Modular `egui`/`eframe` desktop UI (`theme.rs`, `header.rs`, `devices.rs`, `viewer.rs`, `settings.rs`)
- `src/win32_window.c` : Native Win32 window Z-order helper (`To Back` / Background Mode) and folder picker (`IFileOpenDialog`) for manual DDI import
- `src/adb/` : ADB client, zero-IP mDNS, Windows Bluetooth API integration (`bt_bridge.c`), BT PAN / Wi-Fi / USB discovery, and RTT latency checks
- `src/ios/` : Isolated iOS backend (`idevice =0.1.68`): USB discovery, AMFI Developer Mode check/reveal, persistent pairing, explicit DDI downloader/verifier (`ddi.rs`), CoreDevice `DisplayService` HEVC + RTCP keepalive (`session.rs`), AAC-ELD audio pipeline (`audio.rs`), and UniversalHID / Indigo control (`hid.rs`)
- `src/mirror/` : Pinned `scrcpy-server` v5.0.1 launcher, binary protocol, H.264/H.265 receiver with PacketPool, FFmpeg hardware/software video & audio bridge (`ffmpeg_bridge.c`), and OpenGL YUV/NV12 fragment shader renderer
- `src/input/` : Aspect-ratio viewer mapping, portrait/landscape inverse-rotation mapping for iOS HID, input lock mode, pointer state cleanup guards, and non-blocking mouse/touch/keyboard forwarding
- `src/audio/` : Android Opus decoding, shared Windows `cpal` audio output device (`AudioPlayer`), high-watermark drift trim, and latency buffer tuning
- `src/state/` : Unified `DeviceBackend` seam (`backend.rs`), single active session lifecycle, lock-free pipeline/Win32 metrics (`metrics.rs`), settings persistence including `IosAudioRouting`, Dual-Link Offload + failover, and deterministic cleanup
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

Achlys Sync is licensed under the GNU General Public License v3.0 or later (GPL-3.0-or-later). See [LICENSE](LICENSE) for the full license text.

- **scrcpy-server (v5.0.1):** Included in `resources/scrcpy-server` under Apache-2.0 / GPLv3 notices (`resources/scrcpy-server.LICENSE.txt`).
- **FFmpeg (9.1 shared):** Bundled in `resources/ffmpeg/` under **GPLv3** (`resources/ffmpeg/LICENSE`).
- **Android Platform Tools (ADB):** Bundled in `resources/adb/` (`resources/adb/NOTICE.txt`).
- **idevice (`=0.1.68`):** MIT licensed Rust crate for iOS USB/CoreDevice/DisplayService/HID communication.

### Dukungan

Jika Achlys Sync bermanfaat bagi Anda, Anda dapat mendukung pengembangannya melalui Saweria:

[Dukung achlysmoros | Saweria](https://saweria.co/achlysmoros)
