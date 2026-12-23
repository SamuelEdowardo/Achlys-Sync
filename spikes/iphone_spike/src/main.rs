use std::future::Future;
use std::io::Write;
use std::path::PathBuf;
use std::pin::Pin;
use std::time::{Duration, Instant};

use idevice::{
    Idevice, IdeviceError, IdeviceService, RsdService,
    amfi::AmfiClient,
    core_device::{
        CallInfoBlob, DisplayServiceClient, HevcDepacketizer, RtpPacket,
        build_screen_audio_offer, build_screen_video_offer, build_start_audio_parameters,
        build_start_video_parameters,
        hid::{
            ButtonState, IndigoHidClient, TOUCHSCREEN_STATE_CONTACT, TOUCHSCREEN_STATE_RELEASE,
            UniversalHidServiceClient,
        },
        parse_answer_media_blob,
    },
    core_device_proxy::CoreDeviceProxy,
    lockdown::LockdownClient,
    mobile_image_mounter::ImageMounter,
    pairing_file::PairingFile,
    provider::IdeviceProvider,
    rsd::RsdHandshake,
    springboardservices::SpringBoardServicesClient,
    usbmuxd::{Connection, UsbmuxdAddr, UsbmuxdConnection},
};

/// Wraps a USB provider with an in-memory pairing record so the spike never writes
/// pairing keys to disk or the repo when Apple Mobile Device Service rejects SavePairRecord.
#[derive(Debug)]
struct MemPairedProvider {
    inner: Box<dyn IdeviceProvider>,
    pairing: PairingFile,
}

impl IdeviceProvider for MemPairedProvider {
    fn connect(
        &self,
        port: u16,
    ) -> Pin<Box<dyn Future<Output = Result<Idevice, IdeviceError>> + Send>> {
        self.inner.connect(port)
    }

    fn label(&self) -> &str {
        self.inner.label()
    }

    fn get_pairing_file(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<PairingFile, IdeviceError>> + Send>> {
        let pf = self.pairing.clone();
        Box::pin(async move { Ok(pf) })
    }
}
use tracing_subscriber::EnvFilter;

/// Controller feature mask accepted by CoreDevice screen sharing negotiation.
const CLIENT_SUPPORTED_FEATURES: u64 = 140;

#[derive(Debug)]
struct Args {
    max_stage: u8,
    duration_secs: u64,
    ddi_dir: Option<PathBuf>,
    out_path: Option<PathBuf>,
    run_hid: bool,
    run_hid_seq: bool,
    run_nav_diag: bool,
    run_orientation: bool,
    do_pair: bool,
    tap_xy: (u16, u16),
    swipe: (u16, u16, u16, u16),
}

impl Default for Args {
    fn default() -> Self {
        Self {
            max_stage: 5,
            duration_secs: 10,
            ddi_dir: None,
            out_path: None,
            run_hid: false,
            run_hid_seq: false,
            run_nav_diag: false,
            run_orientation: false,
            do_pair: false,
            tap_xy: (32768, 32768),
            swipe: (32768, 48000, 32768, 16000),
        }
    }
}

fn parse_u16_pair(s: &str) -> Result<(u16, u16), String> {
    let mut it = s.split(',');
    let x = it
        .next()
        .ok_or_else(|| format!("expected X,Y, got '{s}'"))?
        .trim()
        .parse::<u16>()
        .map_err(|e| format!("bad X in '{s}': {e}"))?;
    let y = it
        .next()
        .ok_or_else(|| format!("expected X,Y, got '{s}'"))?
        .trim()
        .parse::<u16>()
        .map_err(|e| format!("bad Y in '{s}': {e}"))?;
    Ok((x, y))
}

fn parse_args() -> Result<Args, String> {
    let mut args = Args::default();
    let mut it = std::env::args().skip(1);
    while let Some(flag) = it.next() {
        match flag.as_str() {
            "--max-stage" => {
                let v = it.next().ok_or("missing value for --max-stage")?;
                args.max_stage = v.parse().map_err(|e| format!("bad --max-stage: {e}"))?;
            }
            "--duration" => {
                let v = it.next().ok_or("missing value for --duration")?;
                args.duration_secs = v.parse().map_err(|e| format!("bad --duration: {e}"))?;
            }
            "--ddi-dir" => {
                let v = it.next().ok_or("missing value for --ddi-dir")?;
                args.ddi_dir = Some(PathBuf::from(v));
            }
            "--out" => {
                let v = it.next().ok_or("missing value for --out")?;
                args.out_path = Some(PathBuf::from(v));
            }
            "--hid" => {
                args.run_hid = true;
            }
            "--hid-seq" => {
                args.run_hid = true;
                args.run_hid_seq = true;
            }
            "--nav-diag" => {
                args.run_hid = true;
                args.run_nav_diag = true;
            }
            "--orientation" => {
                args.run_orientation = true;
            }
            "--pair" => {
                args.do_pair = true;
            }
            "--tap" => {
                let v = it.next().ok_or("missing value for --tap")?;
                args.tap_xy = parse_u16_pair(&v)?;
                args.run_hid = true;
            }
            "--swipe" => {
                let v = it.next().ok_or("missing value for --swipe")?;
                let parts: Vec<&str> = v.split(',').collect();
                if parts.len() != 4 {
                    return Err(format!("expected X1,Y1,X2,Y2 for --swipe, got '{v}'"));
                }
                let x1 = parts[0].trim().parse::<u16>().map_err(|e| e.to_string())?;
                let y1 = parts[1].trim().parse::<u16>().map_err(|e| e.to_string())?;
                let x2 = parts[2].trim().parse::<u16>().map_err(|e| e.to_string())?;
                let y2 = parts[3].trim().parse::<u16>().map_err(|e| e.to_string())?;
                args.swipe = (x1, y1, x2, y2);
                args.run_hid = true;
            }
            other => {
                return Err(format!(
                    "unknown arg '{other}'\nUsage: iphone-spike [--max-stage 1..5] [--duration SECS] [--ddi-dir DIR] [--out FILE] [--hid] [--tap X,Y] [--swipe X1,Y1,X2,Y2]"
                ));
            }
        }
    }
    Ok(args)
}

fn get_plist_str(v: &plist::Value) -> String {
    v.as_string().map(str::to_string).unwrap_or_else(|| format!("{v:?}"))
}

fn main() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("warn"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .try_init();

    let args = match parse_args() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("[ARGS] {e}");
            std::process::exit(2);
        }
    };

    // Windows default thread stack is 1 MB; give the async spike plenty of headroom in debug builds.
    let res = std::thread::Builder::new()
        .stack_size(8 * 1024 * 1024)
        .spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .thread_stack_size(8 * 1024 * 1024)
                .build()
                .expect("build tokio runtime");
            rt.block_on(run_spike(args))
        })
        .expect("spawn spike thread")
        .join()
        .expect("spike thread panic");
    if let Err((stage, err)) = res {
        eprintln!("FAIL [{stage}]: {err}");
        std::process::exit(1);
    }
}

