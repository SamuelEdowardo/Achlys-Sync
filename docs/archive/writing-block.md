# PRODUCT REQUIREMENTS DOCUMENT (PRD)
# RustMirror Lite

**Version:** 0.1.0  
**Status:** Development Specification  
**Platform:** Windows 10/11 (64-bit)  
**Application Type:** Native Desktop Application  
**Primary Language:** Rust  
**Last Updated:** 4 December 2026

---

## 1. Product Overview

### 1.1 Product Description

RustMirror Lite adalah aplikasi desktop Windows untuk melakukan screen mirroring perangkat Android ke komputer secara real-time.

Aplikasi dikembangkan menggunakan Rust dengan pendekatan native desktop GUI untuk menghasilkan aplikasi yang ringan, responsif, dan efisien dalam penggunaan CPU dan RAM.

RustMirror Lite terinspirasi dari scrcpy, tetapi memiliki desktop client, antarmuka, manajemen koneksi, dan pengelolaan streaming yang dikembangkan sendiri.

Aplikasi menggunakan ADB sebagai jalur komunikasi dengan perangkat Android serta scrcpy-compatible Android server sebagai komponen streaming pada perangkat.

### 1.2 Product Vision

Membangun aplikasi screen mirroring Android ke Windows yang:

- Ringan dan cepat.
- Tidak membutuhkan server cloud.
- Tidak membutuhkan akun pengguna.
- Dapat digunakan tanpa koneksi internet.
- Mendukung koneksi USB dan Wi-Fi.
- Mendukung kontrol Android menggunakan mouse dan keyboard.
- Mendukung audio forwarding secara opsional.
- Memiliki antarmuka sederhana dan mudah digunakan.

### 1.3 Product Goals

1. Menghasilkan aplikasi desktop native berbasis Rust.
2. Meminimalkan penggunaan resource komputer.
3. Menyediakan screen mirroring dengan latency rendah.
4. Mendukung resolusi native perangkat Android.
5. Menghasilkan installer Windows yang dapat digunakan secara offline.
6. Tidak membutuhkan deployment, hosting, maupun backend eksternal.

---

## 2. Target Platform

| Parameter | Spesifikasi |
|---|---|
| Operating System | Windows 10 / Windows 11 |
| Architecture | x86_64 |
| Application Framework | egui / eframe |
| Programming Language | Rust |
| Connection | USB / Wi-Fi |
| Device Limit | 1 Android device |
| Default Resolution | Native resolution |
| Audio | Optional |
| Deployment | Local installation |
| Internet Requirement | Not required for normal usage |

### 2.1 Android Compatibility

Target kompatibilitas:

- Android 10 atau lebih baru sebagai target pengujian.
- USB debugging.
- Wireless debugging pada perangkat yang mendukungnya.
- ADB-compatible Android devices.

Catatan: Kompatibilitas aktual perlu diuji pada berbagai vendor dan versi Android.

---

## 3. Technology Stack

| Component | Technology | Responsibility |
|---|---|---|
| Core | Rust | Application logic |
| GUI | egui / eframe | Desktop interface |
| Device Communication | ADB | Android communication |
| Async Runtime | Tokio | Asynchronous processing |
| Video Server | scrcpy-server | Android screen capture |
| Video Codec | H.264 | Video streaming |
| Video Decoder | FFmpeg | Video decoding |
| Audio Codec | Opus | Audio decoding |
| Audio Output | CPAL | Audio playback |
| Serialization | Serde | Data serialization |
| Logging | Tracing | Application logging |

### 3.1 Architecture Principles

- Native desktop application.
- No Electron.
- No React or WebView dependency.
- No cloud backend.
- No external API dependency.
- Modular Rust architecture.
- Asynchronous I/O.
- Hardware acceleration when supported.
- Minimal memory allocation and unnecessary frame copying.

### 3.2 Android Server Strategy

RustMirror Lite menggunakan scrcpy-compatible Android server.

Ketentuan:

- Server dikirim dari PC ke Android melalui ADB.
- Server dijalankan ketika mirroring dimulai.
- Server dihentikan ketika sesi berakhir.
- Versi server dikunci dengan implementasi desktop client.
- Protokol video, audio, dan control harus kompatibel.
- Lisensi GPLv3 dan kewajiban distribusi harus diperiksa sebelum rilis.

---

## 4. Functional Requirements

### FR-01: Device Detection

Aplikasi harus dapat:

