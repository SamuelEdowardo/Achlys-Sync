# Product Requirements Document (PRD) — RustMirror Lite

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

Aplikasi dikembangkan menggunakan Rust dengan pendekatan native desktop GUI (`egui` / `eframe`) untuk menghasilkan aplikasi yang ringan, responsif, dan efisien dalam penggunaan CPU dan RAM. RustMirror Lite terinspirasi dari `scrcpy`, tetapi memiliki desktop client, antarmuka, manajemen koneksi, dan pengelolaan streaming yang dikembangkan sendiri.

Aplikasi menggunakan ADB sebagai jalur komunikasi dengan perangkat Android serta `scrcpy`-compatible Android server sebagai komponen streaming pada perangkat.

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

## 2. Target Platform & Compatibility

| Parameter | Spesifikasi |
|---|---|
| Operating System | Windows 10 / Windows 11 (x86_64) |
| Application Framework | egui / eframe |
| Programming Language | Rust |
| Connection | USB / Wi-Fi |
| Device Limit | 1 Android device |
| Default Resolution | Native resolution |
| Audio | Optional |
| Deployment | Local installation (Portable `.exe` & Installer) |
| Internet Requirement | Not required for normal usage |

### Android Compatibility

- Android 10 atau lebih baru sebagai target pengujian.
- USB debugging.
- Wireless debugging pada perangkat yang mendukungnya.
- Perangkat Android yang kompatibel dengan ADB.

> **Catatan:** Kompatibilitas aktual perlu diuji pada berbagai vendor dan versi Android.

---

## 3. Functional Requirements

### FR-01: Device Detection

Aplikasi harus dapat:
- Mendeteksi perangkat Android melalui ADB.
- Mengidentifikasi perangkat yang terhubung dan membaca informasi perangkat.
- Menampilkan status koneksi.
- Mendeteksi perangkat yang terputus.
- Membatasi maksimal **satu perangkat aktif** dalam satu waktu.

Informasi perangkat minimal yang ditampilkan:
- Device model
- Android version
- Device identifier
- Connection type (USB / Wi-Fi)
- Screen resolution
- Connection status

### FR-02: USB Connection

Aplikasi harus mendukung:
- Deteksi perangkat melalui USB.
- USB debugging dan konfirmasi RSA authorization.
- Menjalankan perintah ADB.
- Memulai dan menghentikan sesi mirroring.
- Menangani perangkat yang terputus secara tiba-tiba.

### FR-03: Wireless Connection

Aplikasi harus mendukung:
- Android Wireless Debugging pairing (pairing code & pairing port) menggunakan mekanisme pairing resmi Android.
- Koneksi ADB wireless melalui IP address dan port.
- Disconnect dan reconnect.
- Monitoring status koneksi.

### FR-04: Screen Mirroring

Aplikasi harus mampu:
- Menampilkan layar Android secara real-time dengan resolusi native sebagai default.
- Mempertahankan aspect ratio sesuai perangkat.
- Menjaga kualitas gambar dan menangani perubahan orientasi serta resolusi layar.
- Menghentikan streaming ketika sesi ditutup.

| Parameter | Default Target |
|---|---|
| Resolution | Native |
| FPS | 60 FPS target |
| Video Codec | H.264 |
| Bitrate | Adaptive / configurable |
| Scaling | Aspect ratio preserved |
| Hardware Encoding | When supported |
| Hardware Decoding | When supported |

### FR-05: Device Control

Pengguna dapat mengontrol Android melalui komputer dengan fitur:
- Mouse movement, click, dan scroll.
- Keyboard input.
- Touch simulation.
- Tombol navigasi: Home, Back, dan Recent Apps.

> **Aturan Koordinat:** Input harus dikonversi berdasarkan koordinat layar Android yang sebenarnya, bukan hanya ukuran viewer di Windows.

### FR-06: Audio Forwarding

