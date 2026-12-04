# UI & UX Design Specification — RustMirror Lite

**Framework:** `egui` / `eframe` (Native Windows Desktop)  
**Target Platform:** Windows 10 / 11 (x86_64)  

---

## 1. UI Design Principles

- **Minimalist Interface:** Tampilan bersih tanpa elemen dekoratif yang tidak perlu.
- **Native Desktop Experience:** Responsif, ringan, dan terasa seperti aplikasi desktop Windows native.
- **No Excessive Animations:** Hindari animasi transisi berat yang memakan siklus CPU/GPU.
- **Function-First & Simple Navigation:** Akses cepat ke aksi utama (*Connect*, *Start Mirroring*, *Stop Mirroring*, *Settings*).
- **Low Resource Overhead:** Rendering GUI tidak boleh mengganggu pipeline video atau menaikkan latency.

---

## 2. Screen & Panel Breakdown

### 2.1 Main Dashboard

Halaman utama saat aplikasi dibuka. Menampilkan:

- **Header:** Nama aplikasi (*RustMirror Lite*) dan status perangkat secara ringkas.
- **Device Connection Panel:** Ringkasan perangkat terdeteksi dan opsi koneksi (USB / Wi-Fi).
- **Primary Action Controls:**
  - Tombol **Connect** (untuk koneksi manual / Wi-Fi).
  - Tombol **Start Mirroring** (aktif saat perangkat terhubung dan terotorisasi).
  - Tombol **Stop Mirroring** (aktif saat sesi mirroring berjalan).
- **Navigation Shortcut:** Tombol menuju panel **Settings**.

### 2.2 Device Connection Panel

Menampilkan detail perangkat Android aktif (maksimal 1 perangkat):

| Field | Keterangan |
|---|---|
| Device Name | Nama perangkat |
| Device Model | Model hardware perangkat |
| Android Version | Versi OS Android (target: Android 10+) |
| Connection Type | USB atau Wi-Fi |
| Resolution | Resolusi layar native perangkat |
| Connection Status | Status koneksi real-time |

#### Wireless Debugging (Wi-Fi) Pairing Flow
Untuk koneksi nirkabel, panel menyediakan input yang divalidasi:
- **IP Address & Port** untuk koneksi ADB wireless.
- **Pairing Port & Pairing Code** untuk mekanisme resmi *Android Wireless Debugging pairing*.
- Aksi **Disconnect / Reconnect**.

### 2.3 Mirror Viewer

Area utama untuk menampilkan layar Android secara real-time.

**Ketentuan Rendering & Interaksi:**
- **Aspect Ratio:** Rasio layar asli perangkat Android wajib dipertahankan saat window di-resize (gunakan letterboxing/pillarboxing jika rasio window berbeda).
- **Orientation & Resolution Changes:** Viewer otomatis menyesuaikan tampilan saat orientasi perangkat berubah (portrait <-> landscape) atau resolusi berubah.
- **Non-Blocking Input:** Pergerakan mouse di atas viewer tidak boleh menghambat atau memblokir rendering frame video.

**Kontrol Perangkat pada Viewer:**
- **Mouse:** Movement, left/right click, scroll.
- **Touch Simulation:** Klik & drag diterjemahkan menjadi event sentuh Android.
- **Keyboard:** Penerusan input keyboard PC ke Android.
- **Navigation Bar / Quick Controls:** Tombol dasar **Home**, **Back**, dan **Recent Apps**.
- **Audio Quick Control (jika audio aktif):** Pengaturan volume / mute.

### 2.4 Settings Panel

Pengaturan minimal yang tersedia bagi pengguna:

| Setting | Default Value | Keterangan |
|---|---|---|
| Resolution | `Native` | Menggunakan resolusi asli perangkat |
| FPS | `60` | Target frame rate maksimum |
| Bitrate | `Automatic` | Adaptif atau dapat dikonfigurasi |
| Audio | `Disabled` | Toggle audio forwarding (Opus) |
| Connection | `USB / Wi-Fi` | Preferensi metode koneksi |
| Hardware Decoding | `Automatic` | Gunakan akselerasi GPU bila didukung |
| Start on Connect | `Disabled` | Otomatis mulai mirroring saat perangkat terhubung |

---

## 3. Coordinate Mapping & Input Rules

Agar kontrol mouse dan sentuh akurat di berbagai ukuran window Windows:

1. Hitung area aktif (*content rect*) tempat frame video dirender di dalam `Mirror Viewer` (setelah memperhitungkan aspect ratio).
2. Abaikan atau clamp posisi kursor di luar *content rect*.
3. Konversi koordinat relatif viewer `(x_view, y_view)` ke koordinat layar Android sebenarnya `(x_android, y_android)`:
   - `x_android = (x_view - rect.left) / rect.width * android_width`
   - `y_android = (y_view - rect.top) / rect.height * android_height`
4. Gunakan dimensi layar Android yang sesuai dengan orientasi aktif saat ini.

---

## 4. Application & Connection States (UX Feedback)

UI harus memberikan umpan balik yang jelas pada setiap transisi state:

1. **No Device Detected:** Menampilkan instruksi singkat mengaktifkan USB Debugging atau memilih Wi-Fi Pairing.
2. **Unauthorized (RSA Pending):** Menampilkan status menunggu konfirmasi dialog *Allow USB Debugging* di layar Android.
3. **Connected (Idle):** Menampilkan info perangkat lengkap; tombol **Start Mirroring** siap ditekan.
4. **Mirroring Active:** Menampilkan `Mirror Viewer`; tombol **Stop Mirroring** aktif.
5. **Disconnected / Error:** Menampilkan pesan error yang jelas (misal: USB terputus, Wi-Fi timeout, pairing gagal, server crash) tanpa membuat aplikasi hang, serta menyediakan opsi **Reconnect**.