async fn run_spike(args: Args) -> Result<(), (&'static str, String)> {
    let args = &args;
    // -------------------------------------------------------------------------
    // Stage 1: USB connection via usbmuxd/lockdownd, pairing/trust, device info
    // -------------------------------------------------------------------------
    println!("=== STAGE 1: usbmuxd / lockdownd / pairing ===");
    let mut usbmuxd = UsbmuxdConnection::default()
        .await
        .map_err(|e| ("pairing", format!("usbmuxd connect failed: {e:?}")))?;
    let devs = usbmuxd
        .get_devices()
        .await
        .map_err(|e| ("pairing", format!("usbmuxd get_devices failed: {e:?}")))?;
    if devs.is_empty() {
        return Err(("pairing", "no iOS devices returned by usbmuxd".into()));
    }

    let usb_dev = devs
        .iter()
        .find(|d| d.connection_type == Connection::Usb)
        .ok_or_else(|| {
            (
                "pairing",
                format!("found {} device(s), none over USB: {devs:?}", devs.len()),
            )
        })?;
    println!(
        "USB device: device_id={} udid={} conn={:?}",
        usb_dev.device_id, usb_dev.udid, usb_dev.connection_type
    );

    let usbmuxd_addr = UsbmuxdAddr::from_env_var()
        .map_err(|e| ("pairing", format!("UsbmuxdAddr::from_env_var failed: {e:?}")))?;
    let mut provider: Box<dyn IdeviceProvider> =
        Box::new(usb_dev.to_provider(usbmuxd_addr, "achlys-sync-iphone-spike"));

    let mut lockdown = LockdownClient::connect(&*provider)
        .await
        .map_err(|e| ("pairing", format!("lockdownd connect failed: {e:?}")))?;

    // Check pairing/session; only re-pair when explicitly requested with --pair.
    let app_pairing_pf = if args.run_orientation || args.run_nav_diag {
        std::env::var_os("APPDATA")
            .map(|a| {
                PathBuf::from(a)
                    .join("AchlysSync")
                    .join("pairing")
                    .join(format!("{}.plist", usb_dev.udid))
            })
            .filter(|p| p.is_file())
            .and_then(|p| {
                std::fs::read(&p)
                    .ok()
                    .and_then(|b| PairingFile::from_bytes(&b).ok())
                    .map(|pf| (pf, p))
            })
    } else {
        None
    };
    let pairing_res = if args.do_pair {
        let mut pair_mux = UsbmuxdConnection::default()
            .await
            .map_err(|e| ("pairing", format!("usbmuxd reconnect for pair failed: {e:?}")))?;
        let buid = pair_mux
            .get_buid()
            .await
            .map_err(|e| ("pairing", format!("usbmuxd get_buid failed: {e:?}")))?;
        let host_id = uuid::Uuid::new_v4().to_string().to_uppercase();
        println!("Requesting pairing with iPhone (unlock screen & tap Trust if prompted)...");
        let mut pf = lockdown
            .pair(host_id, buid, Some("AchlysSync-Spike"))
            .await
            .map_err(|e| ("pairing", format!("lockdownd pair failed: {e:?}")))?;
        lockdown
            .start_session(&pf)
            .await
            .map_err(|e| ("pairing", format!("post-pair start_session failed: {e:?}")))?;
        pf.udid = Some(usb_dev.udid.clone());
        match pf.clone().serialize() {
            Ok(serialized) => match pair_mux.save_pair_record(&usb_dev.udid, serialized).await {
                Ok(()) => println!("New pairing record saved via usbmuxd (contents omitted)."),
                Err(e) => println!(
                    "WARN [pairing]: usbmuxd save_pair_record returned {e:?}; continuing with in-memory pairing record for this run."
                ),
            },
            Err(e) => println!("WARN [pairing]: pairing serialize failed: {e:?}"),
        }
        provider = Box::new(MemPairedProvider {
            inner: provider,
            pairing: pf,
        });
        Ok(())
    } else if let Some((pf, path)) = app_pairing_pf {
        println!("Pairing file loaded from per-user store: {}", path.display());
        let r = lockdown
            .start_session(&pf)
            .await
            .map(|_| ())
            .map_err(|e| ("pairing", format!("lockdownd start_session (app store) failed: {e:?}")));
        provider = Box::new(MemPairedProvider {
            inner: provider,
            pairing: pf,
        });
        r
    } else {
        match provider.get_pairing_file().await {
            Ok(pf) => {
                println!("Pairing file loaded (host_id={})", pf.host_id);
                lockdown
                    .start_session(&pf)
                    .await
                    .map(|_| ())
                    .map_err(|e| ("pairing", format!("lockdownd start_session failed: {e:?}")))
            }
            Err(e) => Err(("pairing", format!("get_pairing_file failed: {e:?}"))),
        }
    };
    if let Err(err) = pairing_res {
        // Still report public untrusted values for diagnostics before failing Stage 1.
        for key in ["ProductType", "ProductVersion", "BuildVersion"] {
            if let Ok(v) = lockdown.get_value(Some(key), None).await {
                println!("  {key} (untrusted): {}", get_plist_str(&v));
            }
        }
        return Err(err);
    }
    println!("Lockdown trusted session established.");

    let mut product_version = String::new();
    let mut unique_chip_id: u64 = 0;
    for key in [
        "DeviceName",
        "ProductType",
        "HardwareModel",
        "ProductVersion",
        "BuildVersion",
        "UniqueDeviceID",
        "UniqueChipID",
        "CPUArchitecture",
    ] {
        match lockdown.get_value(Some(key), None).await {
            Ok(v) => {
                if key == "ProductVersion" {
                    product_version = v.as_string().unwrap_or_default().to_string();
                } else if key == "UniqueChipID" {
                    unique_chip_id = v.as_unsigned_integer().unwrap_or(0);
                }
                println!("  {key}: {}", get_plist_str(&v));
            }
            Err(e) => println!("  {key}: <error: {e:?}>"),
        }
    }
    match lockdown
        .get_value(Some("DeveloperModeStatus"), Some("com.apple.security.mac.amfi"))
        .await
    {
        Ok(v) => println!("  DeveloperModeStatus: {}", get_plist_str(&v)),
        Err(e) => println!("  DeveloperModeStatus: <error: {e:?}>"),
    }
    println!("PASS [pairing]");

    if args.run_orientation {
        println!("\n=== PROBE: SpringBoardServicesClient::get_interface_orientation() ===");
        match SpringBoardServicesClient::connect(&*provider).await {
            Ok(mut sb) => {
                let end = Instant::now() + Duration::from_secs(args.duration_secs);
                while Instant::now() < end {
                    match sb.get_interface_orientation().await {
                        Ok(o) => println!(
                            "[{:5.1}s] lockdownd orientation = {:?} ({})",
                            (args.duration_secs as f64)
                                - end.saturating_duration_since(Instant::now()).as_secs_f64(),
                            o,
                            o as u8
                        ),
                        Err(e) => {
                            println!("lockdownd get_interface_orientation ERROR: {e:?}");
                            break;
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(400)).await;
                }
            }
            Err(e) => println!("SpringBoardServicesClient::connect ERROR: {e:?}"),
        }
        return Ok(());
    }

    // -------------------------------------------------------------------------
    // Stage 0: Developer Mode detection & reveal via com.apple.amfi.lockdown
    // (runs right after pairing/trust because lockdownd requires a trusted session
    // to start the com.apple.amfi.lockdown service).
    // -------------------------------------------------------------------------
    println!("\n=== STAGE 0: Developer Mode (com.apple.amfi.lockdown) ===");
    let mut amfi = AmfiClient::connect(&*provider)
        .await
        .map_err(|e| ("developer mode", format!("AmfiClient::connect failed: {e:?}")))?;
    let dev_mode_enabled = amfi
        .get_developer_mode_status()
        .await
        .map_err(|e| ("developer mode", format!("get_developer_mode_status failed: {e:?}")))?;
    println!("AMFI Developer Mode status: {dev_mode_enabled}");
    if !dev_mode_enabled {
        // com.apple.amfi.lockdown closes the socket after one request on iOS, so reconnect for reveal.
        let mut amfi_reveal = AmfiClient::connect(&*provider)
            .await
            .map_err(|e| ("developer mode", format!("AmfiClient reconnect for reveal failed: {e:?}")))?;
        let reveal_res = amfi_reveal.reveal_developer_mode_option_in_ui().await;
        match reveal_res {
            Ok(()) => {
                println!("AMFI reveal_developer_mode_option_in_ui() sent successfully.");
                return Err((
                    "developer mode",
                    "Developer Mode is OFF. Menu revealed in iPhone Settings — open Settings -> Privacy & Security -> Developer Mode -> turn ON -> Restart -> tap Turn On after reboot, then re-run the spike.".into(),
                ));
            }
            Err(e) => {
                return Err((
                    "developer mode",
                    format!("Developer Mode is OFF and reveal_developer_mode_option_in_ui failed: {e:?}"),
                ));
            }
        }
    }
    println!("PASS [developer mode]");

    if args.max_stage <= 1 {
        return Ok(());
    }

    // -------------------------------------------------------------------------
    // Stage 2: DDI check / mount (must be checked before CoreDevice DDI services)
    // Note: CoreDeviceProxy tunnel itself works before DDI, so we run tunnel
    // first (Stage 2) and DDI check/mount next (Stage 3) matching the prompt.
    // -------------------------------------------------------------------------
    println!("\n=== STAGE 2: CoreDeviceProxy / RemoteXPC tunnel ===");
    let proxy = CoreDeviceProxy::connect(&*provider)
        .await
        .map_err(|e| ("tunnel", format!("CoreDeviceProxy::connect failed: {e:?}")))?;
    let info = proxy.tunnel_info().clone();
    println!(
        "Tunnel info: client={} server={} rsd_port={} mtu={}",
        info.client_address, info.server_address, info.server_rsd_port, info.mtu
    );

    let adapter = proxy
        .create_software_tunnel()
        .map_err(|e| ("tunnel", format!("create_software_tunnel failed: {e:?}")))?;
    let mut adapter = adapter.to_async_handle();
    let rsd_stream = adapter
        .connect(info.server_rsd_port)
        .await
        .map_err(|e| ("tunnel", format!("RSD TCP connect failed: {e:?}")))?;
    let mut handshake = RsdHandshake::new(rsd_stream)
        .await
        .map_err(|e| ("tunnel", format!("RsdHandshake::new failed: {e:?}")))?;
    println!(
        "RSD handshake OK: {} service(s) advertised.",
        handshake.services.len()
    );
    for name in handshake.services.keys() {
        if name.contains("display")
            || name.contains("hid")
            || name.contains("screen")
            || name.contains("dtuhid")
            || name.contains("coredevice")
        {
            println!("  service: {name}");
        }
    }
    println!("PASS [tunnel]");
    if args.max_stage <= 2 {
        return Ok(());
    }

    // -------------------------------------------------------------------------
    // Stage 3: Developer Disk Image (DDI) check / mount
    // -------------------------------------------------------------------------
    println!("\n=== STAGE 3: Developer Disk Image (DDI) ===");
    let major_ios: u8 = product_version
        .split('.')
        .next()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let image_type = if major_ios < 17 {
        "Developer"
    } else {
        "Personalized"
    };

    let mut mounter = ImageMounter::connect(&*provider)
        .await
        .map_err(|e| ("DDI", format!("ImageMounter::connect failed: {e:?}")))?;
    let mounted = mounter
        .copy_devices()
        .await
        .map_err(|e| ("DDI", format!("copy_devices failed: {e:?}")))?;
    println!("Currently mounted images ({}):", mounted.len());
    for img in &mounted {
        println!("  {img:?}");
    }

    let lookup_res = mounter.lookup_image(image_type).await;
    let already_mounted = match &lookup_res {
        Ok(sig) if !sig.is_empty() => {
            println!("DDI '{image_type}' already mounted (signature {} bytes).", sig.len());
            true
        }
        Ok(_) => {
            println!("DDI '{image_type}' not mounted (empty signature).");
            false
        }
        Err(e) => {
            println!("DDI lookup_image('{image_type}') returned: {e:?}");
            false
        }
    };

    if !already_mounted {
        if let Some(ref ddi_dir) = args.ddi_dir {
            if major_ios < 17 {
                return Err((
                    "DDI",
                    format!("iOS {product_version} requires legacy DDI; spike handles iOS 17+ personalized DDI"),
                ));
            }
            let image_path = ddi_dir.join("Image.dmg");
            let manifest_path = ddi_dir.join("BuildManifest.plist");
            let trustcache_path = ddi_dir.join("Image.dmg.trustcache");
            let image = tokio::fs::read(&image_path)
                .await
                .map_err(|e| ("DDI", format!("read {}: {e}", image_path.display())))?;
            let manifest = tokio::fs::read(&manifest_path)
                .await
                .map_err(|e| ("DDI", format!("read {}: {e}", manifest_path.display())))?;
            let trustcache = tokio::fs::read(&trustcache_path)
                .await
                .map_err(|e| ("DDI", format!("read {}: {e}", trustcache_path.display())))?;

            println!(
                "Mounting personalized DDI from {} (ECID={unique_chip_id:#x}, dmg={}B, manifest={}B, tc={}B)...",
                ddi_dir.display(),
                image.len(),
                manifest.len(),
                trustcache.len()
            );
            mounter
                .mount_personalized_with_callback(
                    &*provider,
                    image,
                    trustcache,
                    &manifest,
                    None,
                    unique_chip_id,
                    async |((n, d), _)| {
                        let pct = (n as f64 / d.max(1) as f64) * 100.0;
                        print!("\r  upload progress: {pct:.1}%");
                        let _ = std::io::stdout().flush();
                        if n == d {
                            println!();
                        }
                    },
                    (),
                )
                .await
                .map_err(|e| ("DDI", format!("mount_personalized failed: {e:?}")))?;
            println!("DDI mounted successfully.");

            // Re-run RSD handshake after mounting so newly started DDI services are visible.
            let rsd_stream = adapter
                .connect(info.server_rsd_port)
                .await
                .map_err(|e| ("DDI", format!("post-DDI RSD reconnect failed: {e:?}")))?;
            handshake = RsdHandshake::new(rsd_stream)
                .await
                .map_err(|e| ("DDI", format!("post-DDI RsdHandshake failed: {e:?}")))?;
            println!(
                "Post-DDI RSD handshake OK: {} service(s) advertised.",
                handshake.services.len()
            );
            for name in handshake.services.keys() {
                if name.contains("display") || name.contains("hid") || name.contains("screen") {
                    println!("  service: {name}");
                }
            }
        } else {
            return Err((
                "DDI",
                format!(
                    "DDI '{image_type}' not mounted for iOS {product_version} and no --ddi-dir supplied"
                ),
            ));
        }
    }
    println!("PASS [DDI]");
    if args.max_stage <= 3 {
        return Ok(());
    }

    // -------------------------------------------------------------------------
    // Stage 4: DisplayService RTP/HEVC video stream
    // -------------------------------------------------------------------------
    println!("\n=== STAGE 4: DisplayService stream ===");
    let mut display = {
        let mut last_err = None;
        let mut connected = None;
        for attempt in 1..=4 {
            match DisplayServiceClient::connect_rsd(&mut adapter, &mut handshake).await {
                Ok(c) => {
                    connected = Some(c);
                    break;
                }
                Err(e) => {
                    println!("  connect_rsd attempt {attempt}/4 returned: {e:?}");
                    last_err = Some(e);
                    if attempt < 4 {
                        tokio::time::sleep(Duration::from_millis(800)).await;
                        if let Ok(rsd_stream) = adapter.connect(info.server_rsd_port).await {
                            if let Ok(hs) = RsdHandshake::new(rsd_stream).await {
                                handshake = hs;
                            }
                        }
                    }
                }
            }
        }
        match connected {
            Some(c) => c,
            None => {
                return Err((
                    "display",
                    format!(
                        "DisplayServiceClient::connect_rsd failed after 4 attempts: {:?}",
                        last_err.expect("last_err set")
                    ),
                ));
            }
        }
    };

    match display.get_media_support_info().await {
        Ok(support) => println!("Media support info: {support:?}"),
        Err(e) => println!("get_media_support_info warning: {e:?}"),
    }

    let audio_udp = adapter
        .bind_udp(0)
        .await
        .map_err(|e| ("display", format!("bind_udp(audio) failed: {e:?}")))?;
    let video_udp = adapter
        .bind_udp(0)
        .await
        .map_err(|e| ("display", format!("bind_udp(video) failed: {e:?}")))?;
    let receiver_ip = adapter.host_ip().to_string();
    let audio_port = audio_udp.local_port();
    let video_port = video_udp.local_port();
    let sender_ip = adapter.peer_ip().to_string();
    println!("Endpoints: receiver={receiver_ip} (audio:{audio_port}, video:{video_port}) sender={sender_ip}");

    let call_info = CallInfoBlob {
        call_id: 0,
        client_version: 1,
        device_type: "Mac17,7".into(),
        framework_version: "2205.3.1".into(),
        os_version: "25F71".into(),
        device_name: None,
        audio_device_uid: None,
    };

    let client_session_id = uuid::Uuid::new_v4();
    let audio_call_id = uuid::Uuid::new_v4().to_string().to_uppercase();
    let audio_offer = build_screen_audio_offer(&audio_call_id, &call_info)
        .map_err(|e| ("display", format!("build_screen_audio_offer failed: {e:?}")))?;
    let audio_params = build_start_audio_parameters(
        &receiver_ip,
        audio_port,
        &sender_ip,
        50000,
        audio_offer,
        CLIENT_SUPPORTED_FEATURES,
        client_session_id,
    );
    display
        .start_media_stream(audio_params)
        .await
        .map_err(|e| ("display", format!("audio start_media_stream failed: {e:?}")))?;
    println!("Audio stream started (session={client_session_id})");

    let video_call_id = uuid::Uuid::new_v4().to_string().to_uppercase();
    let our_ssrc = uuid::Uuid::new_v4().as_u128() as u32;
    let video_offer = build_screen_video_offer(&video_call_id, &call_info, our_ssrc)
        .map_err(|e| ("display", format!("build_screen_video_offer failed: {e:?}")))?;
    let video_params = build_start_video_parameters(
        &receiver_ip,
        video_port,
        &sender_ip,
        50001,
        video_offer,
        CLIENT_SUPPORTED_FEATURES,
        1,
        client_session_id,
    );
    let answer = display
        .start_media_stream(video_params)
        .await
        .map_err(|e| ("display", format!("video start_media_stream failed: {e:?}")))?;
    println!("Video stream started.");
    if let Some(blob_bytes) = answer
        .as_dictionary()
        .and_then(|d| d.get("negotiatorAnswer"))
        .and_then(|v| v.as_data())
    {
        match parse_answer_media_blob(blob_bytes) {
            Ok(parsed) => println!("Negotiated answer blob: {parsed:?}"),
            Err(e) => println!("parse_answer_media_blob warning: {e:?}"),
        }
    }
    match display.get_media_stream_server_status().await {
        Ok(status) => println!("Server status: {status:?}"),
        Err(e) => println!("get_media_stream_server_status warning: {e:?}"),
    }

    let mut out_file = if let Some(ref path) = args.out_path {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        Some(
            std::io::BufWriter::new(
                std::fs::File::create(path)
                    .map_err(|e| ("display", format!("create {}: {e}", path.display())))?,
            ),
        )
    } else {
        None
    };

    let mut depacketizer = HevcDepacketizer::new();
    let mut rtp_count: u64 = 0;
    let mut nal_bytes: u64 = 0;
    let mut frame_count: u64 = 0;
    let mut last_ts: Option<u32> = None;
    let mut first_pkt_at: Option<Instant> = None;
    let mut last_pkt_at: Option<Instant> = None;
    let start = Instant::now();
    let deadline = start + Duration::from_secs(args.duration_secs);

    // Optional HID stage runs while display stream stays active (dtuhidd auth gate).
    let mut hid_result: Option<Result<(), (&'static str, String)>> = None;
    let mut hid_done = !args.run_hid || args.max_stage < 5;

    loop {
        if !hid_done && (rtp_count > 0 || start.elapsed() >= Duration::from_secs(2)) {
            hid_done = true;
            let res = if args.run_nav_diag {
                run_nav_diag_stage(&mut adapter, &mut handshake, &mut display, &video_udp, start).await
            } else if args.run_hid_seq {
                run_hid_seq_stage(&mut adapter, &mut handshake, &video_udp).await
            } else {
                run_hid_stage(&mut adapter, &mut handshake, args).await
            };
            hid_result = Some(res);
            if args.run_hid_seq || args.run_nav_diag {
                break;
            }
        }

        let now = Instant::now();
        if now >= deadline {
            break;
        }
        let wait = (deadline - now).min(Duration::from_secs(5));
        match tokio::time::timeout(wait, video_udp.recv()).await {
            Ok(Ok(dg)) => {
                if let Some(pkt) = RtpPacket::parse(&dg.data) {
                    if rtp_count == 0 {
                        first_pkt_at = Some(Instant::now());
                        println!(
                            "First RTP: pt={} seq={} ts={} ssrc={:#x} marker={} payload={}B",
                            pkt.payload_type,
                            pkt.sequence_number,
                            pkt.timestamp,
                            pkt.ssrc,
                            pkt.marker,
                            pkt.payload.len()
                        );
                    }
                    last_pkt_at = Some(Instant::now());
                    if last_ts != Some(pkt.timestamp) {
                        last_ts = Some(pkt.timestamp);
                        frame_count += 1;
                    }
                    depacketizer.push(pkt.sequence_number, pkt.timestamp, pkt.payload);
                    let out = depacketizer.take_output();
                    if !out.is_empty() {
                        nal_bytes += out.len() as u64;
                        if let Some(ref mut f) = out_file {
                            let _ = f.write_all(&out);
                        }
                    }
                    rtp_count += 1;
                }
            }
            Ok(Err(e)) => {
                let _ = display.stop_media_stream().await;
                return Err(("display", format!("UDP recv error at {:.1}s: {e:?}", start.elapsed().as_secs_f32())));
            }
            Err(_) => {
                // Screen may be idle (no delta frame) or waiting for deadline; check again.
            }
        }
    }

    if let Some(ref mut f) = out_file {
        let _ = f.flush();
    }

    let elapsed = start.elapsed().as_secs_f64();
    let active_span = match (first_pkt_at, last_pkt_at) {
        (Some(a), Some(b)) if b > a => (b - a).as_secs_f64(),
        _ => elapsed,
    };
    let est_fps = if active_span > 0.0 {
        frame_count as f64 / active_span
    } else {
        0.0
    };
    println!(
        "Stream summary: elapsed={elapsed:.1}s rtp_packets={rtp_count} frames(ts_changes)={frame_count} est_fps={est_fps:.1} annexb_bytes={nal_bytes} vps_sps_pps={}",
        depacketizer.has_parameter_sets()
    );
    if let Some(ref p) = args.out_path {
        println!("Saved Annex-B HEVC stream to: {}", p.display());
    }

    if let Err(e) = display.stop_media_stream().await {
        eprintln!("WARN [display]: stop_media_stream failed: {e:?}");
    }
    drop(audio_udp);
    drop(video_udp);

    if rtp_count == 0 {
        return Err(("display", "received 0 RTP video packets".into()));
    }
    println!("PASS [display]");

    if let Some(res) = hid_result {
        res?;
    }

    Ok(())
}

async fn run_hid_stage(
    adapter: &mut idevice::tcp::handle::AdapterHandle,
    handshake: &mut RsdHandshake,
    args: &Args,
) -> Result<(), (&'static str, String)> {
    println!("\n=== STAGE 5: CoreDevice HID (tap + swipe) ===");
    let mut hid = UniversalHidServiceClient::connect_rsd(adapter, handshake)
        .await
        .map_err(|e| ("HID", format!("UniversalHidServiceClient::connect_rsd failed: {e:?}")))?;

    match hid.list_connected_services().await {
        Ok(surfaces) => {
            println!("Connected HID surfaces ({}):", surfaces.len());
            for s in &surfaces {
                println!("  {s:?}");
            }
        }
        Err(e) => println!("list_connected_services warning: {e:?}"),
    }

    let (tx, ty) = args.tap_xy;
    let t0 = Instant::now();
    hid.tap(tx, ty)
        .await
        .map_err(|e| ("HID", format!("tap({tx}, {ty}) failed: {e:?}")))?;
    println!(
        "Sent TAP ({tx}, {ty}) in {:.1} ms (watch iPhone screen for visual effect).",
        t0.elapsed().as_secs_f64() * 1000.0
    );

    tokio::time::sleep(Duration::from_millis(1500)).await;

    let (x1, y1, x2, y2) = args.swipe;
    let t1 = Instant::now();
    hid.drag(x1, y1, x2, y2, 12, 16)
        .await
        .map_err(|e| ("HID", format!("swipe({x1},{y1}->{x2},{y2}) failed: {e:?}")))?;
    println!(
        "Sent SWIPE ({x1},{y1}) -> ({x2},{y2}) in {:.1} ms (watch iPhone screen for visual effect).",
        t1.elapsed().as_secs_f64() * 1000.0
    );

    println!("PASS [HID]");
    Ok(())
}

async fn drain_udp_for(
    video_udp: &idevice::tcp::handle::UdpSocketHandle,
    duration: Duration,
) {
    let end = Instant::now() + duration;
    while Instant::now() < end {
        let rem = end.saturating_duration_since(Instant::now());
        if tokio::time::timeout(rem, video_udp.recv()).await.is_err() {
            break;
        }
    }
}

async fn run_hid_seq_stage(
    adapter: &mut idevice::tcp::handle::AdapterHandle,
    handshake: &mut RsdHandshake,
    video_udp: &idevice::tcp::handle::UdpSocketHandle,
) -> Result<(), (&'static str, String)> {
    println!("\n=== STAGE 5 (HID-SEQ): 4-step visible verification ===");
    let mut hid = UniversalHidServiceClient::connect_rsd(adapter, handshake)
        .await
        .map_err(|e| ("HID", format!("UniversalHidServiceClient::connect_rsd failed: {e:?}")))?;

    // 1. Tap center (32768, 32768)
    let t1 = Instant::now();
    hid.tap(32768, 32768)
        .await
        .map_err(|e| ("HID", format!("step 1 tap(32768,32768) failed: {e:?}")))?;
    let d1 = t1.elapsed().as_secs_f64() * 1000.0;
    println!("1. TAP (32768, 32768): OK | total={d1:.1} ms | send_overhead={:.1} ms (minus 50 ms hold)", (d1 - 50.0).max(0.0));

    drain_udp_for(video_udp, Duration::from_secs(2)).await;

    // 2. Swipe up (32768, 52000) -> (32768, 16000)
    let t2 = Instant::now();
    hid.drag(32768, 52000, 32768, 16000, 12, 16)
        .await
        .map_err(|e| ("HID", format!("step 2 swipe_up failed: {e:?}")))?;
    let d2 = t2.elapsed().as_secs_f64() * 1000.0;
    println!("2. SWIPE UP (32768,52000 -> 32768,16000): OK | total={d2:.1} ms | send_overhead={:.1} ms (minus 192 ms drag steps)", (d2 - 192.0).max(0.0));

    drain_udp_for(video_udp, Duration::from_secs(2)).await;

    // 3. Swipe down (32768, 16000) -> (32768, 52000)
    let t3 = Instant::now();
    hid.drag(32768, 16000, 32768, 52000, 12, 16)
        .await
        .map_err(|e| ("HID", format!("step 3 swipe_down failed: {e:?}")))?;
    let d3 = t3.elapsed().as_secs_f64() * 1000.0;
    println!("3. SWIPE DOWN (32768,16000 -> 32768,52000): OK | total={d3:.1} ms | send_overhead={:.1} ms (minus 192 ms drag steps)", (d3 - 192.0).max(0.0));

    drain_udp_for(video_udp, Duration::from_secs(2)).await;

    // 4. Tap center again (32768, 32768)
    let t4 = Instant::now();
    hid.tap(32768, 32768)
        .await
        .map_err(|e| ("HID", format!("step 4 tap(32768,32768) failed: {e:?}")))?;
    let d4 = t4.elapsed().as_secs_f64() * 1000.0;
    println!("4. TAP (32768, 32768): OK | total={d4:.1} ms | send_overhead={:.1} ms (minus 50 ms hold)", (d4 - 50.0).max(0.0));

    // Brief settle so the final tap processes before the stream closes.
    drain_udp_for(video_udp, Duration::from_millis(500)).await;

    println!("PASS [HID-SEQ]");
    Ok(())
}

async fn run_nav_diag_stage(
    adapter: &mut idevice::tcp::handle::AdapterHandle,
    handshake: &mut RsdHandshake,
    display: &mut DisplayServiceClient<Box<dyn idevice::ReadWrite>>,
    video_udp: &idevice::tcp::handle::UdpSocketHandle,
    session_start: Instant,
) -> Result<(), (&'static str, String)> {
    println!("\n=== NAV-DIAG: Home (Indigo) + Recent (swipe+hold) + Back (edge swipe) ===");
    let mut hid = UniversalHidServiceClient::connect_rsd(adapter, handshake)
        .await
        .map_err(|e| ("HID", format!("UniversalHidServiceClient connect failed: {e:?}")))?;
    let surfaces = hid.list_connected_services().await.unwrap_or_default();
    println!("[{:6.3}s] HID surfaces ({}):", session_start.elapsed().as_secs_f64(), surfaces.len());
    for s in &surfaces {
        println!("  id={} product={:?} page={:?} usage={:?}", s.service_id, s.product, s.primary_usage_page, s.primary_usage);
    }
    let mut indigo = match IndigoHidClient::connect_rsd(adapter, handshake).await {
        Ok(c) => {
            println!("[{:6.3}s] Indigo connected OK", session_start.elapsed().as_secs_f64());
            Some(c)
        }
        Err(e) => {
            println!("[{:6.3}s] Indigo connect ERROR: {e:?}", session_start.elapsed().as_secs_f64());
            None
        }
    };

    let (ev_tx, mut ev_rx) = tokio::sync::mpsc::channel::<&'static str>(8);
    let hid_handle = tokio::spawn(async move {
        // Test 1: Home button via Indigo (0x0C, 0x40)
        if let Some(ref mut ind) = indigo {
            let _ = ev_tx.send("HOME_START").await;
            let r1 = tokio::time::timeout(Duration::from_millis(800), ind.send_button(0x0C, 0x40, ButtonState::Down)).await;
            tokio::time::sleep(Duration::from_millis(40)).await;
            let r2 = tokio::time::timeout(Duration::from_millis(800), ind.send_button(0x0C, 0x40, ButtonState::Up)).await;
            println!("  INDIGO HOME result: down={r1:?} up={r2:?}");
            let _ = ev_tx.send("HOME_END").await;
        }
        tokio::time::sleep(Duration::from_secs(2)).await;

        // Test 2: Recent swipe+hold
        let _ = ev_tx.send("RECENT_START").await;
        for i in 0..=12usize {
            let t = i as f32 / 12.0;
            let y = ((0.99 + (0.58 - 0.99) * t) * 65535.0).round() as u16;
            let _ = tokio::time::timeout(Duration::from_millis(800), hid.send_touchscreen(TOUCHSCREEN_STATE_CONTACT, 32768, y, None)).await;
            tokio::time::sleep(Duration::from_millis(16)).await;
        }
        tokio::time::sleep(Duration::from_millis(450)).await;
        let _ = tokio::time::timeout(Duration::from_millis(800), hid.send_touchscreen(TOUCHSCREEN_STATE_RELEASE, 32768, 38010, None)).await;
        let _ = ev_tx.send("RECENT_END").await;
        tokio::time::sleep(Duration::from_secs(2)).await;

        // Test 3: Back left-edge swipe
        let _ = ev_tx.send("BACK_START").await;
        for i in 0..=10usize {
            let t = i as f32 / 10.0;
            let x = ((0.01 + (0.65 - 0.01) * t) * 65535.0).round() as u16;
            let _ = tokio::time::timeout(Duration::from_millis(800), hid.send_touchscreen(TOUCHSCREEN_STATE_CONTACT, x, 32768, None)).await;
            tokio::time::sleep(Duration::from_millis(16)).await;
        }
        let _ = tokio::time::timeout(Duration::from_millis(800), hid.send_touchscreen(TOUCHSCREEN_STATE_RELEASE, 42598, 32768, None)).await;
        let _ = ev_tx.send("BACK_END").await;
        tokio::time::sleep(Duration::from_secs(2)).await;
        let _ = ev_tx.send("DONE").await;
    });

    let mut last_rtp = Instant::now();
    let mut rtp_after_mark = 0u64;
    let mut max_gap_ms = 0.0f64;
    let mut current_phase = "PRE";
    let mut mark_at = Instant::now();
    let deadline = Instant::now() + Duration::from_secs(12);
    loop {
        if Instant::now() >= deadline {
            println!("[{:6.3}s] DIAG deadline hit", session_start.elapsed().as_secs_f64());
            break;
        }
        tokio::select! {
            biased;
            maybe_ev = ev_rx.recv() => {
                let Some(tag) = maybe_ev else { break; };
                let now = Instant::now();
                println!(
                    "[{:6.3}s] MARK {tag} (prev={current_phase} rtp_packets={rtp_after_mark} last_rtp_age={:.1}ms max_gap={max_gap_ms:.1}ms)",
                    session_start.elapsed().as_secs_f64(),
                    last_rtp.elapsed().as_secs_f64() * 1000.0
                );
                current_phase = tag;
                rtp_after_mark = 0;
                max_gap_ms = 0.0;
                mark_at = now;
                if tag == "DONE" {
                    break;
                }
            }
            dg = video_udp.recv() => {
                match dg {
                    Ok(_) => {
                        let now = Instant::now();
                        let gap = now.duration_since(last_rtp).as_secs_f64() * 1000.0;
                        if gap > max_gap_ms { max_gap_ms = gap; }
                        if rtp_after_mark == 0 && gap > 150.0 {
                            println!(
                                "[{:6.3}s] FIRST RTP after {current_phase} (gap={gap:.1}ms, since_mark={:.1}ms)",
                                session_start.elapsed().as_secs_f64(),
                                now.duration_since(mark_at).as_secs_f64() * 1000.0
                            );
                        }
                        last_rtp = now;
                        rtp_after_mark += 1;
                    }
                    Err(e) => {
                        println!("[{:6.3}s] video_udp.recv ERROR: {e:?}", session_start.elapsed().as_secs_f64());
                        break;
                    }
                }
            }
        }
    }
    let _ = hid_handle.await;
    let status = tokio::time::timeout(Duration::from_secs(2), display.get_media_stream_server_status()).await;
    println!("[{:6.3}s] server_status after diag: ok={}", session_start.elapsed().as_secs_f64(), matches!(status, Ok(Ok(_))));
    if let Ok(Err(e)) = status {
        println!("  server_status ERROR: {e:?}");
    }
    Ok(())
}