- Mendeteksi perangkat Android melalui ADB.
- Mengidentifikasi perangkat yang terhubung.
- Membaca informasi perangkat.
- Menampilkan status koneksi.
- Mendeteksi perangkat yang terputus.
- Membatasi satu perangkat aktif.

Informasi perangkat minimal:

- Device model.
- Android version.
- Device identifier.
- Connection type.
- Screen resolution.
- Connection status.

### FR-02: USB Connection

Aplikasi harus mendukung:

- Deteksi perangkat melalui USB.
- USB debugging.
- Konfirmasi RSA authorization.
- Menjalankan ADB commands.
- Memulai dan menghentikan sesi mirroring.
- Menangani perangkat yang terputus.

### FR-03: Wireless Connection

Aplikasi harus mendukung:

- Android Wireless Debugging pairing.
- Pairing code.
- Pairing port.
- ADB wireless connection.
- Koneksi melalui IP address dan port.
- Disconnect dan reconnect.
- Monitoring status koneksi.

Wireless debugging harus menggunakan mekanisme pairing resmi Android yang didukung perangkat.

### FR-04: Screen Mirroring

Aplikasi harus mampu:

- Menampilkan layar Android secara real-time.
- Menggunakan resolusi native sebagai default.
- Menampilkan rasio layar sesuai perangkat.
- Menjaga kualitas gambar.
- Mengatur orientasi layar.
- Menangani perubahan resolusi.
- Menghentikan streaming ketika sesi ditutup.

Target konfigurasi:

| Parameter | Default |
|---|---|
| Resolution | Native |
| FPS | 60 FPS target |
| Video Codec | H.264 |
| Bitrate | Adaptive / configurable |
| Scaling | Aspect ratio preserved |
| Hardware Encoding | When supported |
| Hardware Decoding | When supported |

### FR-05: Device Control

Pengguna dapat mengontrol Android melalui komputer.

Fitur:

- Mouse movement.
- Mouse click.
- Mouse scroll.
- Keyboard input.
- Touch simulation.
- Home button.
- Back button.
- Recent Apps button.

Input harus dikonversi berdasarkan koordinat layar Android yang sebenarnya, bukan hanya ukuran viewer di Windows.

### FR-06: Audio Forwarding

Audio bersifat opsional.

Fitur:

- Mengaktifkan audio forwarding.
- Menonaktifkan audio forwarding.
- Menerima audio stream dari Android.
- Mendekode audio.
- Memutar audio melalui output Windows.
- Mengatur volume.
- Menghentikan audio ketika sesi ditutup.

Audio forwarding memiliki keterbatasan berdasarkan versi Android dan kebijakan aplikasi sumber.

### FR-07: Session Management

Aplikasi harus memiliki satu sesi perangkat aktif.

Sesi mencakup:

- Device connection.
- Video stream.
- Audio stream.
- Input control.
- Session status.
- Cleanup process.

Ketika sesi dihentikan, seluruh proses, socket, dan resource yang terkait harus dibersihkan.

---

## 5. User Interface Requirements

### 5.1 Main Dashboard

Dashboard merupakan halaman utama aplikasi.

Informasi yang ditampilkan:

- Nama aplikasi.
- Status perangkat.
- Informasi perangkat Android.
- Jenis koneksi.
- Tombol Connect.
- Tombol Start Mirroring.
- Tombol Stop Mirroring.
- Shortcut menuju Settings.

### 5.2 Device Connection Panel

Menampilkan:

- Device name.
- Device model.
- Android version.
- USB/Wi-Fi status.
- Resolution.
- Connection status.

### 5.3 Mirror Viewer

Area utama untuk menampilkan layar Android.

Ketentuan:

- Aspect ratio harus dipertahankan.
- Mendukung resize window.
- Mendukung mouse interaction.
- Mendukung keyboard input.
- Memiliki kontrol dasar.
- Tidak mengganggu rendering ketika pengguna menggerakkan mouse.

### 5.4 Settings

Pengaturan minimal:

| Setting | Default |
|---|---|
| Resolution | Native |
| FPS | 60 |
| Bitrate | Automatic |
| Audio | Disabled |
| Connection | USB / Wi-Fi |
| Hardware Decoding | Automatic |
| Start on Connect | Disabled |

### 5.5 UI Design Principles

- Minimalist interface.
- Native desktop experience.
- Tidak menggunakan animasi berlebihan.
- Mengutamakan fungsi.
- Navigasi sederhana.
- Menghindari penggunaan resource berlebihan.

---

## 6. Non-Functional Requirements

### NFR-01: Performance

Target pengujian:

