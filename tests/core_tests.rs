use achlys_sync::adb::connection::{
    validate_ip_or_host, validate_mdns_service_name, validate_pairing_code, validate_port,
    validate_serial,
};
use achlys_sync::adb::discovery::{
    group_logical_devices, parse_adb_devices_output, parse_adb_devices_with_bt_pan,
    parse_adb_mdns_services, parse_android_bt_pan_ip, parse_android_wlan_ip, parse_wm_size,
    query_windows_bluetooth_devices, AndroidDeviceInfo, ConnectionType, DeviceAuthState,
    MdnsServiceKind, PreferredTransport,
};
use achlys_sync::input::controller::{
    compute_content_rect, map_egui_key_to_android, map_egui_modifiers_to_android,
    map_viewer_to_android,
};
use achlys_sync::mirror::decoder::{
    verify_ffmpeg_runtime, LatestFrameSlot, PixelLayout, VideoFrameBuffer,
};
use achlys_sync::mirror::gl_renderer::supports_glsl_140;
use achlys_sync::mirror::protocol::{
    decode_device_name, key_action, motion_action, motion_buttons, parse_packet_header,
    ConfigPacketMerger, ControlMessage, PacketHeader, CODEC_ID_H264, CODEC_ID_H265,
    DEVICE_NAME_FIELD_LENGTH, POINTER_ID_MOUSE, SC_PACKET_FLAG_CONFIG, SC_PACKET_FLAG_KEY_FRAME,
};
use achlys_sync::mirror::server::{
    build_scrcpy_server_args, locate_scrcpy_server, ServerLaunchConfig, StreamScope,
};
use achlys_sync::mirror::video::PacketPool;
use achlys_sync::state::{
    AudioBufferMode, BitrateMode, CaptureOrientationMode, ConnectionPreference, MirrorSettings,
    QualityPreset, ResolutionPreset, VideoCodecMode,
};
use std::collections::HashSet;
use std::sync::Arc;

#[test]
fn test_scrcpy_v5_session_and_media_headers() {
    // Session packet: MSB = 1, client_resized = 1, 1080x2400
    let mut session_hdr = [0u8; 12];
    session_hdr[0] = 0x80;
    session_hdr[3] = 0x01;
    session_hdr[4..8].copy_from_slice(&1080u32.to_be_bytes());
    session_hdr[8..12].copy_from_slice(&2400u32.to_be_bytes());

    let parsed = parse_packet_header(&session_hdr).expect("session header should parse");
    match parsed {
        PacketHeader::Session(meta) => {
            assert_eq!(meta.width, 1080);
            assert_eq!(meta.height, 2400);
            assert!(meta.client_resized);
        }
        PacketHeader::Media(_) => panic!("expected session header"),
    }

    // Media packet: config + keyframe flags with PTS=42000 and len=512
    let mut media_hdr = [0u8; 12];
    let pts_flags = SC_PACKET_FLAG_CONFIG | SC_PACKET_FLAG_KEY_FRAME | 42_000u64;
    media_hdr[0..8].copy_from_slice(&pts_flags.to_be_bytes());
    media_hdr[8..12].copy_from_slice(&512u32.to_be_bytes());

    let parsed_media = parse_packet_header(&media_hdr).expect("media header should parse");
    match parsed_media {
        PacketHeader::Media(m) => {
            assert!(m.is_config);
            assert!(m.is_keyframe);
            assert_eq!(m.pts, 42_000);
            assert_eq!(m.payload_len, 512);
        }
        PacketHeader::Session(_) => panic!("expected media header"),
    }

    // Zero payload length must be rejected cleanly.
    let zero_hdr = [0u8; 12];
    assert!(parse_packet_header(&zero_hdr).is_err());
}

#[test]
fn test_config_packet_merger_prepends_sps_pps() {
    let mut merger = ConfigPacketMerger::new();
    assert_eq!(merger.push(true, vec![0, 0, 0, 1, 0x67]), None);
    let merged = merger
        .push(false, vec![0, 0, 0, 1, 0x65, 0xAA])
        .expect("IDR frame should follow config");
    assert_eq!(merged, vec![0, 0, 0, 1, 0x67, 0, 0, 0, 1, 0x65, 0xAA]);

    // Subsequent frame should not repeat cached config.
    let next = merger.push(false, vec![1, 2, 3]).unwrap();
    assert_eq!(next, vec![1, 2, 3]);
}

