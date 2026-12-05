use achlys_sync::adb::{
    validate_ip_or_host, validate_mdns_service_name, validate_pairing_code, validate_port,
    validate_serial, zeroize_bytes, zeroize_string, AdbClient,
};
use achlys_sync::audio::decoder::AudioPipeline;
use achlys_sync::audio::{list_output_devices, AudioPlayer, AudioStreamConfig};
use achlys_sync::mirror::decoder::{
    LatestFrameSlot, PixelLayout, VideoDecoderRunner, VideoFrameBuffer,
};
use achlys_sync::mirror::protocol::{
    decode_device_name, parse_packet_header, ConfigPacketMerger, PacketHeader, StreamSessionMeta,
    CODEC_ID_H264, MAX_MEDIA_PACKET_SIZE, PACKET_HEADER_SIZE, SC_PACKET_FLAG_CONFIG,
    SC_PACKET_FLAG_KEY_FRAME,
};
use achlys_sync::mirror::server::{build_scrcpy_server_args, ServerLaunchConfig, StreamScope};
use achlys_sync::mirror::video::{PacketPool, VideoEvent, VideoReceiver};
use achlys_sync::state::metrics::{
    BenchmarkSnapshot, PipelineCounters, ProcessTelemetrySampler, RateTracker,
};
use achlys_sync::state::session::{SessionManager, SessionPhase};
use achlys_sync::state::{AppError, AudioBufferMode, HwDecodeMode, MirrorSettings};
use eframe::egui;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;
use tokio::sync::{mpsc, watch};

fn encode_session_header(width: u32, height: u32) -> [u8; PACKET_HEADER_SIZE] {
    let mut hdr = [0u8; PACKET_HEADER_SIZE];
    hdr[0] = 0x80;
    hdr[4..8].copy_from_slice(&width.to_be_bytes());
    hdr[8..12].copy_from_slice(&height.to_be_bytes());
    hdr
}

fn encode_media_header(
    pts: u64,
    is_config: bool,
    is_keyframe: bool,
    payload_len: u32,
) -> [u8; PACKET_HEADER_SIZE] {
    let mut flags = pts & 0x1FFF_FFFF_FFFF_FFFF;
    if is_config {
        flags |= SC_PACKET_FLAG_CONFIG;
    }
    if is_keyframe {
        flags |= SC_PACKET_FLAG_KEY_FRAME;
    }
    let mut hdr = [0u8; PACKET_HEADER_SIZE];
    hdr[0..8].copy_from_slice(&flags.to_be_bytes());
    hdr[8..12].copy_from_slice(&payload_len.to_be_bytes());
    hdr
}

#[test]
fn test_security_validation_and_secret_zeroization() {
    assert_eq!(validate_ip_or_host("192.168.1.10").unwrap(), "192.168.1.10");
    assert_eq!(validate_ip_or_host("phone.local").unwrap(), "phone.local");
    assert_eq!(validate_ip_or_host("::1").unwrap(), "::1");

    for bad_host in [
        "",
        " ",
        ".leading.dot",
        "trailing.dot.",
        "double..dot",
        "-badflag",
        "bad_host_name",
        "127.0.0.1;calc",
        "host\nnewline",
    ] {
        assert!(
            validate_ip_or_host(bad_host).is_err(),
            "expected invalid host rejection for {bad_host:?}"
        );
    }

    assert!(validate_serial("R58N1234ABC").is_ok());
    assert!(validate_serial("adb-R58N1234ABC-abc._adb-tls-connect._tcp").is_ok());
    for bad_serial in [
        "",
        "-s",
        "--help",
        "abc;rm",
        "abc\0def",
        "abc\tdef",
        &"x".repeat(200),
    ] {
        assert!(
            validate_serial(bad_serial).is_err(),
            "expected invalid serial rejection for {bad_serial:?}"
        );
    }

    assert!(validate_pairing_code("123456").is_ok());
    assert!(validate_pairing_code("12345").is_err());
    assert!(validate_pairing_code("12a456").is_err());
    assert!(validate_port("5555").is_ok());
    assert!(validate_port("0").is_err());
    assert!(validate_port("70000").is_err());
    assert!(validate_mdns_service_name("adb-R58N123-xyz._adb-tls-pairing._tcp").is_ok());
    assert!(validate_mdns_service_name("-bad").is_err());

    let mut raw_bytes = b"654321".to_vec();
    let ptr = raw_bytes.as_ptr();
    zeroize_bytes(&mut raw_bytes);
    assert_eq!(raw_bytes.len(), 6);
    assert!(
        raw_bytes.iter().all(|&b| b == 0),
        "zeroize_bytes must overwrite every byte in place"
    );
    assert_eq!(raw_bytes.as_ptr(), ptr);

    let mut secret_code = String::from("987654");
    zeroize_string(&mut secret_code);
    assert!(secret_code.is_empty());
}

