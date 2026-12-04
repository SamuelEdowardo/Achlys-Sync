# AGENTS.md — RustMirror Lite Agent Rules

Aturan ini wajib dipatuhi oleh setiap AI coding agent atau kontributor yang bekerja pada repositori **RustMirror Lite**.

---

## 1. Project Identity & Scope

- **Aplikasi:** RustMirror Lite (v0.1.0) — aplikasi desktop Windows 10/11 (x86_64) native untuk screen mirroring & kontrol perangkat Android secara real-time.
- **Bahasa & Framework:** Rust (stable, MSVC toolchain) + `egui` / `eframe`.
- **Batas Perangkat:** Maksimal **1 perangkat Android aktif** per sesi.
- **Prioritas Utama:** Stabilitas koneksi (USB/Wi-Fi) dan video streaming ber-latency rendah harus selalu diprioritaskan di atas fitur tambahan.

### Out of Scope (Jangan Implementasikan di v0.1)

Jangan menambahkan fitur berikut kecuali diminta secara eksplisit untuk versi mendatang:
- Multi-device mirroring
- Cloud backend, cloud sync, user accounts, telemetry, atau online license verification
- Remote mirroring via jaringan publik
- Screen recording, file manager, atau application management
- Dukungan Linux, macOS, atau mobile app

---

## 2. Architecture & Technology Constraints

| Domain | Teknologi Wajib |
|---|---|
| GUI | `egui` / `eframe` |
| Async Runtime | `tokio` |
| Device Communication | ADB (`resources/adb/`) |
| Android Streaming Server | `scrcpy-server` (`resources/scrcpy-server`) |
| Video | H.264 via FFmpeg (`resources/ffmpeg/`) |
| Audio (Opsional) | Opus + `cpal` |
| Serialization & Logging | `serde` + `tracing` |

### Larangan Keras (Hard Prohibitions)

1. **NO Web Stacks:** Dilarang menggunakan Electron, React, WebView, atau runtime browser apa pun.
2. **NO Cloud / Internet Dependency:** Aplikasi harus 100% berfungsi offline setelah instalasi. Dilarang menambahkan panggilan HTTP/API eksternal, database remote, atau autentikasi eksternal.
3. **NO Decoding on GUI Thread:** Dilarang keras melakukan decoding video, I/O jaringan/socket, atau eksekusi proses ADB secara sinkron di main GUI thread (`egui` render loop).

---

## 3. Performance, Memory & Concurrency Rules

- **Bounded Channels Only:** Seluruh antrean paket dan frame antar task wajib menggunakan *bounded channels*. Dilarang menggunakan *unbounded buffers*.
- **Drop Stale Frames:** Jika decoder atau renderer tertinggal, selalu prioritaskan **frame terbaru** (drop frame lama) untuk menjaga latency di bawah target (< 100 ms) dan mencegah penumpukan memori.
- **Minimize Frame Copying:** Hindari alokasi memori berulang dan penyalinan buffer frame yang tidak perlu.
- **Task Isolation:** Video task, Decoder task, Audio task, ADB task, dan Input task harus berjalan terpisah. Pemrosesan audio tidak boleh memblokir atau memperlambat video rendering.
- **Hardware Acceleration:** Gunakan hardware video decoding bila tersedia dan didukung sistem, dengan fallback yang aman.

---

## 4. Session Lifecycle & Reliability Rules

- **Strict Cleanup:** Saat sesi mirroring berhenti atau aplikasi ditutup, **seluruh** resource wajib dibersihkan:
  - Hentikan proses `scrcpy-server` di perangkat Android.
  - Tutup socket video, audio, dan control.
  - Batalkan / hentikan seluruh background Tokio task.
- **Graceful Degradation:** Kode harus menangani tanpa panic/crash:
  - Kabel USB tercabut atau Wi-Fi terputus mendadak.
  - Kegagalan ADB, `scrcpy-server` crash, atau perangkat Android restart.
  - Error decoder H.264 atau audio yang tidak didukung perangkat/aplikasi.
  - Pairing Wi-Fi tidak valid.

---

## 5. Security, Privacy & Licensing Rules

- **ADB Security:** Gunakan ADB hanya melalui jalur lokal yang terotorisasi (RSA authorization). Jangan pernah membuka ADB server ke jaringan publik.
- **Credentials:** Jangan menyimpan pairing credentials (Wi-Fi pairing code/token) secara plaintext di disk atau log.
- **Input Validation:** Validasi seluruh input dari UI/frontend (IP address, port, pairing code, parameter bitrate/FPS) sebelum diteruskan ke ADB atau socket.
- **Zero Telemetry:** Jangan mengumpulkan atau mengirim data pengguna maupun metadata perangkat ke pihak eksternal.
- **Server & License Compliance:**
  - Kunci versi `scrcpy-server` agar kompatibel dengan protokol video/audio/control di client.
  - Perhatikan kewajiban lisensi **GPLv3** (`scrcpy-server`) dan lisensi **FFmpeg** saat membundel binary di `resources/`.

---

## 6. Code Organization

Pertahankan struktur modul berikut di bawah `src/`:

- `src/main.rs` — Entry point, inisialisasi logging (`tracing`), dan runtime.
- `src/app.rs` — State aplikasi utama dan integrasi GUI `egui`/`eframe`.
- `src/adb/` — `client.rs`, `discovery.rs`, `connection.rs` (deteksi perangkat, USB, Wi-Fi pairing).
- `src/mirror/` — `server.rs`, `protocol.rs`, `video.rs`, `decoder.rs` (manajemen `scrcpy-server` & video pipeline).
- `src/input/` — `controller.rs` (konversi koordinat viewer -> layar Android, mouse, keyboard, tombol navigasi).
- `src/audio/` — `decoder.rs`, `player.rs` (Opus decode & `cpal` playback).
- `src/state/` — `session.rs` (manajemen siklus hidup satu sesi aktif & cleanup).

---

## 7. Verification Expectations

Setiap perubahan fitur inti harus diverifikasi terhadap Acceptance Criteria di [docs/PRD.md](docs/PRD.md):
- Pastikan tidak ada memory leak pada sesi jangka panjang.
- Pastikan cleanup berjalan tuntas saat disconnect maupun close window.
- Pastikan fitur bekerja dalam kondisi tanpa koneksi internet (offline).