#[test]
fn test_control_message_wire_serialization() {
    let mut buf = Vec::new();

    let key = ControlMessage::InjectKeycode {
        action: key_action::DOWN,
        keycode: 3,
        repeat: 0,
        metastate: 0,
    };
    key.serialize(&mut buf);
    assert_eq!(buf.len(), 14);
    assert_eq!(buf[0], 0);
    assert_eq!(buf[1], 0);
    assert_eq!(&buf[2..6], &3u32.to_be_bytes());

    let touch = ControlMessage::InjectTouch {
        action: motion_action::DOWN,
        pointer_id: POINTER_ID_MOUSE,
        x: 540,
        y: 1200,
        screen_width: 1080,
        screen_height: 2400,
        pressure: 1.0,
        action_button: motion_buttons::PRIMARY,
        buttons: motion_buttons::PRIMARY,
    };
    touch.serialize(&mut buf);
    assert_eq!(buf.len(), 32);
    assert_eq!(buf[0], 2);
    assert_eq!(&buf[2..10], &u64::MAX.to_be_bytes());
    assert_eq!(&buf[10..14], &540i32.to_be_bytes());
    assert_eq!(&buf[14..18], &1200i32.to_be_bytes());
    assert_eq!(&buf[18..20], &1080u16.to_be_bytes());
    assert_eq!(&buf[20..22], &2400u16.to_be_bytes());
    assert_eq!(&buf[22..24], &0xFFFFu16.to_be_bytes());

    let scroll = ControlMessage::InjectScroll {
        x: 100,
        y: 200,
        screen_width: 1080,
        screen_height: 2400,
        hscroll: 0.0,
        vscroll: 16.0,
        buttons: 0,
    };
    scroll.serialize(&mut buf);
    assert_eq!(buf.len(), 21);
    assert_eq!(buf[0], 3);
    assert_eq!(&buf[15..17], &32767i16.to_be_bytes());

    // Long UTF-8 text must truncate cleanly on UTF-8 boundaries at <= 300 bytes.
    let long_emoji = "🔥".repeat(120); // 480 bytes
    let text_msg = ControlMessage::InjectText { text: long_emoji };
    text_msg.serialize(&mut buf);
    let len = u32::from_be_bytes([buf[1], buf[2], buf[3], buf[4]]) as usize;
    assert!(len <= 300);
    assert!(std::str::from_utf8(&buf[5..5 + len]).is_ok());

    let back = ControlMessage::BackOrScreenOn {
        action: key_action::DOWN,
    };
    back.serialize(&mut buf);
    assert_eq!(buf, vec![4, 0]);

    ControlMessage::RotateDevice.serialize(&mut buf);
    assert_eq!(buf, vec![11]);
}

#[test]
fn test_decode_device_name() {
    let mut raw = [0u8; DEVICE_NAME_FIELD_LENGTH];
    raw[..7].copy_from_slice(b"Pixel 8");
    assert_eq!(decode_device_name(&raw), "Pixel 8");
}

#[test]
fn test_viewer_aspect_ratio_and_coordinate_mapping() {
    // Portrait Android (1080x2400) inside wide window (1200x700) -> pillarboxed
    let avail = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(1200.0, 700.0));
    let content = compute_content_rect(avail, 1080, 2400);
    assert!((content.height - 700.0).abs() < 0.01);
    assert!((content.width - 315.0).abs() < 0.01);
    assert!((content.left - 442.5).abs() < 0.01);

    // Inside pillarbox padding must be rejected
    assert_eq!(
        map_viewer_to_android(100.0, 350.0, content, 1080, 2400),
        None
    );
    // Top-left corner
    assert_eq!(
        map_viewer_to_android(content.left, content.top, content, 1080, 2400),
        Some((0, 0))
    );
    // Center of viewer -> center of Android display
    assert_eq!(
        map_viewer_to_android(600.0, 350.0, content, 1080, 2400),
        Some((540, 1200))
    );
    // Bottom-right corner clamped within [0..w-1, 0..h-1]
    assert_eq!(
        map_viewer_to_android(
            content.left + content.width,
            content.top + content.height,
            content,
            1080,
            2400
        ),
        Some((1079, 2399))
    );
}

