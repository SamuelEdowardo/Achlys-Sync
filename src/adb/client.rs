use crate::adb::connection::{
    validate_ip_or_host, validate_mdns_service_name, validate_pairing_code, validate_port,
    validate_serial,
};
use crate::adb::discovery::{
    group_logical_devices, matches_preference, parse_adb_devices_with_bt_pan,
    parse_adb_mdns_services, parse_android_bt_pan_ip, parse_android_wlan_ip, parse_wm_size,
    query_windows_bluetooth_devices, AdbDeviceEntry, AndroidDeviceInfo,
    DeviceAuthState, DiscoverySnapshot, LogicalDeviceGroup, MdnsAdbService, MdnsServiceKind,
    PreferredTransport,
};
use crate::state::{AppError, AppResult, ConnectionPreference};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tracing::{debug, info, warn};

const ADB_CMD_TIMEOUT: Duration = Duration::from_secs(10);
const ADB_MDNS_TIMEOUT: Duration = Duration::from_secs(3);
const ADB_PAIR_TIMEOUT: Duration = Duration::from_secs(15);
const ADB_PUSH_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_ADB_TCPIP_PORT: u16 = 5555;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Debug, Clone)]
struct CachedDeviceProps {
    hardware_serial: String,
    name: String,
    model: String,
    android_version: String,
    resolution: Option<(u32, u32)>,
}

#[derive(Debug, Clone)]
pub struct HybridProvisionReport {
    pub wifi_target: Option<String>,
    pub bt_pan_target: Option<String>,
    pub wifi_rtt_ms: Option<f32>,
    pub bt_pan_rtt_ms: Option<f32>,
}

impl HybridProvisionReport {
    pub fn summary_message(&self) -> String {
        match (&self.wifi_target, &self.bt_pan_target) {
            (Some(_), Some(_)) => format!(
                "Tri-Link ready: USB + Wi-Fi{} + Bluetooth PAN{} active together.",
                fmt_rtt_suffix(self.wifi_rtt_ms),
                fmt_rtt_suffix(self.bt_pan_rtt_ms)
            ),
            (Some(_), None) => format!(
                "Dual-Link ready: USB + Wi-Fi{} active together for multi-path offload.",
                fmt_rtt_suffix(self.wifi_rtt_ms)
            ),
            (None, Some(_)) => format!(
                "USB + Bluetooth PAN{} active together.",
                fmt_rtt_suffix(self.bt_pan_rtt_ms)
            ),
            (None, None) => "No wireless or Bluetooth PAN network detected on phone.".into(),
        }
    }
}

fn fmt_rtt_suffix(rtt: Option<f32>) -> String {
    rtt.map(|ms| format!(" ({ms:.1} ms)"))
        .unwrap_or_default()
}

#[derive(Debug, Clone)]
pub struct AdbClient {
    adb_path: PathBuf,
    cache: Arc<Mutex<HashMap<String, CachedDeviceProps>>>,
    bt_pan_serials: Arc<Mutex<HashSet<String>>>,
    rtt_cache: Arc<Mutex<HashMap<String, f32>>>,
}

impl AdbClient {
    pub fn locate() -> AppResult<Self> {
        if let Some(path) = find_bundled_adb() {
            return Ok(Self::with_path(path));
        }
        if let Ok(output) = std::process::Command::new("adb").arg("version").output() {
            if output.status.success() {
                return Ok(Self::with_path(PathBuf::from("adb")));
            }
        }
        Err(AppError::AdbMissing)
    }