Audio bersifat opsional dengan fitur:
- Mengaktifkan dan menonaktifkan audio forwarding.
- Menerima audio stream (Opus) dari Android, mendekode, dan memutarnya melalui output Windows.
- Mengatur volume.
- Menghentikan audio ketika sesi ditutup.

> **Catatan:** Audio forwarding memiliki keterbatasan berdasarkan versi Android dan kebijakan aplikasi sumber.

### FR-07: Session Management

Aplikasi mengelola satu sesi perangkat aktif yang mencakup:
- Device connection, video stream, audio stream, input control, dan session status.
- **Cleanup:** Ketika sesi dihentikan, seluruh proses, socket, background task, dan resource terkait harus dibersihkan.

---

## 4. Non-Functional Requirements

### NFR-01: Performance

| Metric | Target Pengujian |
|---|---|
| Resolution | Native |
| FPS | Up to 60 FPS |
| Video Latency | Target under 100 ms |
| Device Count | 1 |
| Startup | Fast |
| Memory Usage | Minimal |
| CPU Usage | Optimized |
| Frame Buffer | Bounded |

> Angka performa merupakan target pengujian, bukan jaminan pada seluruh perangkat.

### NFR-02: Resource Management

- Menghindari memory leak dan buffer video tidak terbatas (gunakan bounded channels).
- Tidak melakukan video decoding pada GUI thread.
- Menghindari frame copying berulang.
- Menghentikan seluruh background task ketika sesi berakhir.
- Menggunakan hardware acceleration apabila tersedia.
- Jika decoding tertinggal, prioritaskan **frame terbaru** daripada menampilkan antrean frame lama.

### NFR-03: Reliability

Aplikasi harus dapat menangani dengan aman:
- USB disconnection & Wi-Fi disconnection
- ADB failure & server crash
- Decoder error & unsupported audio
- Invalid pairing
- Android device restart

### NFR-04: Offline Capability

- Berfungsi penuh tanpa internet setelah instalasi; seluruh runtime dependency dibundel secara lokal.
- Tidak boleh ada ketergantungan pada Cloud API, external authentication, remote database, online license verification, maupun cloud streaming server.

### NFR-05: Security

- ADB hanya digunakan melalui jalur yang diotorisasi dan tidak dibuka ke jaringan publik.
- Tidak menyimpan pairing credentials secara plaintext.
- Tidak mengumpulkan data pribadi pengguna atau mengirim data perangkat ke server eksternal.
- Input dari frontend harus divalidasi.
- Proses server Android harus dihentikan ketika aplikasi ditutup.

---

## 5. Acceptance Criteria

RustMirror Lite v0.1 dinyatakan siap ketika seluruh kriteria berikut terpenuhi:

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

## 6. Out of Scope (v0.1)

Fitur berikut **tidak** termasuk dalam versi pertama dan hanya dipertimbangkan setelah fungsi utama stabil:

- Multi-device mirroring
- Cloud synchronization & cloud backend
- Remote internet mirroring / remote control via public networks
- User account system
- Screen recording
- File manager & application management
- Linux, macOS, dan mobile application support

---

## 7. Success Metrics & Final Product Definition

### Success Metrics

1. Mirroring berjalan stabil dengan penggunaan CPU/RAM tetap efisien.
2. Video tampil tanpa antrean frame yang terus bertambah (bounded latency).
3. Kontrol mouse dan keyboard responsif.
4. Koneksi USB dan Wi-Fi berfungsi baik.
5. Audio opsional berjalan stabil.
6. Berjalan sepenuhnya offline dan dapat diinstal di Windows tanpa development environment.

### Final Product Definition

- **Prioritas Pengembangan:** Stabilitas koneksi dan video streaming harus diprioritaskan sebelum fitur tambahan.
- **Target Akhir:** Menghasilkan satu aplikasi Windows `.exe` yang dapat diinstal, dibuka, menghubungkan Android, menampilkan layar secara real-time, dan mengontrol perangkat tanpa deployment atau layanan cloud.