#[test]
fn test_keyboard_mapping() {
    assert_eq!(
        map_egui_key_to_android(egui::Key::Enter, egui::Modifiers::NONE),
        Some(66)
    );
    assert_eq!(
        map_egui_key_to_android(egui::Key::Backspace, egui::Modifiers::NONE),
        Some(67)
    );
    let mods = map_egui_modifiers_to_android(egui::Modifiers {
        ctrl: true,
        shift: true,
        ..Default::default()
    });
    assert_ne!(mods & 0x1000, 0);
    assert_ne!(mods & 0x01, 0);
}

#[test]
fn test_adb_parsing_and_input_validation() {
    let raw_devices = "\
List of devices attached
R58N1234ABC            device product:a54x model:SM_A546E device:a54x transport_id:1
192.168.1.45:39421     unauthorized transport_id:2
emulator-5554          offline transport_id:3
";
    let entries = parse_adb_devices_output(raw_devices);
    assert_eq!(entries.len(), 3);
    assert_eq!(entries[0].connection_type, ConnectionType::Usb);
    assert_eq!(entries[0].state, DeviceAuthState::Authorized);
    assert_eq!(entries[0].model.as_deref(), Some("SM A546E"));

    assert_eq!(entries[1].connection_type, ConnectionType::Wifi);
    assert_eq!(entries[1].state, DeviceAuthState::Unauthorized);

    assert_eq!(entries[2].state, DeviceAuthState::Offline);

    assert_eq!(
        parse_wm_size("Physical size: 1080x2400\n"),
        Some((1080, 2400))
    );
    assert_eq!(
        parse_wm_size("Physical size: 1080x2400\nOverride size: 720x1600\n"),
        Some((720, 1600))
    );

    assert!(validate_ip_or_host("192.168.1.25").is_ok());
    assert!(validate_ip_or_host("192.168.1.25; calc").is_err());
    assert!(validate_port("5555").is_ok());
    assert!(validate_port("0").is_err());
    assert!(validate_port("70000").is_err());
    assert_eq!(validate_pairing_code("123-456").unwrap(), "123456");
    assert!(validate_pairing_code("12ab56").is_err());
    assert!(validate_serial("192.168.1.2:5555").is_ok());
    assert!(validate_serial("abc;whoami").is_err());
}

#[test]
fn test_latest_frame_slot_drops_stale_frames() {
    let slot = LatestFrameSlot::new();
    let nv12_len = VideoFrameBuffer::expected_byte_len(4, 4, PixelLayout::Nv12);
    for i in 1..=3u64 {
        let mut data = slot.take_spare_or_alloc(nv12_len);
        data[0] = i as u8;
        slot.publish(
            VideoFrameBuffer {
                data,
                width: 4,
                height: 4,
                layout: PixelLayout::Nv12,
                is_bt709: false,
                full_range: false,
            },
            2.5,
            "Hardware (D3D11VA)",
        );
    }

    let latest = slot
        .take_if_newer(0, None)
        .expect("latest frame must be available");
    assert_eq!(latest.seq, 3);
    assert_eq!(latest.frame.y_plane()[0], 3);

    // Unwrap sole Arc owner and recycle buffer cleanly; no newer frame should remain.
    let raw_spare = Arc::try_unwrap(latest.frame).expect("test owns sole Arc<VideoFrameBuffer>");
    assert!(slot
        .take_if_newer(latest.seq, Some(raw_spare.data))
        .is_none());
}

#[test]
fn test_settings_validation() {
    let mut s = MirrorSettings::default();
    assert_eq!(s.resolution, ResolutionPreset::Native);
    assert_eq!(s.fps, 60);
    assert_eq!(s.bitrate, BitrateMode::Automatic);
    assert!(s.audio_enabled);
    assert!(!s.audio_dup);
    assert!(!s.audio_muted);
    assert_eq!(s.audio_volume, 1.0);
    assert!(s.audio_output_device.is_none());
    assert_eq!(s.audio_buffer_mode, AudioBufferMode::Auto);
    assert_eq!(s.config_version, 3);
    assert!(s.multi_link_offload);
    assert!(s.validate().is_ok());

    s.apply_preset(QualityPreset::Pro120);
    assert_eq!(s.resolution, ResolutionPreset::Max1080p);
    assert_eq!(s.fps, 120);
    assert_eq!(s.bitrate, BitrateMode::ManualMbps(14));
    assert!(s.validate().is_ok());

    assert_eq!(VideoCodecMode::H265.scrcpy_arg_value(), "h265");
    assert!(VideoCodecMode::H265.is_hevc());
    assert_eq!(
        CaptureOrientationMode::LockLandscape.scrcpy_arg(),
        Some("@90")
    );

    s.fps = 0;
    assert!(s.validate().is_err());
    s.fps = 60;
    s.bitrate = BitrateMode::ManualMbps(1);
    assert!(s.validate().is_err());
}