    pub fn with_path(adb_path: PathBuf) -> Self {
        Self {
            adb_path,
            cache: Arc::new(Mutex::new(HashMap::new())),
            bt_pan_serials: Arc::new(Mutex::new(HashSet::new())),
            rtt_cache: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn executable(&self) -> &Path {
        &self.adb_path
    }

    pub fn base_command(&self) -> Command {
        let mut cmd = Command::new(&self.adb_path);
        cmd.env("ADB_MDNS_AUTO_CONNECT", "adb-tls-connect,adb");
        #[cfg(windows)]
        {
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        cmd
    }

    async fn run_args(&self, args: &[&str], timeout: Duration) -> AppResult<String> {
        let mut cmd = self.base_command();
        cmd.args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let child = cmd
            .spawn()
            .map_err(|e| AppError::AdbFailed(format!("Could not start adb: {e}")))?;

        let output = tokio::time::timeout(timeout, child.wait_with_output())
            .await
            .map_err(|_| AppError::AdbFailed("ADB command timed out".into()))?
            .map_err(|e| AppError::AdbFailed(format!("ADB execution error: {e}")))?;

        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();

        if !output.status.success() {
            let msg = if !stderr.trim().is_empty() {
                stderr.trim().to_string()
            } else if !stdout.trim().is_empty() {
                stdout.trim().to_string()
            } else {
                format!("adb exited with status {}", output.status)
            };
            return Err(AppError::AdbFailed(msg));
        }

        Ok(stdout)
    }

    pub async fn start_server(&self) -> AppResult<()> {
        self.run_args(&["start-server"], ADB_CMD_TIMEOUT).await?;
        Ok(())
    }

    pub fn kill_server_blocking(&self) {
        let mut cmd = std::process::Command::new(&self.adb_path);
        cmd.arg("kill-server")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        let _ = cmd.status();
    }

    pub async fn devices(&self) -> AppResult<Vec<AdbDeviceEntry>> {
        let out = self.run_args(&["devices", "-l"], ADB_CMD_TIMEOUT).await?;
        let bt_set = self
            .bt_pan_serials
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        Ok(parse_adb_devices_with_bt_pan(&out, &bt_set))
    }

    pub async fn mdns_services(&self) -> (bool, Vec<MdnsAdbService>) {
        match self.run_args(&["mdns", "services"], ADB_MDNS_TIMEOUT).await {
            Ok(out) => (true, parse_adb_mdns_services(&out)),
            Err(err) => {
                debug!("ADB mDNS discovery check returned: {}", err);
                (false, Vec::new())
            }
        }
    }

    pub async fn getprop(&self, serial: &str, key: &str) -> AppResult<String> {
        validate_serial(serial)?;
        let out = self
            .run_args(&["-s", serial, "shell", "getprop", key], ADB_CMD_TIMEOUT)
            .await?;
        Ok(out.trim().to_string())
    }

    pub async fn measure_rtt_ms(&self, serial: &str) -> Option<f32> {
        if validate_serial(serial).is_err() {
            return None;
        }
        let start = Instant::now();
        if self
            .run_args(&["-s", serial, "shell", "true"], Duration::from_secs(2))
            .await
            .is_ok()
        {
            let ms = start.elapsed().as_secs_f32() * 1000.0;
            let mut rtts = self.rtt_cache.lock().unwrap_or_else(|e| e.into_inner());
            rtts.insert(serial.to_string(), ms);
            Some(ms)
        } else {
            None
        }
    }

    async fn fetch_and_cache_props(&self, entry: &AdbDeviceEntry) -> AppResult<CachedDeviceProps> {
        if let Some(cached) = self
            .cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&entry.serial)
            .cloned()
        {
            return Ok(cached);
        }

        validate_serial(&entry.serial)?;
        let hardware_serial = self
            .getprop(&entry.serial, "ro.serialno")
            .await
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| entry.serial.clone());

        let model = match self.getprop(&entry.serial, "ro.product.model").await {
            Ok(v) if !v.is_empty() => v,
            _ => entry.model.clone().unwrap_or_else(|| "Android Device".into()),
        };

        let market = self
            .getprop(&entry.serial, "ro.product.marketname")
            .await
            .ok()
            .filter(|v| !v.is_empty());
        let manufacturer = self
            .getprop(&entry.serial, "ro.product.manufacturer")
            .await
            .ok()
            .filter(|v| !v.is_empty());

        let name = market.unwrap_or_else(|| match manufacturer {
            Some(m) if !model.to_lowercase().starts_with(&m.to_lowercase()) => {
                format!("{m} {model}")
            }
            _ => model.clone(),
        });

        let android_version = self
            .getprop(&entry.serial, "ro.build.version.release")
            .await
            .ok()
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| "Unknown".into());

        let resolution = self
            .run_args(&["-s", &entry.serial, "shell", "wm", "size"], ADB_CMD_TIMEOUT)
            .await
            .ok()
            .and_then(|out| parse_wm_size(&out));

        let props = CachedDeviceProps {
            hardware_serial,
            name,
            model,
            android_version,
            resolution,
        };
        self.cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(entry.serial.clone(), props.clone());

        Ok(props)
    }

