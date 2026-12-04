# System Architecture — RustMirror Lite

Dokumen ini menjelaskan arsitektur teknis, model konkurensi, aliran data, dan struktur modul **RustMirror Lite**.

---

## 1. Technology Stack

| Component | Technology | Responsibility |
|---|---|---|
| Core | Rust | Application logic |
| GUI | `egui` / `eframe` | Native desktop interface |
| Device Communication | ADB | Android communication (USB & Wi-Fi) |
| Async Runtime | Tokio | Asynchronous I/O & task orchestration |
| Video Server | `scrcpy-server` | Android screen & audio capture |
| Video Codec | H.264 | Video streaming |
| Video Decoder | FFmpeg | Video decoding (HW/SW) |
| Audio Codec | Opus | Audio decoding |
| Audio Output | CPAL | Cross-platform/Windows audio playback |
| Serialization | Serde | Data & config serialization |
| Logging | Tracing | Structured application logging |

---

## 2. Architecture Principles

- **Native Desktop Only:** Tidak menggunakan Electron, React, atau WebView.
- **100% Offline & Local:** Tidak ada cloud backend, database remote, atau external API dependency.
- **Modular Rust Architecture:** Pemisahan tanggung jawab yang tegas per domain (`adb`, `mirror`, `input`, `audio`, `state`).
- **Asynchronous & Non-Blocking I/O:** Seluruh komunikasi ADB dan socket berjalan di atas Tokio.
- **Zero-Waste Memory & Frame Handling:** Alokasi memori minimal, hindari frame copying berulang, dan gunakan hardware acceleration bila didukung.

---

## 3. Android Server Strategy

RustMirror Lite menggunakan Android server yang kompatibel dengan `scrcpy`:

- Binary `scrcpy-server` didorong (push) dari PC ke perangkat Android melalui ADB saat sesi dimulai.
- Server dijalankan ketika mirroring dimulai dan **wajib dihentikan** ketika sesi berakhir atau aplikasi ditutup.
- Versi `scrcpy-server` dikunci (*pinned*) terhadap implementasi protokol video, audio, dan control di desktop client.
- **Kewajiban Lisensi:** Lisensi **GPLv3** (`scrcpy-server`) dan kewajiban distribusi FFmpeg harus diperiksa sebelum rilis.

---

## 4. System Architecture Overview

```text
+--------------------------------------+
|          RustMirror Lite GUI         |
|             egui / eframe            |
+------------------+-------------------+
                   |
+------------------v-------------------+
|              Rust Core               |
|                                      |
|  +--------------+  +---------------+ |
|  | ADB Manager  |  | Input Manager | |
|  +--------------+  +---------------+ |
|                                      |
|  +--------------+  +---------------+ |
|  | Video Engine |  | Audio Engine  | |
|  +--------------+  +---------------+ |
|                                      |
|          Session Manager             |
+------------------+-------------------+
                   |
+------------------v-------------------+
|                 ADB                  |
+------------------+-------------------+
                   |
+------------------v-------------------+
|          Android Server              |
|                                      |
| Video Stream | Audio | Control       |
+------------------+-------------------+
                   |
+------------------v-------------------+
|             Android Device           |
+--------------------------------------+
```

---

## 5. Thread & Task Management

| Thread / Task | Responsibility |
|---|---|
| **Main Thread** | GUI rendering (`egui` / `eframe`) — tidak boleh diblokir |
| **ADB Task** | Device discovery, USB/Wi-Fi connection, server lifecycle |
| **Video Task** | Penerimaan paket video H.264 melalui socket |
| **Decoder Task** | Decoding H.264 (FFmpeg) menjadi frame siap render |
| **Audio Task** | Penerimaan stream Opus, decoding, dan playback via CPAL |
| **Input Task** | Penerusan event mouse, keyboard, dan tombol navigasi ke control socket |

### Aturan Konkurensi & Buffer

- **Isolasi Video & Audio:** Video dan audio berjalan di task independen agar pemrosesan audio tidak pernah menghambat rendering video.
- **Bounded Channels:** Semua channel antar task harus memiliki kapasitas terbatas (*bounded*) untuk mencegah memory bloat.
- **Latest-Frame Priority:** Jika decoder atau GUI renderer tertinggal, frame lama harus di-drop dan hanya frame terbaru yang diprioritaskan.

---

## 6. Data Flow

1. **Discovery:** ADB Task mendeteksi perangkat Android (USB atau Wi-Fi).
2. **Start Session:** Pengguna memulai mirroring melalui GUI.
3. **Deploy Server:** Rust Core mengirimkan `scrcpy-server` ke perangkat Android via ADB dan menjalankannya.
4. **Capture:** Android server memulai screen capture (dan audio capture jika diaktifkan).
5. **Stream Reception:** Video Task menerima paket H.264 melalui socket.
6. **Decoding:** Decoder Task memproses paket H.264 menjadi frame.
7. **Frame Delivery:** Frame terbaru dikirim melalui bounded channel ke GUI.
8. **Rendering:** Main Thread (`egui`) merender frame ke `Mirror Viewer` dengan aspect ratio terjaga.
9. **Input Forwarding:** Input pengguna pada `Mirror Viewer` dikonversi ke koordinat Android dan dikirim melalui Input Task ke control socket.
10. **Audio Pipeline (Opsional):** Jika diaktifkan, Audio Task menerima stream Opus, mendekode, dan memutarnya melalui CPAL secara terpisah.

---

## 7. Project Structure

```text
rustmirror-lite/
│
├── src/
│   ├── main.rs
│   ├── app.rs
│   │
│   ├── adb/
│   │   ├── mod.rs
│   │   ├── client.rs
│   │   ├── discovery.rs
│   │   └── connection.rs
│   │
│   ├── mirror/
│   │   ├── mod.rs
│   │   ├── server.rs
│   │   ├── protocol.rs
│   │   ├── video.rs
│   │   └── decoder.rs
│   │
│   ├── input/
│   │   ├── mod.rs
│   │   └── controller.rs
│   │
│   ├── audio/
│   │   ├── mod.rs
│   │   ├── decoder.rs
│   │   └── player.rs
│   │
│   └── state/
│       ├── mod.rs
│       └── session.rs
│
├── resources/
│   ├── adb/
│   ├── ffmpeg/
│   └── scrcpy-server
│
├── tests/
├── Cargo.toml
└── README.md
```