#[test]
fn test_zero_ip_mdns_and_trilink_usb_wifi_bt_grouping() {
    let raw_mdns = "\
List of discovered mdns services
adb-R58N1234ABC-q9w8e7\t_adb-tls-connect._tcp\t192.168.1.42:41235
adb-R58N1234ABC-pair12\t_adb-tls-pairing._tcp.\t192.168.1.42:37891
adb-R58N1234ABC\t_adb._tcp\t192.168.1.42:5555
";
    let svcs = parse_adb_mdns_services(raw_mdns);
    assert_eq!(svcs.len(), 3);
    assert_eq!(svcs[0].kind, MdnsServiceKind::TlsConnect);
    assert_eq!(svcs[0].port, 41235);
    assert_eq!(svcs[0].serial_hint(), Some("R58N1234ABC"));
    assert_eq!(svcs[1].kind, MdnsServiceKind::TlsPairing);
    assert_eq!(svcs[2].kind, MdnsServiceKind::TcpLegacy);

    assert!(validate_mdns_service_name("adb-R58N1234ABC-q9w8e7").is_ok());
    assert!(validate_mdns_service_name("bad service name;rm").is_err());

    let route_out = "\
10.0.0.0/8 dev rmnet_data0 proto kernel scope link src 10.120.5.3
192.168.1.0/24 dev wlan0 proto kernel scope link src 192.168.1.42
192.168.44.0/24 dev bt-pan proto kernel scope link src 192.168.44.1
";
    assert_eq!(
        parse_android_wlan_ip(route_out).as_deref(),
        Some("192.168.1.42")
    );
    assert_eq!(
        parse_android_bt_pan_ip(route_out).as_deref(),
        Some("192.168.44.1")
    );

    let mut bt_set = HashSet::new();
    bt_set.insert("192.168.44.1:5555".to_string());
    let entries = parse_adb_devices_with_bt_pan(
        "\
R58N1234ABC        device model:SM_A546E
192.168.1.42:5555  device model:SM_A546E
192.168.44.1:5555  device model:SM_A546E
",
        &bt_set,
    );
    let with_hw = vec![
        (entries[0].clone(), Some("R58N1234ABC".to_string())),
        (entries[1].clone(), Some("R58N1234ABC".to_string())),
        (entries[2].clone(), Some("R58N1234ABC".to_string())),
    ];
    let groups = group_logical_devices(&with_hw, ConnectionPreference::Any);
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0].usb_serial.as_deref(), Some("R58N1234ABC"));
    assert_eq!(groups[0].wifi_serial.as_deref(), Some("192.168.1.42:5555"));
    assert_eq!(
        groups[0].bt_pan_serial.as_deref(),
        Some("192.168.44.1:5555")
    );
    assert_eq!(
        groups[0].select_transport(PreferredTransport::AutoFastestFirst),
        Some(("R58N1234ABC", ConnectionType::Usb))
    );
    assert_eq!(
        groups[0].select_transport(PreferredTransport::WifiFirst),
        Some(("192.168.1.42:5555", ConnectionType::Wifi))
    );
    assert_eq!(
        groups[0].select_transport(PreferredTransport::BluetoothPanFirst),
        Some(("192.168.44.1:5555", ConnectionType::BluetoothPan))
    );
    let dev = AndroidDeviceInfo {
        hardware_serial: "R58N1234ABC".into(),
        serial: "R58N1234ABC".into(),
        name: "Galaxy A54".into(),
        model: "SM-A546E".into(),
        android_version: "14".into(),
        connection_type: ConnectionType::Usb,
        auth_state: DeviceAuthState::Authorized,
        resolution: Some((1080, 2340)),
        usb_serial: Some("R58N1234ABC".into()),
        wifi_serial: Some("192.168.1.42:5555".into()),
        bt_pan_serial: Some("192.168.44.1:5555".into()),
        usb_rtt_ms: Some(1.2),
        wifi_rtt_ms: Some(6.4),
        bt_pan_rtt_ms: None,
    };
    assert_eq!(dev.transport_label(), "USB (1ms) + Wi-Fi (6ms) + BT PAN");
    assert_eq!(
        dev.next_alternate_transport(ConnectionType::Usb),
        Some((
            "Use Wi-Fi",
            "192.168.1.42:5555",
            PreferredTransport::WifiFirst
        ))
    );
    assert_eq!(
        dev.next_alternate_transport(ConnectionType::Wifi),
        Some((
            "Use USB",
            "R58N1234ABC",
            PreferredTransport::AutoFastestFirst
        ))
    );
    assert_eq!(
        dev.next_alternate_transport(ConnectionType::BluetoothPan),
        Some((
            "Use USB",
            "R58N1234ABC",
            PreferredTransport::AutoFastestFirst
        ))
    );
    let _legacy = parse_adb_devices_output("R58N1234ABC device");
}