#[test]
fn test_malformed_packet_headers_and_oversized_guards() {
    // Zero payload length must be rejected.
    let zero_hdr = encode_media_header(1, false, true, 0);
    assert!(matches!(
        parse_packet_header(&zero_hdr),
        Err(AppError::StreamError(_))
    ));

    // Oversized packet (>32 MiB) must be rejected without allocating.
    let giant_len = (MAX_MEDIA_PACKET_SIZE as u32).saturating_add(1);
    let giant_hdr = encode_media_header(2, false, false, giant_len);
    assert!(matches!(
        parse_packet_header(&giant_hdr),
        Err(AppError::StreamError(_))
    ));

    // Session meta bit check.
    let sess = encode_session_header(1080, 2400);
    assert_eq!(
        parse_packet_header(&sess).unwrap(),
        PacketHeader::Session(StreamSessionMeta {
            width: 1080,
            height: 2400,
            client_resized: false,
        })
    );

    // Non-UTF8 / null-padded device names must decode safely without panic.
    let mut bad_name = [0xFFu8; 64];
    bad_name[0..4].copy_from_slice(b"Test");
    bad_name[4] = 0;
    assert_eq!(decode_device_name(&bad_name), "Test");

    // Server args keep strict bounds cleanly.
    let args = build_scrcpy_server_args(
        &ServerLaunchConfig {
            serial: "R58N1234ABC".into(),
            settings: MirrorSettings::default(),
            scope: StreamScope::Full,
        },
        0xCAFE_BABE,
        false,
    );
    assert!(args.contains(&"scid=cafebabe".to_string()));
}

#[test]
fn test_video_receiver_invalid_codec_eof_and_cancellation() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();

    rt.block_on(async {
        // Case 1: Codec 0x00000000 (stream disabled by Android) -> clean error.
        let (client, mut server) = tokio::io::duplex(4096);
        let server_task = tokio::spawn(async move {
            let _ = server.write_all(&0u32.to_be_bytes()).await;
            let _ = server.shutdown().await;
        });
        let (tx, _rx) = mpsc::channel(8);
        let pool = PacketPool::with_counters(Arc::new(PipelineCounters::default()));
        let counters = Arc::new(PipelineCounters::default());
        let (_cancel_tx, cancel_rx) = watch::channel(false);
        let res = VideoReceiver::run_stream(client, tx, pool, counters, cancel_rx).await;
        assert!(matches!(res, Err(AppError::StreamError(_))));
        let _ = server_task.await;

        // Case 2: Cancel while blocked mid-stream -> exits deterministically without hanging.
        let (client, mut server) = tokio::io::duplex(4096);
        let server_task = tokio::spawn(async move {
            let _ = server.write_all(&CODEC_ID_H264.to_be_bytes()).await;
            let _ = server.write_all(&encode_session_header(1280, 720)).await;
            tokio::time::sleep(Duration::from_secs(5)).await;
        });
        let (tx, mut rx) = mpsc::channel(8);
        let pool = PacketPool::with_counters(Arc::new(PipelineCounters::default()));
        let counters = Arc::new(PipelineCounters::default());
        let (cancel_tx, cancel_rx) = watch::channel(false);

        let recv_task = tokio::spawn(VideoReceiver::run_stream(
            client, tx, pool, counters, cancel_rx,
        ));
        let first = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(first, VideoEvent::Codec(CODEC_ID_H264)));
        let _ = cancel_tx.send(true);
        let cancelled_res = tokio::time::timeout(Duration::from_secs(2), recv_task)
            .await
            .expect("VideoReceiver::run_stream must exit cleanly on cancellation")
            .unwrap();
        assert!(matches!(
            cancelled_res,
            Ok(()) | Err(AppError::StreamError(_))
        ));
        server_task.abort();

        // Case 3: Abrupt EOF mid-payload after valid header -> StreamError, zero leak.
        let (client, mut server) = tokio::io::duplex(8192);
        let server_task = tokio::spawn(async move {
            let _ = server.write_all(&CODEC_ID_H264.to_be_bytes()).await;
            let _ = server.write_all(&encode_session_header(640, 480)).await;
            let _ = server
                .write_all(&encode_media_header(100, false, true, 4096))
                .await;
            let _ = server.write_all(&[0xAAu8; 32]).await; // truncated payload!
            let _ = server.shutdown().await;
        });
        let (tx, _rx) = mpsc::channel(8);
        let pool = PacketPool::with_counters(Arc::new(PipelineCounters::default()));
        let counters = Arc::new(PipelineCounters::default());
        let (_cancel_tx, cancel_rx) = watch::channel(false);
        let res = VideoReceiver::run_stream(client, tx, pool, counters, cancel_rx).await;
        assert!(matches!(res, Err(AppError::StreamError(_))));
        let _ = server_task.await;
    });
}