| Metric | Target |
|---|---|
| Resolution | Native |
| FPS | Up to 60 FPS |
| Video Latency | Target under 100 ms |
| Device Count | 1 |
| Startup | Fast |
| Memory Usage | Minimal |
| CPU Usage | Optimized |
| Frame Buffer | Bounded |

Angka performa merupakan target pengujian, bukan jaminan pada seluruh perangkat.

### NFR-02: Resource Management

Aplikasi harus:

- Menghindari memory leak.
- Menghindari buffer video tidak terbatas.
- Menggunakan bounded channels.
- Menghindari decoding pada GUI thread.
- Menghindari frame copying berulang.
- Menghentikan background task ketika sesi berakhir.
- Menggunakan hardware acceleration apabila tersedia.

Jika decoding tertinggal, aplikasi harus memprioritaskan frame terbaru daripada menampilkan antrean frame lama.

### NFR-03: Reliability

Aplikasi harus dapat menangani:

- USB disconnection.
- Wi-Fi disconnection.
- ADB failure.
- Server crash.
- Decoder error.
- Unsupported audio.
- Invalid pairing.
- Android device restart.

### NFR-04: Offline Capability

Aplikasi harus berfungsi tanpa internet setelah instalasi.

Seluruh komponen runtime yang diperlukan harus disediakan secara lokal.

Tidak boleh terdapat ketergantungan pada:

- Cloud API.
- External authentication.
- Remote database.
- Online license verification.
- Cloud streaming server.

### NFR-05: Security

- ADB hanya digunakan melalui jalur yang diotorisasi.
- Tidak membuka ADB server ke jaringan publik.
- Tidak menyimpan pairing credentials secara plaintext.
- Tidak mengumpulkan data pribadi pengguna.
- Tidak mengirim data perangkat ke server eksternal.
- Input dari frontend harus divalidasi.
- Proses server harus dihentikan ketika aplikasi ditutup.

---

## 7. System Architecture

### 7.1 Architecture Overview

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

### 7.2 Thread Management

| Thread / Task | Responsibility |
|---|---|
| Main Thread | GUI rendering |
| ADB Task | Device communication |
| Video Task | Video packet reception |
| Decoder Task | Video decoding |
| Audio Task | Audio reception and playback |
| Input Task | Input message forwarding |

Video dan audio harus berjalan independen agar pemrosesan audio tidak menghambat video rendering.

### 7.3 Data Flow

1. ADB mendeteksi perangkat Android.
2. Pengguna memulai mirroring.
3. Rust mengirimkan Android server.
4. Android server memulai screen capture.
5. Video stream diterima melalui socket.
6. Decoder memproses video.
7. Frame dikirim ke GUI.
8. GUI menampilkan frame.
9. Input pengguna diteruskan ke Android.
10. Audio diproses melalui jalur terpisah jika diaktifkan.

---

## 8. Project Structure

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

---

## 9. Build and Distribution

### 9.1 Build Environment

Development requirements:

- Windows 10/11 64-bit.
- Rust stable.
- MSVC toolchain.
- Visual Studio Build Tools.
- Windows SDK.
- Git.
- FFmpeg development libraries.
- Android Platform Tools.

### 9.2 Distribution

Aplikasi akan didistribusikan dalam bentuk:

- Portable executable.
- Windows installer.

Target struktur distribusi:

```text
RustMirror-Lite/
│
├── RustMirror.exe
│
└── resources/
    ├── adb/
    ├── scrcpy-server
    └── ffmpeg/
```

### 9.3 Installation Requirements

Pengguna tidak perlu menginstal Rust, Node.js, atau development tools.

Runtime dependency harus disediakan oleh installer atau dibundel sesuai ketentuan lisensi masing-masing komponen.

### 9.4 Offline Installation

Installer harus menyertakan seluruh komponen yang diperlukan.

Setelah instalasi, aplikasi dapat langsung digunakan tanpa mengunduh dependency tambahan.

---

## 10. Development Roadmap

### Phase 1 — Foundation

- [ ] Setup Rust project.
- [ ] Setup egui.
- [ ] Setup project modules.
- [ ] Implement logging.
- [ ] Implement error handling.
- [ ] Create main dashboard.

### Phase 2 — ADB Integration

- [ ] Bundle ADB.
- [ ] Detect Android device.
- [ ] Read device information.
- [ ] Detect USB connection.
- [ ] Implement Wi-Fi pairing.
- [ ] Implement wireless connection.
- [ ] Handle disconnection.

### Phase 3 — Screen Mirroring