#[test]
fn test_bundled_runtime_resources_and_ffmpeg_load() {
    let server = locate_scrcpy_server().expect("bundled resources/scrcpy-server should exist");
    assert!(server.exists());
    verify_ffmpeg_runtime().expect("bundled FFmpeg 9.1 DLLs should load dynamically");
}

#[test]
fn test_opus_decoder_and_cpal_output() {
    use achlys_sync::audio::decoder::FfmpegOpusDecoder;
    use achlys_sync::audio::player::{list_output_devices, AudioPlayer};
    use std::sync::atomic::{AtomicBool, AtomicU32};
    use std::sync::Arc;

    let _devs = list_output_devices();

    // RFC 6716 3-byte stereo 20ms Opus DTX/silence frame (960 samples/ch @ 48 kHz).
    let opus_frame = [0xFCu8, 0xFF, 0xFE];
    let mut pcm = vec![0.0f32; 4096 * 2];

    let mut dec48 = FfmpegOpusDecoder::new(48_000).expect("48kHz Opus decoder should create");
    let frames48 = dec48
        .decode_into(&opus_frame, &mut pcm)
        .expect("48kHz Opus frame should decode cleanly");
    println!("Decoded Opus 48kHz frames: {frames48}");
    assert!(frames48 > 0);

    let mut dec44 = FfmpegOpusDecoder::new(44_100).expect("44.1kHz Opus decoder should create");
    let frames44 = dec44
        .decode_into(&opus_frame, &mut pcm)
        .expect("44.1kHz resampled Opus frame should decode cleanly");
    println!("Decoded Opus 44.1kHz frames: {frames44}");
    assert!(frames44 > 0);

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async move {
        tokio::spawn(async move {
            let vol = Arc::new(AtomicU32::new(1.0f32.to_bits()));
            let muted = Arc::new(AtomicBool::new(false));
            match AudioPlayer::start(vol, muted, None, AudioBufferMode::Auto) {
                Ok((mut player, sr)) => {
                    println!("AudioPlayer started at {sr} Hz on Tokio worker");
                    player.push_samples(&pcm[..frames48.min(1024) * 2]);
                }
                Err(e) => {
                    println!("AudioPlayer::start error on this host: {e}");
                }
            }
        })
        .await
        .unwrap();
    });
}

#[test]
fn test_v02_control_messages_codecs_and_packet_pool() {
    assert_eq!(CODEC_ID_H264, 0x6832_3634);
    assert_eq!(CODEC_ID_H265, 0x6832_3635);

    let mut buf = Vec::new();
    ControlMessage::SetDisplayPower { on: false }.serialize(&mut buf);
    assert_eq!(buf, vec![10, 0]);

    ControlMessage::SetDisplayPower { on: true }.serialize(&mut buf);
    assert_eq!(buf, vec![10, 1]);

    ControlMessage::ResetVideo.serialize(&mut buf);
    assert_eq!(buf, vec![17]);

    ControlMessage::SetClipboard {
        sequence: 0x0102_0304_0506_0708,
        paste: true,
        text: "halo".into(),
    }
    .serialize(&mut buf);
    assert_eq!(buf.len(), 1 + 8 + 1 + 4 + 4);
    assert_eq!(buf[0], 9);
    assert_eq!(&buf[1..9], &0x0102_0304_0506_0708u64.to_be_bytes());
    assert_eq!(buf[9], 1);
    assert_eq!(&buf[10..14], &4u32.to_be_bytes());
    assert_eq!(&buf[14..18], b"halo");

    let pool = PacketPool::new();
    let v1 = pool.take(1024);
    let ptr1 = v1.as_ptr();
    assert_eq!(v1.len(), 1024);
    pool.give(v1);
    let v2 = pool.take(512);
    assert_eq!(v2.len(), 512);
    assert_eq!(v2.as_ptr(), ptr1);
    pool.give(v2);

    let (_has_radio, _devices) = query_windows_bluetooth_devices();
}