#[test]
fn test_video_receiver_backpressure_drops_non_keyframes() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();

    rt.block_on(async {
        let (client, mut server) = tokio::io::duplex(16 * 1024);
        let server_task = tokio::spawn(async move {
            let _ = server.write_all(&CODEC_ID_H264.to_be_bytes()).await;
            let _ = server.write_all(&encode_session_header(1280, 720)).await;
            for pts in 1..=6u64 {
                let hdr = encode_media_header(pts, false, false, 64);
                let _ = server.write_all(&hdr).await;
                let _ = server.write_all(&[0x11u8; 64]).await;
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        });

        // Capacity 1 ensures Codec fills channel while receiver sleeps and blocks non-keyframes.
        let (tx, mut rx) = mpsc::channel(1);
        let counters = Arc::new(PipelineCounters::default());
        let pool = PacketPool::with_counters(Arc::clone(&counters));
        let (cancel_tx, cancel_rx) = watch::channel(false);

        let recv_task = tokio::spawn(VideoReceiver::run_stream(
            client,
            tx,
            pool,
            Arc::clone(&counters),
            cancel_rx,
        ));

        // Drain initial Codec + SessionChanged events only, then intentionally stall to force backpressure.
        let _ = rx.recv().await;
        let _ = rx.recv().await;
        tokio::time::sleep(Duration::from_millis(600)).await;

        let _ = cancel_tx.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(2), recv_task)
            .await
            .unwrap();
        server_task.abort();

        assert!(
            counters
                .video_packets_dropped_backpressure
                .load(Ordering::Relaxed)
                >= 1,
            "stalled non-keyframes must be dropped cleanly under backpressure"
        );
    });
}

#[test]
fn test_latest_frame_slot_concurrent_stale_drops_and_pool_reuse() {
    let counters = Arc::new(PipelineCounters::default());
    let slot = Arc::new(LatestFrameSlot::with_counters(Arc::clone(&counters)));
    let pool = PacketPool::with_counters(Arc::clone(&counters));

    let mut merger = ConfigPacketMerger::new();
    let cfg1 = vec![0x00, 0x00, 0x00, 0x01, 0x67];
    let cfg2 = vec![0x00, 0x00, 0x00, 0x01, 0x68];
    assert!(merger.replace_config(cfg1).is_none());
    let displaced = merger
        .replace_config(cfg2)
        .expect("replaced config should return");
    assert_eq!(displaced.len(), 5);
    assert_eq!(merger.take_config().unwrap().len(), 5);
    assert!(merger.take_config().is_none());

    // Exercise PacketPool reuse accounting.
    for _ in 0..10 {
        let b = pool.take(256);
        pool.give(b);
    }
    assert!(counters.pool_reuses.load(Ordering::Relaxed) >= 9);

    let slot_writer = Arc::clone(&slot);
    let writer = std::thread::spawn(move || {
        for _ in 0..300 {
            let mut buf = slot_writer.take_spare_or_alloc(192);
            buf.resize(192, 0x42);
            let frame = VideoFrameBuffer {
                data: buf,
                width: 16,
                height: 8,
                layout: PixelLayout::Nv12,
                is_bt709: false,
                full_range: false,
            };
            slot_writer.publish(frame, 1.0, "SW");
        }
    });

    let mut consumed = 0u64;
    let mut last_seq = 0u64;
    let mut recycle: Option<Vec<u8>> = None;
    let deadline = Instant::now() + Duration::from_secs(2);
    while !writer.is_finished() && Instant::now() < deadline {
        if let Some(df) = slot.take_if_newer(last_seq, recycle.take()) {
            consumed += 1;
            last_seq = df.seq;
            if let Ok(fb) = Arc::try_unwrap(df.frame) {
                recycle = Some(fb.data);
            }
        }
        std::thread::yield_now();
    }
    writer.join().unwrap();
    if let Some(df) = slot.take_if_newer(last_seq, recycle.take()) {
        consumed += 1;
        if let Ok(fb) = Arc::try_unwrap(df.frame) {
            slot.return_spare(fb.data);
        }
    }

    let stale = counters.video_frames_dropped_stale.load(Ordering::Relaxed);
    assert_eq!(
        consumed + stale,
        300,
        "every published frame must either be rendered or counted as stale drop"
    );
    slot.clear();
}

