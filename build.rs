use std::path::{Path, PathBuf};

fn main() {
    println!("cargo:rerun-if-changed=src/mirror/ffmpeg_bridge.c");
    println!("cargo:rerun-if-changed=src/adb/bt_bridge.c");
    println!("cargo:rerun-if-changed=src/win32_window.c");
    println!("cargo:rerun-if-changed=vendor/ffmpeg/include");
    println!("cargo:rerun-if-changed=assets/achlys-sync.ico");
    println!("cargo:rerun-if-env-changed=FFMPEG_INCLUDE_DIR");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        println!("cargo:rustc-link-lib=user32");
        println!("cargo:rustc-link-lib=ole32");
        println!("cargo:rustc-link-lib=shell32");
        println!("cargo:rustc-link-lib=uuid");
    }

    let include_dir = std::env::var_os("FFMPEG_INCLUDE_DIR")
        .map(PathBuf::from)
        .filter(|p| p.exists())
        .unwrap_or_else(|| PathBuf::from("vendor/ffmpeg/include"));

    if !include_dir.join("libavcodec/avcodec.h").exists() {
        panic!(
            "FFmpeg headers not found at {}. Set FFMPEG_INCLUDE_DIR or keep vendor/ffmpeg/include intact.",
            include_dir.display()
        );
    }

    let mut build = cc::Build::new();
    build
        .file("src/mirror/ffmpeg_bridge.c")
        .file("src/adb/bt_bridge.c")
        .file("src/win32_window.c")
        .include(&include_dir)
        .warnings(true);

    if build.get_compiler().is_like_msvc() {
        build.define("_CRT_SECURE_NO_WARNINGS", None);
    }

    build.compile("ffmpeg_bridge");

    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let ico_path = Path::new("assets/achlys-sync.ico");
        if ico_path.exists() {
            let out_dir = PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR set by cargo"));
            let res_path = out_dir.join("achlys_sync_icon.res");
            write_windows_icon_res(ico_path, &res_path)
                .expect("Failed to compile Windows icon resource");
            println!("cargo:rustc-link-arg-bins={}", res_path.display());
        }
    }
}

/// Generates a standard Win32 `.res` resource file embedding `RT_ICON` and `RT_GROUP_ICON`
/// from a `.ico` archive so `lld-link` embeds the app icon directly without requiring `rc.exe`.
fn write_windows_icon_res(ico_path: &Path, res_path: &Path) -> std::io::Result<()> {
    let ico = std::fs::read(ico_path)?;
    if ico.len() < 6 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "Invalid .ico header",
        ));
    }
    let count = u16::from_le_bytes([ico[4], ico[5]]) as usize;
    let dir_end = 6 + count * 16;
    if count == 0 || ico.len() < dir_end {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "Invalid .ico directory",
        ));
    }

    let mut res = Vec::<u8>::with_capacity(ico.len() + 256);

    // Win32 empty resource header record (32 bytes) required at start of every .res file.
    push_res_record(&mut res, 0, 0, &[], 0, 0);

    let mut group_data = Vec::with_capacity(6 + count * 14);
    group_data.extend_from_slice(&0u16.to_le_bytes()); // idReserved
    group_data.extend_from_slice(&1u16.to_le_bytes()); // idType = 1 (icon)
    group_data.extend_from_slice(&(count as u16).to_le_bytes());

    for idx in 0..count {
        let entry = &ico[6 + idx * 16..6 + (idx + 1) * 16];
        let width = entry[0];
        let height = entry[1];
        let color_count = entry[2];
        let reserved = entry[3];
        let planes = u16::from_le_bytes([entry[4], entry[5]]);
        let bit_count = u16::from_le_bytes([entry[6], entry[7]]);
        let bytes_in_res = u32::from_le_bytes([entry[8], entry[9], entry[10], entry[11]]);
        let offset = u32::from_le_bytes([entry[12], entry[13], entry[14], entry[15]]) as usize;

        let end = offset.saturating_add(bytes_in_res as usize);
        if end > ico.len() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "Truncated .ico image payload",
            ));
        }

        let icon_id = (idx + 1) as u16;
        // RT_ICON = 3
        push_res_record(&mut res, 3, icon_id, &ico[offset..end], 0x1010, 0x0409);

        // GRPICONDIRENTRY (14 bytes)
        group_data.push(width);
        group_data.push(height);
        group_data.push(color_count);
        group_data.push(reserved);
        group_data.extend_from_slice(&planes.to_le_bytes());
        group_data.extend_from_slice(&bit_count.to_le_bytes());
        group_data.extend_from_slice(&bytes_in_res.to_le_bytes());
        group_data.extend_from_slice(&icon_id.to_le_bytes());
    }

    // RT_GROUP_ICON = 14, group ID = 1
    push_res_record(&mut res, 14, 1, &group_data, 0x1030, 0x0409);

    std::fs::write(res_path, res)
}

fn push_res_record(
    out: &mut Vec<u8>,
    res_type: u16,
    res_name: u16,
    data: &[u8],
    memory_flags: u16,
    language_id: u16,
) {
    let data_size = data.len() as u32;
    let header_size: u32 = 32;
    out.extend_from_slice(&data_size.to_le_bytes());
    out.extend_from_slice(&header_size.to_le_bytes());
    out.extend_from_slice(&0xFFFFu16.to_le_bytes());
    out.extend_from_slice(&res_type.to_le_bytes());
    out.extend_from_slice(&0xFFFFu16.to_le_bytes());
    out.extend_from_slice(&res_name.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // DataVersion
    out.extend_from_slice(&memory_flags.to_le_bytes());
    out.extend_from_slice(&language_id.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // Version
    out.extend_from_slice(&0u32.to_le_bytes()); // Characteristics
    out.extend_from_slice(data);
    while !out.len().is_multiple_of(4) {
        out.push(0);
    }
}