- [ ] Bundle compatible Android server.
- [ ] Implement server deployment.
- [ ] Implement server startup.
- [ ] Implement socket communication.
- [ ] Implement video packet reception.
- [ ] Implement H.264 decoder.
- [ ] Implement frame rendering.
- [ ] Implement native resolution handling.

### Phase 4 — Device Control

- [ ] Mouse movement.
- [ ] Mouse click.
- [ ] Keyboard input.
- [ ] Touch input.
- [ ] Home button.
- [ ] Back button.
- [ ] Recent Apps button.

### Phase 5 — Audio

- [ ] Audio configuration.
- [ ] Audio socket.
- [ ] Opus decoding.
- [ ] Windows audio playback.
- [ ] Volume control.
- [ ] Audio synchronization.

### Phase 6 — Optimization

- [ ] Reduce memory allocation.
- [ ] Optimize frame processing.
- [ ] Implement bounded buffering.
- [ ] Implement frame dropping.
- [ ] Hardware decoding.
- [ ] Benchmark CPU and RAM.
- [ ] Test long-running sessions.

### Phase 7 — Packaging

- [ ] Prepare Windows executable.
- [ ] Bundle ADB.
- [ ] Bundle Android server.
- [ ] Bundle required media runtime.
- [ ] Create installer.
- [ ] Test offline installation.
- [ ] Test on multiple Android vendors.

---

## 11. Acceptance Criteria

RustMirror Lite v0.1 dapat dinyatakan siap ketika:

| ID | Acceptance Criteria |
|---|---|
| AC-01 | Aplikasi dapat dijalankan di Windows 10/11. |
| AC-02 | Aplikasi dapat mendeteksi satu perangkat Android. |
| AC-03 | Aplikasi dapat terhubung melalui USB. |
| AC-04 | Aplikasi dapat terhubung melalui Wi-Fi. |
| AC-05 | Aplikasi dapat menampilkan layar Android. |
| AC-06 | Resolusi native dapat digunakan. |
| AC-07 | Mouse dapat mengontrol Android. |
| AC-08 | Keyboard dapat mengontrol Android. |
| AC-09 | Audio dapat diaktifkan dan dinonaktifkan. |
| AC-10 | Aplikasi dapat menangani disconnect. |
| AC-11 | Resource dibersihkan setelah sesi berhenti. |
| AC-12 | Aplikasi dapat berjalan tanpa internet setelah instalasi. |

---

## 12. Risks and Mitigation

| Risk | Mitigation |
|---|---|
| FFmpeg build complexity | Pin compatible version and use prebuilt SDK |
| Android protocol changes | Pin server version |
| High CPU usage | Hardware decoding |
| High memory usage | Bounded channels |
| Wi-Fi instability | Reconnection handling |
| Audio compatibility | Android version and codec detection |
| USB driver issues | Document supported drivers |
| GPLv3 obligations | Review distribution and licensing |

---

## 13. Out of Scope

Fitur berikut tidak termasuk dalam versi pertama:

- Multi-device mirroring.
- Cloud synchronization.
- Remote internet mirroring.
- User account system.
- Cloud backend.
- Screen recording.
- File manager.
- Application management.
- Remote control through public networks.
- Linux and macOS support.
- Mobile application.

Fitur tambahan hanya dipertimbangkan setelah fungsi utama stabil.

---

## 14. Success Metrics

Keberhasilan proyek diukur berdasarkan:

1. Mirroring dapat berjalan stabil.
2. Penggunaan resource komputer tetap efisien.
3. Video dapat ditampilkan tanpa antrean frame yang terus bertambah.
4. Kontrol mouse dan keyboard responsif.
5. USB dan Wi-Fi berfungsi.
6. Audio dapat digunakan secara opsional.
7. Aplikasi dapat digunakan sepenuhnya offline.
8. Installer dapat digunakan pada Windows tanpa development environment.

---

## 15. Final Product Definition

RustMirror Lite adalah aplikasi desktop native berbasis Rust untuk melakukan screen mirroring dan kontrol satu perangkat Android melalui Windows.

Fokus utama produk:

- Lightweight.
- Low latency.
- Native desktop.
- USB and wireless connectivity.
- Native resolution.
- Optional audio forwarding.
- Offline operation.
- No cloud dependency.

**Development Priority:**

Stabilitas koneksi dan video streaming harus diprioritaskan sebelum fitur tambahan.

**Final Goal:**

Menghasilkan satu aplikasi Windows `.exe` yang dapat diinstal, dibuka, menghubungkan Android, menampilkan layar secara real-time, dan mengontrol perangkat tanpa memerlukan deployment atau layanan cloud.