#[test]
fn test_video_decoder_runner_handles_corrupt_h264_and_flush_cleanly() {
    if achlys_sync::mirror::decoder::verify_ffmpeg_runtime().is_err() {
        eprintln!(
            "Skipping corrupt H.264 decoder recovery test: bundled FFmpeg 9.1 DLLs not present in workspace"
        );
        return;
    }

    let (tx, rx) = mpsc::channel(32);
    let counters = Arc::new(PipelineCounters::default());
    let slot = Arc::new(LatestFrameSlot::with_counters(Arc::clone(&counters)));
    let pool = PacketPool::with_counters(Arc::clone(&counters));
    let ctx = egui::Context::default();

    let counters_handle = Arc::clone(&counters);
    let pool_handle = Arc::clone(&pool);
    let worker = std::thread::spawn(move || {
        VideoDecoderRunner::run_blocking(
            rx,
            slot,
            pool_handle,
            counters_handle,
            ctx,
            HwDecodeMode::Automatic,
            |_w, _h, _fps, _lat, _backend| {},
        )
    });

    tx.blocking_send(VideoEvent::Codec(CODEC_ID_H264)).unwrap();
    tx.blocking_send(VideoEvent::SessionChanged(StreamSessionMeta {
        width: 1280,
        height: 720,
        client_resized: false,
    }))
    .unwrap();

    // Feed invalid/garbage H.264 payloads plus explicit FlushDecoder and ensure no panic/crash.
    for _ in 0..16 {
        let mut buf = pool.take(48);
        buf.fill(0xFE);
        tx.blocking_send(VideoEvent::Packet(
            achlys_sync::mirror::video::VideoPacket {
                data: buf,
                is_keyframe: false,
                recv_at: Instant::now(),
            },
        ))
        .unwrap();
    }
    tx.blocking_send(VideoEvent::FlushDecoder).unwrap();
    drop(tx);

    let res = worker.join().expect("decoder thread must never panic");
    assert!(
        res.is_ok(),
        "corrupt packets + flush must not crash decoder thread: {res:?}"
    );
}

#[test]
fn test_audio_pipeline_unavailable_and_socket_drop() {
    let _devices = list_output_devices();

    // Test unavailable named device graceful behavior (either clean fallback to default output or clean AudioError).
    let vol = Arc::new(AtomicU32::new(1.0f32.to_bits()));
    let muted = Arc::new(AtomicBool::new(false));
    let counters = Arc::new(PipelineCounters::default());
    let _player_res = AudioPlayer::start_with_counters(
        vol,
        muted,
        Some("__ACHLYS_NONEXISTENT_OUTPUT_DEVICE__"),
        AudioBufferMode::Auto,
        Some(Arc::clone(&counters)),
    );

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();

    rt.block_on(async {
        let (client, mut server) = tokio::io::duplex(4096);
        let server_task = tokio::spawn(async move {
            let _ = server.write_all(&0u32.to_be_bytes()).await;
            let _ = server.shutdown().await;
        });

        type AudioStatusLog = Arc<Mutex<Vec<(bool, Option<String>)>>>;
        let (_cancel_tx, cancel_rx) = watch::channel(false);
        let status_log: AudioStatusLog = Arc::new(Mutex::new(Vec::new()));
        let status_ref = Arc::clone(&status_log);
        let cfg = AudioStreamConfig {
            volume_bits: Arc::new(AtomicU32::new(1.0f32.to_bits())),
            muted: Arc::new(AtomicBool::new(false)),
            preferred_output_device: None,
            buffer_mode: AudioBufferMode::Auto,
            counters: Arc::clone(&counters),
        };
        AudioPipeline::run_stream(client, cfg, cancel_rx, move |active, note| {
            status_ref.lock().unwrap().push((active, note));
        })
        .await;
        let _ = server_task.await;

        let events = status_log.lock().unwrap();
        assert!(
            events
                .iter()
                .any(|(active, note)| !active && note.is_some()),
            "disabled audio codec must cleanly notify inactive status without stopping video"
        );
    });
}