    pub async fn get_device_info(
        &self,
        entry: &AdbDeviceEntry,
        group: &LogicalDeviceGroup,
    ) -> AppResult<AndroidDeviceInfo> {
        let props = self.fetch_and_cache_props(entry).await?;
        Ok(AndroidDeviceInfo {
            hardware_serial: group.hardware_serial.clone(),
            serial: entry.serial.clone(),
            usb_serial: group.usb_serial.clone(),
            wifi_serial: group.wifi_serial.clone(),
            bt_pan_serial: group.bt_pan_serial.clone(),
            usb_rtt_ms: group.usb_rtt_ms,
            wifi_rtt_ms: group.wifi_rtt_ms,
            bt_pan_rtt_ms: group.bt_pan_rtt_ms,
            name: props.name,
            model: props.model,
            android_version: props.android_version,
            connection_type: entry.connection_type,
            resolution: props.resolution,
            auth_state: entry.state.clone(),
        })
    }

    pub async fn refresh_snapshot(
        &self,
        pref: ConnectionPreference,
        transport_priority: PreferredTransport,
        preferred_hardware_serial: Option<&str>,
        include_mdns_and_bt: bool,
        measure_rtt: bool,
    ) -> AppResult<DiscoverySnapshot> {
        let (devices_res, mdns_pair, bt_pair) = if include_mdns_and_bt {
            let bt_fut = tokio::task::spawn_blocking(query_windows_bluetooth_devices);
            let (d, m, b) = tokio::join!(self.devices(), self.mdns_services(), bt_fut);
            (d, m, b.unwrap_or((false, Vec::new())))
        } else {
            (self.devices().await, (true, Vec::new()), (false, Vec::new()))
        };

        let entries = devices_res?;
        let (mdns_available, raw_mdns) = mdns_pair;
        let (bluetooth_has_radio, bluetooth_devices) = bt_pair;

        // Prune disconnected serials from caches so stale device metadata never lingers.
        {
            let active_set: HashSet<&str> = entries.iter().map(|e| e.serial.as_str()).collect();
            self.cache
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .retain(|k, _| active_set.contains(k.as_str()));
            self.rtt_cache
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .retain(|k, _| active_set.contains(k.as_str()));
        }

        let filtered: Vec<AdbDeviceEntry> = entries
            .iter()
            .filter(|e| matches_preference(e, pref))
            .cloned()
            .collect();

        let unauthorized_serial = filtered
            .iter()
            .find(|e| e.state == DeviceAuthState::Unauthorized)
            .map(|e| e.serial.clone());

        let offline_serial = filtered
            .iter()
            .find(|e| e.state == DeviceAuthState::Offline)
            .map(|e| e.serial.clone());

        let mut entries_with_hw = Vec::with_capacity(entries.len());
        for entry in &entries {
            if entry.state == DeviceAuthState::Authorized {
                let hw = self
                    .fetch_and_cache_props(entry)
                    .await
                    .ok()
                    .map(|p| p.hardware_serial);
                entries_with_hw.push((entry.clone(), hw));
            } else {
                entries_with_hw.push((entry.clone(), None));
            }
        }

        let mut logical_devices = group_logical_devices(&entries_with_hw, pref);

        // Attach cached or freshly measured RTT telemetry per transport link.
        for grp in &mut logical_devices {
            if let Some(ref u) = grp.usb_serial {
                grp.usb_rtt_ms = if measure_rtt {
                    self.measure_rtt_ms(u).await
                } else {
                    self.rtt_cache
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .get(u)
                        .copied()
                };
            }
            if let Some(ref w) = grp.wifi_serial {
                grp.wifi_rtt_ms = if measure_rtt {
                    self.measure_rtt_ms(w).await
                } else {
                    self.rtt_cache
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .get(w)
                        .copied()
                };
            }
            if let Some(ref b) = grp.bt_pan_serial {
                grp.bt_pan_rtt_ms = if measure_rtt {
                    self.measure_rtt_ms(b).await
                } else {
                    self.rtt_cache
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .get(b)
                        .copied()
                };
            }
        }

        let selected_group = if let Some(wanted) = preferred_hardware_serial {
            logical_devices
                .iter()
                .find(|g| g.contains_serial(wanted))
                .or_else(|| pick_default_group(&logical_devices, transport_priority))
        } else {
            pick_default_group(&logical_devices, transport_priority)
        };

        let active_device = if let Some(group) = selected_group {
            if let Some((active_serial, _)) = group.select_transport(transport_priority) {
                if let Some(entry) = entries.iter().find(|e| e.serial == active_serial) {
                    match self.get_device_info(entry, group).await {
                        Ok(info) => Some(info),
                        Err(err) => {
                            warn!("Failed reading device info for {}: {}", entry.serial, err);
                            None
                        }
                    }
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        };

        let mdns_services = raw_mdns
            .into_iter()
            .filter(|svc| {
                if svc.kind == MdnsServiceKind::TlsPairing {
                    return true;
                }
                !entries.iter().any(|e| {
                    e.state == DeviceAuthState::Authorized
                        && (e.serial == svc.endpoint || e.serial.starts_with(&svc.service_name))
                })
            })
            .collect();

        Ok(DiscoverySnapshot {
            extra_device_count: logical_devices.len().saturating_sub(1),
            all_entries: entries,
            logical_devices,
            active_device,
            mdns_services,
            mdns_available,
            bluetooth_has_radio,
            bluetooth_devices,
            unauthorized_serial,
            offline_serial,
        })
    }

    pub async fn detect_device_wifi_ip(&self, usb_serial: &str) -> AppResult<String> {
        validate_serial(usb_serial)?;

        for cmd_args in [
            ["-s", usb_serial, "shell", "ip", "-4", "route"].as_slice(),
            ["-s", usb_serial, "shell", "ip", "-4", "addr", "show", "wlan0"].as_slice(),
            ["-s", usb_serial, "shell", "getprop", "dhcp.wlan0.ipaddress"].as_slice(),
        ] {
            if let Ok(out) = self.run_args(cmd_args, Duration::from_secs(4)).await {
                if let Some(ip) = parse_android_wlan_ip(&out) {
                    return validate_ip_or_host(&ip);
                }
            }
        }

        Err(AppError::AdbFailed(
            "Could not detect Android Wi-Fi address over USB. Turn on Wi-Fi on the phone on the same LAN and try again.".into(),
        ))
    }

    pub async fn detect_device_bt_pan_ip(&self, usb_serial: &str) -> Option<String> {
        if validate_serial(usb_serial).is_err() {
            return None;
        }
        if let Ok(out) = self
            .run_args(
                &["-s", usb_serial, "shell", "ip", "-4", "addr"],
                Duration::from_secs(3),
            )
            .await
        {
            if let Some(ip) = parse_android_bt_pan_ip(&out) {
                return validate_ip_or_host(&ip).ok();
            }
        }
        None
    }

    /// Combines USB + Wi-Fi (+ Bluetooth PAN if active on phone) with zero IP input needed.
    pub async fn enable_all_links_from_usb(
        &self,
        usb_serial: &str,
    ) -> AppResult<HybridProvisionReport> {
        validate_serial(usb_serial)?;
        let wifi_res = self.detect_device_wifi_ip(usb_serial).await;
        let bt_pan_ip = self.detect_device_bt_pan_ip(usb_serial).await;

        let wifi_ip = match (wifi_res, &bt_pan_ip) {
            (Ok(ip), _) => Some(ip),
            (Err(_), Some(_)) => None,
            (Err(err), None) => return Err(err),
        };

        let existing = self.devices().await.unwrap_or_default();
        let wifi_target = wifi_ip
            .as_ref()
            .map(|ip| format!("{ip}:{DEFAULT_ADB_TCPIP_PORT}"));
        let bt_pan_target = bt_pan_ip
            .as_ref()
            .map(|ip| format!("{ip}:{DEFAULT_ADB_TCPIP_PORT}"));

        let wifi_already = wifi_target.as_ref().is_some_and(|t| {
            existing
                .iter()
                .any(|d| d.serial == *t && d.state == DeviceAuthState::Authorized)
        });
        let bt_already = bt_pan_target.as_ref().is_some_and(|t| {
            existing
                .iter()
                .any(|d| d.serial == *t && d.state == DeviceAuthState::Authorized)
        });

        let need_tcpip = (wifi_ip.is_some() && !wifi_already) || (bt_pan_ip.is_some() && !bt_already);
        if need_tcpip {
            info!(
                "Enabling TCP/IP ADB on port {} via USB {}",
                DEFAULT_ADB_TCPIP_PORT, usb_serial
            );
            let port_str = DEFAULT_ADB_TCPIP_PORT.to_string();
            self.run_args(&["-s", usb_serial, "tcpip", &port_str], ADB_CMD_TIMEOUT)
                .await?;
        }

        let mut connected_wifi: Option<String> = if wifi_already { wifi_target.clone() } else { None };
        let mut last_wifi_err = None;
        if let (Some(ip), None) = (&wifi_ip, &connected_wifi) {
            for attempt in 0..5 {
                tokio::time::sleep(Duration::from_millis(if attempt == 0 { 650 } else { 400 })).await;
                match self.connect(ip, DEFAULT_ADB_TCPIP_PORT).await {
                    Ok(_) => {
                        connected_wifi = wifi_target.clone();
                        break;
                    }
                    Err(err) => last_wifi_err = Some(err),
                }
            }
        }

        let mut connected_bt: Option<String> = if bt_already { bt_pan_target.clone() } else { None };
        if let (Some(ip), None) = (&bt_pan_ip, &connected_bt) {
            if self.connect(ip, DEFAULT_ADB_TCPIP_PORT).await.is_ok() {
                connected_bt = bt_pan_target.clone();
            }
        }

        if let Some(ref bt_serial) = connected_bt {
            self.bt_pan_serials
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(bt_serial.clone());
        }

        if connected_wifi.is_none() && connected_bt.is_none() {
            return Err(last_wifi_err.unwrap_or_else(|| {
                AppError::AdbFailed(
                    "Device enabled wireless ADB but did not accept TCP connection on Wi-Fi or Bluetooth PAN".into(),
                )
            }));
        }

        let wifi_rtt_ms = match &connected_wifi {
            Some(s) => self.measure_rtt_ms(s).await,
            None => None,
        };
        let bt_pan_rtt_ms = match &connected_bt {
            Some(s) => self.measure_rtt_ms(s).await,
            None => None,
        };

        Ok(HybridProvisionReport {
            wifi_target: connected_wifi,
            bt_pan_target: connected_bt,
            wifi_rtt_ms,
            bt_pan_rtt_ms,
        })
    }

    pub async fn connect_mdns_service(&self, service: &MdnsAdbService) -> AppResult<String> {
        let _ = validate_mdns_service_name(&service.service_name)?;
        self.connect(&service.host, service.port).await?;
        Ok(service.endpoint.clone())
    }

    /// Pairs with an auto-discovered Wireless Debugging mDNS service using only the 6-digit code.
    pub async fn pair_mdns_service(
        &self,
        service: &MdnsAdbService,
        pairing_code: &str,
    ) -> AppResult<String> {
        let _ = validate_mdns_service_name(&service.service_name)?;
        let host = validate_ip_or_host(&service.host)?;
        let _ = self.pair(&host, service.port, pairing_code).await?;

        let hint = service.serial_hint().map(str::to_string);
        for _ in 0..5 {
            tokio::time::sleep(Duration::from_millis(450)).await;
            let (_, discovered) = self.mdns_services().await;
            if let Some(conn) = discovered.iter().find(|s| {
                s.kind == MdnsServiceKind::TlsConnect
                    && (s.host == host
                        || hint
                            .as_deref()
                            .is_some_and(|h| s.serial_hint() == Some(h)))
            }) {
                if self.connect(&conn.host, conn.port).await.is_ok() {
                    return Ok("Paired and connected wirelessly".into());
                }
            }
        }

        Ok("Paired wirelessly. Waiting for device connection service...".into())
    }

    /// Pairs with Android Wireless Debugging using stdin so pairing codes never appear in process args or logs.
    pub async fn pair(&self, host: &str, port: u16, pairing_code: &str) -> AppResult<String> {
        let host = validate_ip_or_host(host)?;
        let code = validate_pairing_code(pairing_code)?;
        let target = format!("{host}:{port}");
        info!("Initiating ADB wireless pairing with {}", target);

        let mut cmd = self.base_command();
        cmd.args(["pair", &target])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut child = cmd
            .spawn()
            .map_err(|e| AppError::AdbFailed(format!("Could not run adb pair: {e}")))?;

        if let Some(mut stdin) = child.stdin.take() {
            let mut line = Vec::with_capacity(code.len() + 1);
            line.extend_from_slice(code.as_bytes());
            line.push(b'\n');
            let _ = stdin.write_all(&line).await;
            let _ = stdin.shutdown().await;
        }

        let output = tokio::time::timeout(ADB_PAIR_TIMEOUT, child.wait_with_output())
            .await
            .map_err(|_| AppError::AdbFailed("Wireless pairing timed out".into()))?
            .map_err(|e| AppError::AdbFailed(format!("ADB pair execution error: {e}")))?;

        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();
        let combined = format!("{} {}", stdout.trim(), stderr.trim()).trim().to_string();

        if !output.status.success() || combined.to_lowercase().contains("failed") {
            return Err(AppError::AdbFailed(if combined.is_empty() {
                "Wireless pairing rejected by device".into()
            } else {
                combined
            }));
        }
        Ok(combined)
    }

    pub async fn connect(&self, host: &str, port: u16) -> AppResult<String> {
        let host = validate_ip_or_host(host)?;
        let _ = validate_port(&port.to_string())?;
        let target = format!("{host}:{port}");
        info!("Connecting ADB TCP/IP to {}", target);

        let out = self.run_args(&["connect", &target], ADB_CMD_TIMEOUT).await?;
        let lower = out.to_lowercase();
        if lower.contains("failed")
            || lower.contains("unable to connect")
            || lower.contains("cannot connect")
            || lower.contains("refused")
        {
            return Err(AppError::AdbFailed(out.trim().to_string()));
        }
        Ok(out.trim().to_string())
    }

    pub async fn disconnect(&self, target: &str) -> AppResult<()> {
        validate_serial(target)?;
        let _ = self.run_args(&["disconnect", target], ADB_CMD_TIMEOUT).await?;
        self.bt_pan_serials
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(target);
        Ok(())
    }

    pub async fn push_file(&self, serial: &str, local: &Path, remote: &str) -> AppResult<()> {
        validate_serial(serial)?;
        let local_str = local.to_str().ok_or_else(|| {
            AppError::InvalidInput("Server path contains invalid UTF-8".into())
        })?;
        debug!("Pushing {} to {}:{}", local_str, serial, remote);
        self.run_args(&["-s", serial, "push", local_str, remote], ADB_PUSH_TIMEOUT)
            .await?;
        Ok(())
    }

    pub async fn reverse(
        &self,
        serial: &str,
        remote_socket: &str,
        local_port: u16,
    ) -> AppResult<()> {
        validate_serial(serial)?;
        let remote = format!("localabstract:{remote_socket}");
        let local = format!("tcp:{local_port}");
        self.run_args(&["-s", serial, "reverse", &remote, &local], ADB_CMD_TIMEOUT)
            .await?;
        Ok(())
    }

    pub async fn reverse_remove(&self, serial: &str, remote_socket: &str) -> AppResult<()> {
        validate_serial(serial)?;
        let remote = format!("localabstract:{remote_socket}");
        let _ = self
            .run_args(
                &["-s", serial, "reverse", "--remove", &remote],
                Duration::from_secs(3),
            )
            .await;
        Ok(())
    }

    pub async fn forward(
        &self,
        serial: &str,
        local_port: u16,
        remote_socket: &str,
    ) -> AppResult<()> {
        validate_serial(serial)?;
        let local = format!("tcp:{local_port}");
        let remote = format!("localabstract:{remote_socket}");
        self.run_args(&["-s", serial, "forward", &local, &remote], ADB_CMD_TIMEOUT)
            .await?;
        Ok(())
    }

    pub async fn forward_remove(&self, serial: &str, local_port: u16) -> AppResult<()> {
        validate_serial(serial)?;
        let local = format!("tcp:{local_port}");
        let _ = self
            .run_args(
                &["-s", serial, "forward", "--remove", &local],
                Duration::from_secs(3),
            )
            .await;
        Ok(())
    }

    pub async fn kill_remote_scrcpy(&self, serial: &str) -> AppResult<()> {
        validate_serial(serial)?;
        let _ = self
            .run_args(
                &[
                    "-s",
                    serial,
                    "shell",
                    "pkill -f com.genymobile.scrcpy.Server >/dev/null 2>&1 || true",
                ],
                Duration::from_secs(3),
            )
            .await;
        Ok(())
    }

    pub async fn kill_remote_scrcpy_scid(&self, serial: &str, scid: u32) -> AppResult<()> {
        validate_serial(serial)?;
        let pattern = format!("scid={scid:08x}");
        let shell_cmd = format!("pkill -f {pattern} >/dev/null 2>&1 || true");
        let _ = self
            .run_args(&["-s", serial, "shell", &shell_cmd], Duration::from_secs(3))
            .await;
        Ok(())
    }
}

fn pick_default_group(
    groups: &[LogicalDeviceGroup],
    priority: PreferredTransport,
) -> Option<&LogicalDeviceGroup> {
    match priority {
        PreferredTransport::AutoFastestFirst => groups
            .iter()
            .find(|g| g.usb_serial.is_some())
            .or_else(|| groups.first()),
        PreferredTransport::WifiFirst => groups
            .iter()
            .find(|g| g.wifi_serial.is_some())
            .or_else(|| groups.first()),
        PreferredTransport::BluetoothPanFirst => groups
            .iter()
            .find(|g| g.bt_pan_serial.is_some())
            .or_else(|| groups.first()),
    }
}

pub fn find_resource_path(relative: &str) -> Option<PathBuf> {
    if let Ok(exe) = std::env::current_exe() {
        let mut cur = exe.parent().map(Path::to_path_buf);
        for _ in 0..6 {
            if let Some(dir) = cur {
                let candidate = dir.join("resources").join(relative);
                if candidate.exists() {
                    return Some(candidate);
                }
                cur = dir.parent().map(Path::to_path_buf);
            } else {
                break;
            }
        }
    }
    let cwd_candidate = PathBuf::from("resources").join(relative);
    if cwd_candidate.exists() {
        return Some(cwd_candidate);
    }
    None
}

fn find_bundled_adb() -> Option<PathBuf> {
    find_resource_path("adb/adb.exe")
}