#[test]
fn test_yuv_plane_layouts_and_glsl_version() {
    // 1080x2400 NV12 -> Y = 2,592,000 bytes, UV = 540*2*1200 = 1,296,000 bytes.
    let nv12_len = VideoFrameBuffer::expected_byte_len(1080, 2400, PixelLayout::Nv12);
    assert_eq!(nv12_len, 1080 * 2400 * 3 / 2);

    // Odd dimension 7x5 I420 -> Y = 35, cw = 4, ch = 3, U = 12, V = 12.
    let i420_len = VideoFrameBuffer::expected_byte_len(7, 5, PixelLayout::I420);
    assert_eq!(i420_len, 35 + 12 * 2);
    let mut data = vec![0u8; i420_len];
    data[0] = 200;
    data[35] = 90;
    data[35 + 12] = 160;
    let buf = VideoFrameBuffer {
        data,
        width: 7,
        height: 5,
        layout: PixelLayout::I420,
        is_bt709: true,
        full_range: true,
    };
    assert_eq!(buf.chroma_dims(), (4, 3));
    assert_eq!(buf.y_plane().len(), 35);
    let (u, v_opt) = buf.chroma_planes();
    assert_eq!(u.len(), 12);
    assert_eq!(u[0], 90);
    let v = v_opt.expect("I420 must expose separate V plane");
    assert_eq!(v.len(), 12);
    assert_eq!(v[0], 160);

    assert!(supports_glsl_140("4.60 NVIDIA"));
    assert!(supports_glsl_140("1.40 - Build 20.19"));
    assert!(!supports_glsl_140("1.20 OpenGL"));
    assert!(!supports_glsl_140("OpenGL ES GLSL 3.00"));
}

#[test]
fn test_build_scrcpy_server_args_scopes() {
    let mut settings = MirrorSettings::default();
    settings.apply_preset(QualityPreset::Pro120);
    settings.video_codec = VideoCodecMode::H265;
    settings.capture_orientation = CaptureOrientationMode::LockLandscape;
    settings.audio_dup = true;
    settings.show_touches = true;

    let video_ctrl = build_scrcpy_server_args(
        &ServerLaunchConfig {
            serial: "R58N1234ABC".into(),
            settings: settings.clone(),
            scope: StreamScope::VideoControlOnly,
        },
        0x1234_5678,
        false,
    );
    assert!(video_ctrl.contains(&"scid=12345678".to_string()));
    assert!(video_ctrl.contains(&"video=true".to_string()));
    assert!(video_ctrl.contains(&"control=true".to_string()));
    assert!(video_ctrl.contains(&"audio=false".to_string()));
    assert!(video_ctrl.contains(&"video_codec=h265".to_string()));
    assert!(video_ctrl.contains(&"max_fps=120".to_string()));
    assert!(video_ctrl.contains(&"max_size=1920".to_string()));
    assert!(video_ctrl.contains(&"capture_orientation=@90".to_string()));
    assert!(video_ctrl.contains(&"show_touches=true".to_string()));
    assert!(!video_ctrl.contains(&"tunnel_forward=true".to_string()));

    let audio_only = build_scrcpy_server_args(
        &ServerLaunchConfig {
            serial: "192.168.1.42:5555".into(),
            settings,
            scope: StreamScope::AudioOnly,
        },
        0x0000_abcd,
        true,
    );
    assert!(audio_only.contains(&"scid=0000abcd".to_string()));
    assert!(audio_only.contains(&"video=false".to_string()));
    assert!(audio_only.contains(&"control=false".to_string()));
    assert!(audio_only.contains(&"audio=true".to_string()));
    assert!(audio_only.contains(&"audio_codec=opus".to_string()));
    assert!(audio_only.contains(&"audio_dup=true".to_string()));
    assert!(audio_only.contains(&"tunnel_forward=true".to_string()));
    assert!(!audio_only.iter().any(|a| a.starts_with("video_codec=")));
}