#[test]
fn test_session_manager_repeated_restart_cancellation_and_cleanup() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();

    let missing_adb = AdbClient::with_path(PathBuf::from(r"C:\__achlys_missing__\adb.exe"));
    let settings = MirrorSettings::default();
    let mut manager = SessionManager::new(rt.handle().clone(), missing_adb, &settings);
    let ctx = egui::Context::default();

    for idx in 0..8 {
        manager.start_session(
            format!("TESTSERIAL{idx}"),
            "Test Phone".into(),
            None,
            None,
            settings.clone(),
            ctx.clone(),
        );
        std::thread::sleep(Duration::from_millis(12));
        let stop_begin = Instant::now();
        manager.stop_session_sync();
        assert!(
            stop_begin.elapsed() < Duration::from_secs(1),
            "stop_session_sync must finish quickly within bounded timeout"
        );
        assert!(!manager.is_busy());
        assert_eq!(manager.snapshot().phase, SessionPhase::Idle);
    }

    // Double start without manual stop must never leave duplicate sessions or panic.
    manager.start_session(
        "TESTSERIALA".into(),
        "Phone A".into(),
        None,
        None,
        settings.clone(),
        ctx.clone(),
    );
    manager.start_session(
        "TESTSERIALB".into(),
        "Phone B".into(),
        None,
        None,
        settings,
        ctx,
    );
    manager.stop_session_sync();
    assert!(!manager.is_busy());
    assert_eq!(manager.snapshot().phase, SessionPhase::Idle);
}

#[test]
fn test_telemetry_rate_tracker_win32_metrics_and_sanitized_export() {
    let counters = PipelineCounters::default();
    counters
        .video_packets_received
        .store(120, Ordering::Relaxed);
    counters.video_frames_decoded.store(120, Ordering::Relaxed);
    counters.video_frames_rendered.store(114, Ordering::Relaxed);
    counters
        .video_frames_dropped_stale
        .store(6, Ordering::Relaxed);
    counters.pool_allocations.store(10, Ordering::Relaxed);
    counters.pool_reuses.store(190, Ordering::Relaxed);
    counters
        .video_last_decode_us
        .store(1_500, Ordering::Relaxed);
    counters
        .video_last_present_interval_us
        .store(16_600, Ordering::Relaxed);
    counters.audio_last_decode_us.store(400, Ordering::Relaxed);
    counters.audio_latency_ms_x10.store(450, Ordering::Relaxed);

    let mut sampler = ProcessTelemetrySampler::new();
    sampler.sample_into(&counters);
    std::thread::sleep(Duration::from_millis(20));
    sampler.sample_into(&counters);

    let totals = counters.snapshot_totals();
    assert!(totals.sys_ram_working_mb_x10 > 0);
    assert!(totals.sys_thread_count >= 1);

    let mut tracker = RateTracker::default();
    let rates = tracker.compute_step(&totals, 2.0);
    assert!((rates.received_fps - 60.0).abs() < 0.1);
    assert!((rates.decoded_fps - 60.0).abs() < 0.1);
    assert!((rates.rendered_fps - 57.0).abs() < 0.1);
    assert!((rates.frame_drop_pct - 5.0).abs() < 0.1);
    assert!((rates.pool_reuse_pct - 95.0).abs() < 0.1);
    assert!((rates.decoder_processing_ms - 1.5).abs() < 0.01);
    assert!((rates.present_interval_ms - 16.6).abs() < 0.01);
    assert!(rates.cpu_percent >= 0.0 && rates.cpu_percent <= 100.0);

    let snap = BenchmarkSnapshot {
        app_version: "0.4.0".into(),
        captured_unix_s: 1_700_000_000,
        transport_mode: "USB".into(),
        multi_link_active: false,
        video_codec: "H.264".into(),
        decoder_backend: "D3D11VA".into(),
        resolution: "1080x2400".into(),
        target_fps: 60,
        totals,
        rates,
    };
    let json = serde_json::to_string_pretty(&snap).unwrap();
    assert!(json.contains("\"target_fps\": 60"));
    assert!(!json.contains("serial"));
}
