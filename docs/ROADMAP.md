# Development Roadmap, Build & Risks — RustMirror Lite

Dokumen ini mencakup rencana pengembangan bertahap (Phase 1–7), kebutuhan build environment, strategi distribusi offline Windows, serta manajemen risiko.

---

## 1. Development Roadmap

### Phase 1 — Foundation
- [ ] Setup Rust project (`Cargo.toml`, workspace & dependencies)
- [ ] Setup `egui` / `eframe`
- [ ] Setup struktur modul (`adb`, `mirror`, `input`, `audio`, `state`)
- [ ] Implementasi logging (`tracing`)
- [ ] Implementasi error handling terstruktur
- [ ] Membuat kerangka Main Dashboard

### Phase 2 — ADB Integration
- [ ] Bundle ADB di `resources/adb/`
- [ ] Deteksi perangkat Android & pembacaan informasi perangkat
- [ ] Deteksi koneksi USB & penanganan RSA authorization
- [ ] Implementasi Wi-Fi pairing (pairing code & port)
- [ ] Implementasi wireless connection (IP & port)
- [ ] Penanganan disconnection & reconnection

### Phase 3 — Screen Mirroring
- [ ] Bundle `scrcpy-server` versi terkunci di `resources/`
- [ ] Implementasi deployment & startup `scrcpy-server`
- [ ] Implementasi komunikasi socket video & control
- [ ] Implementasi penerimaan paket video H.264
- [ ] Implementasi decoder H.264 (FFmpeg)
- [ ] Implementasi frame rendering di `Mirror Viewer`
- [ ] Implementasi penanganan resolusi native & perubahan orientasi

### Phase 4 — Device Control
- [ ] Mouse movement & click
- [ ] Mouse scroll & touch simulation
- [ ] Keyboard input
- [ ] Tombol navigasi: Home, Back, Recent Apps

### Phase 5 — Audio (Opsional)
- [ ] Konfigurasi audio (enable/disable)
- [ ] Audio socket reception
- [ ] Opus decoding
- [ ] Windows audio playback (`cpal`)
- [ ] Kontrol volume & sinkronisasi audio

### Phase 6 — Optimization
- [ ] Kurangi alokasi memori & frame copying berulang
- [ ] Optimasi pemrosesan frame
- [ ] Pastikan bounded buffering & frame dropping (prioritas frame terbaru)
- [ ] Aktifkan hardware decoding bila didukung
- [ ] Benchmark CPU dan RAM
- [ ] Pengujian sesi jangka panjang (long-running stability)

### Phase 7 — Packaging & Distribution
- [ ] Siapkan executable Windows (`RustMirror.exe`)
- [ ] Bundle ADB, `scrcpy-server`, dan media runtime (FFmpeg)
- [ ] Buat Windows installer
- [ ] Uji instalasi offline (tanpa koneksi internet & tanpa dev tools)
- [ ] Uji kompatibilitas di berbagai vendor Android (Android 10+)

---

## 2. Build Environment & Distribution

### Build Requirements (Development)

- Windows 10 / 11 (64-bit)
- Rust stable & MSVC toolchain
- Visual Studio Build Tools & Windows SDK
- Git
- FFmpeg development libraries
- Android Platform Tools (ADB)

### Target Distribution Structure

Aplikasi didistribusikan dalam bentuk **Portable executable** dan **Windows installer**:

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

### Offline & End-User Requirements

- Pengguna akhir **tidak** perlu menginstal Rust, Node.js, atau development tools apa pun.
- Seluruh runtime dependency dibundel di dalam installer sesuai ketentuan lisensi masing-masing komponen.
- Setelah instalasi, aplikasi langsung berjalan penuh secara offline tanpa mengunduh dependency tambahan.

---

## 3. Risks & Mitigation

| Risk | Mitigation |
|---|---|
| FFmpeg build complexity | Pin versi kompatibel dan gunakan prebuilt SDK |
| Android protocol changes | Kunci (*pin*) versi `scrcpy-server` terhadap client |
| High CPU usage | Gunakan hardware decoding bila tersedia |
| High memory usage | Gunakan bounded channels dan drop stale frames |
| Wi-Fi instability | Implementasi reconnection handling yang tangguh |
| Audio compatibility | Deteksi versi Android & dukungan codec sebelum mengaktifkan audio |
| USB driver issues | Dokumentasikan driver USB yang didukung untuk vendor umum |
| GPLv3 & FFmpeg obligations | Tinjau kepatuhan lisensi dan kewajiban distribusi sebelum rilis |
