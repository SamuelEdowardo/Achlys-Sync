use crate::state::ConnectionPreference;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::ffi::{c_char, c_int, CStr};
use std::net::Ipv4Addr;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionType {
    Usb,
    Wifi,
    BluetoothPan,
}

impl ConnectionType {
    pub fn label(self) -> &'static str {
        match self {
            Self::Usb => "USB",
            Self::Wifi => "Wi-Fi",
            Self::BluetoothPan => "Bluetooth PAN",
        }
    }

    pub fn from_serial(serial: &str) -> Self {
        if serial.contains(':') || serial.contains("_adb-tls-") {
            Self::Wifi
        } else {
            Self::Usb
        }
    }
}

impl From<ConnectionType> for crate::state::backend::TransportKind {
    fn from(kind: ConnectionType) -> Self {
        match kind {
            ConnectionType::Usb => Self::Usb,
            ConnectionType::Wifi => Self::Wifi,
            ConnectionType::BluetoothPan => Self::BluetoothPan,
        }
    }
}

impl From<crate::state::backend::TransportKind> for ConnectionType {
    fn from(kind: crate::state::backend::TransportKind) -> Self {
        match kind {
            crate::state::backend::TransportKind::Usb => Self::Usb,
            crate::state::backend::TransportKind::Wifi => Self::Wifi,
            crate::state::backend::TransportKind::BluetoothPan => Self::BluetoothPan,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PreferredTransport {
    AutoFastestFirst,
    WifiFirst,
    BluetoothPanFirst,
}

impl PreferredTransport {
    pub fn label(self) -> &'static str {
        match self {
            Self::AutoFastestFirst => "Auto (Lowest RTT / USB > Wi-Fi > BT PAN)",
            Self::WifiFirst => "Wi-Fi priority",
            Self::BluetoothPanFirst => "Bluetooth PAN priority",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeviceAuthState {
    Authorized,
    Unauthorized,
    Offline,
    Other(String),
}

impl DeviceAuthState {
    pub fn from_adb_state(raw: &str) -> Self {
        match raw {
            "device" => Self::Authorized,
            "unauthorized" => Self::Unauthorized,
            "offline" => Self::Offline,
            other => Self::Other(other.to_string()),
        }
    }

    pub fn status_label(&self) -> &str {
        match self {
            Self::Authorized => "Connected",
            Self::Unauthorized => "Unauthorized (RSA pending)",
            Self::Offline => "Offline",
            Self::Other(s) => s.as_str(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdbDeviceEntry {
    pub serial: String,
    pub state: DeviceAuthState,
    pub connection_type: ConnectionType,
    pub product: Option<String>,
    pub model: Option<String>,
    pub device_codename: Option<String>,
}

/// Windows Bluetooth paired/connected phone entry queried from BluetoothApis.dll.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BluetoothDeviceSummary {
    pub name: String,
    pub address: String,
    pub connected: bool,
    pub authenticated: bool,
    pub is_phone: bool,
}

/// Unified representation of one physical Android phone across USB, Wi-Fi, and Bluetooth PAN links.
#[derive(Debug, Clone, PartialEq)]
pub struct LogicalDeviceGroup {
    pub hardware_serial: String,
    pub usb_serial: Option<String>,
    pub wifi_serial: Option<String>,
    pub bt_pan_serial: Option<String>,
    pub usb_rtt_ms: Option<f32>,
    pub wifi_rtt_ms: Option<f32>,
    pub bt_pan_rtt_ms: Option<f32>,
    pub model_hint: Option<String>,
}

impl LogicalDeviceGroup {
    pub fn select_transport(&self, priority: PreferredTransport) -> Option<(&str, ConnectionType)> {
        match priority {
            PreferredTransport::AutoFastestFirst => {
                // If both USB and Wi-Fi exist and measured RTT clearly shows one isn't blocked,
                // keep USB primary (lowest jitter / highest sustained bandwidth for video).
                if let Some(ref usb) = self.usb_serial {
                    Some((usb.as_str(), ConnectionType::Usb))
                } else if let Some(ref wifi) = self.wifi_serial {
                    Some((wifi.as_str(), ConnectionType::Wifi))
                } else {
                    self.bt_pan_serial
                        .as_deref()
                        .map(|b| (b, ConnectionType::BluetoothPan))
                }
            }
            PreferredTransport::WifiFirst => {
                if let Some(ref wifi) = self.wifi_serial {
                    Some((wifi.as_str(), ConnectionType::Wifi))
                } else if let Some(ref usb) = self.usb_serial {
                    Some((usb.as_str(), ConnectionType::Usb))
                } else {
                    self.bt_pan_serial
                        .as_deref()
                        .map(|b| (b, ConnectionType::BluetoothPan))
                }
            }
            PreferredTransport::BluetoothPanFirst => {
                if let Some(ref bt) = self.bt_pan_serial {
                    Some((bt.as_str(), ConnectionType::BluetoothPan))
                } else if let Some(ref usb) = self.usb_serial {
                    Some((usb.as_str(), ConnectionType::Usb))
                } else {
                    self.wifi_serial
                        .as_deref()
                        .map(|w| (w, ConnectionType::Wifi))
                }
            }
        }
    }

    pub fn contains_serial(&self, serial: &str) -> bool {
        self.usb_serial.as_deref() == Some(serial)
            || self.wifi_serial.as_deref() == Some(serial)
            || self.bt_pan_serial.as_deref() == Some(serial)
            || self.hardware_serial == serial
    }

    pub fn active_links_count(&self) -> usize {
        usize::from(self.usb_serial.is_some())
            + usize::from(self.wifi_serial.is_some())
            + usize::from(self.bt_pan_serial.is_some())
    }

    pub fn display_label(&self) -> String {
        let base = self
            .model_hint
            .clone()
            .unwrap_or_else(|| self.hardware_serial.clone());
        let mut links = Vec::with_capacity(3);
        if self.usb_serial.is_some() {
            links.push("USB");
        }
        if self.wifi_serial.is_some() {
            links.push("Wi-Fi");
        }
        if self.bt_pan_serial.is_some() {
            links.push("BT PAN");
        }
        if links.is_empty() {
            base
        } else {
            format!("{base} ({})", links.join(" + "))
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct AndroidDeviceInfo {
    pub hardware_serial: String,
    pub serial: String,
    pub usb_serial: Option<String>,
    pub wifi_serial: Option<String>,
    pub bt_pan_serial: Option<String>,
    pub usb_rtt_ms: Option<f32>,
    pub wifi_rtt_ms: Option<f32>,
    pub bt_pan_rtt_ms: Option<f32>,
    pub name: String,
    pub model: String,
    pub android_version: String,
    pub connection_type: ConnectionType,
    pub resolution: Option<(u32, u32)>,
    pub auth_state: DeviceAuthState,
}

impl AndroidDeviceInfo {
    pub fn resolution_label(&self) -> String {
        match self.resolution {
            Some((w, h)) => format!("{w} x {h}"),
            None => "Unknown".to_string(),
        }
    }

    pub fn active_links_count(&self) -> usize {
        usize::from(self.usb_serial.is_some())
            + usize::from(self.wifi_serial.is_some())
            + usize::from(self.bt_pan_serial.is_some())
    }

    pub fn has_dual_transport(&self) -> bool {
        self.active_links_count() >= 2
    }

    /// True when USB and Wi-Fi are both linked simultaneously so audio/telemetry offload can run.
    pub fn has_concurrent_offload_pair(&self) -> bool {
        self.usb_serial.is_some() && self.wifi_serial.is_some()
    }

    pub fn alternate_serial(&self) -> Option<&str> {
        match self.connection_type {
            ConnectionType::Usb => self
                .wifi_serial
                .as_deref()
                .or(self.bt_pan_serial.as_deref()),
            ConnectionType::Wifi => self.usb_serial.as_deref().or(self.bt_pan_serial.as_deref()),
            ConnectionType::BluetoothPan => {
                self.usb_serial.as_deref().or(self.wifi_serial.as_deref())
            }
        }
    }

    pub fn next_alternate_transport(
        &self,
        current: ConnectionType,
    ) -> Option<(&'static str, &str, PreferredTransport)> {
        let candidates: [(
            &'static str,
            Option<&str>,
            ConnectionType,
            PreferredTransport,
        ); 3] = [
            (
                "Use USB",
                self.usb_serial.as_deref(),
                ConnectionType::Usb,
                PreferredTransport::AutoFastestFirst,
            ),
            (
                "Use Wi-Fi",
                self.wifi_serial.as_deref(),
                ConnectionType::Wifi,
                PreferredTransport::WifiFirst,
            ),
            (
                "Use BT PAN",
                self.bt_pan_serial.as_deref(),
                ConnectionType::BluetoothPan,
                PreferredTransport::BluetoothPanFirst,
            ),
        ];
        candidates
            .into_iter()
            .find_map(|(label, serial, kind, prio)| {
                (kind != current)
                    .then_some(serial)
                    .flatten()
                    .map(|s| (label, s, prio))
            })
    }

    pub fn transport_label(&self) -> String {
        let links = [
            ("USB", self.usb_serial.is_some(), self.usb_rtt_ms),
            ("Wi-Fi", self.wifi_serial.is_some(), self.wifi_rtt_ms),
            ("BT PAN", self.bt_pan_serial.is_some(), self.bt_pan_rtt_ms),
        ];
        let parts: Vec<String> = links
            .into_iter()
            .filter(|(_, active, _)| *active)
            .map(|(name, _, rtt)| match rtt {
                Some(ms) => format!("{name} ({ms:.0}ms)"),
                None => name.to_string(),
            })
            .collect();
        if parts.is_empty() {
            self.connection_type.label().into()
        } else {
            parts.join(" + ")
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MdnsServiceKind {
    TlsConnect,
    TlsPairing,
    TcpLegacy,
}

impl MdnsServiceKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::TlsConnect => "Wireless ADB (Ready)",
            Self::TlsPairing => "Wireless Pairing Available",
            Self::TcpLegacy => "Wi-Fi ADB (TCP)",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MdnsAdbService {
    pub service_name: String,
    pub kind: MdnsServiceKind,
    pub endpoint: String,
    pub host: String,
    pub port: u16,
}

impl MdnsAdbService {
    pub fn friendly_name(&self) -> String {
        let cleaned = self
            .service_name
            .strip_prefix("adb-")
            .unwrap_or(&self.service_name);
        if let Some((head, _)) = cleaned.rsplit_once('-') {
            if !head.is_empty() {
                return format!("Android ({head})");
            }
        }
        if cleaned.is_empty() {
            "Android Wireless Device".to_string()
        } else {
            format!("Android ({cleaned})")
        }
    }

    pub fn serial_hint(&self) -> Option<&str> {
        let stripped = self.service_name.strip_prefix("adb-")?;
        match stripped.rsplit_once('-') {
            Some((head, _)) if !head.is_empty() => Some(head),
            None if !stripped.is_empty() => Some(stripped),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct DiscoverySnapshot {
    pub all_entries: Vec<AdbDeviceEntry>,
    pub logical_devices: Vec<LogicalDeviceGroup>,
    pub active_device: Option<AndroidDeviceInfo>,
    pub mdns_services: Vec<MdnsAdbService>,
    pub mdns_available: bool,
    pub bluetooth_has_radio: bool,
    pub bluetooth_devices: Vec<BluetoothDeviceSummary>,
    pub unauthorized_serial: Option<String>,
    pub offline_serial: Option<String>,
    pub extra_device_count: usize,
}

pub fn parse_adb_devices_output(output: &str) -> Vec<AdbDeviceEntry> {
    parse_adb_devices_with_bt_pan(output, &HashSet::new())
}

pub fn parse_adb_devices_with_bt_pan(
    output: &str,
    known_bt_pan_serials: &HashSet<String>,
) -> Vec<AdbDeviceEntry> {
    let mut entries = Vec::new();
    for raw_line in output.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with("List of devices") || line.starts_with('*') {
            continue;
        }
        let mut parts = line.split_whitespace();
        let Some(serial) = parts.next() else {
            continue;
        };
        let Some(state_str) = parts.next() else {
            continue;
        };

        let mut product = None;
        let mut model = None;
        let mut device_codename = None;
        for token in parts {
            if let Some(v) = token.strip_prefix("product:") {
                product = Some(v.to_string());
            } else if let Some(v) = token.strip_prefix("model:") {
                model = Some(v.replace('_', " "));
            } else if let Some(v) = token.strip_prefix("device:") {
                device_codename = Some(v.to_string());
            }
        }

        let conn_type = if known_bt_pan_serials.contains(serial) {
            ConnectionType::BluetoothPan
        } else {
            ConnectionType::from_serial(serial)
        };

        entries.push(AdbDeviceEntry {
            serial: serial.to_string(),
            state: DeviceAuthState::from_adb_state(state_str),
            connection_type: conn_type,
            product,
            model,
            device_codename,
        });
    }
    entries
}

pub fn parse_adb_mdns_services(output: &str) -> Vec<MdnsAdbService> {
    let mut services: Vec<MdnsAdbService> = Vec::new();
    for raw_line in output.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with("List of discovered") || line.starts_with('*') {
            continue;
        }
        let tokens: Vec<&str> = line.split_whitespace().collect();
        if tokens.len() < 3 {
            continue;
        }
        let service_name = tokens[0].trim();
        let service_type = tokens[1].trim().trim_end_matches('.');
        let endpoint = tokens[2].trim();

        let kind = match service_type {
            "_adb-tls-connect._tcp" => MdnsServiceKind::TlsConnect,
            "_adb-tls-pairing._tcp" => MdnsServiceKind::TlsPairing,
            "_adb._tcp" => MdnsServiceKind::TcpLegacy,
            _ => continue,
        };

        let Some((host_raw, port_raw)) = endpoint.rsplit_once(':') else {
            continue;
        };
        let host = host_raw.trim_matches(|c| c == '[' || c == ']').trim();
        let Ok(port) = port_raw.parse::<u16>() else {
            continue;
        };
        if host.is_empty() || port == 0 {
            continue;
        }

        let item = MdnsAdbService {
            service_name: service_name.to_string(),
            kind,
            endpoint: endpoint.to_string(),
            host: host.to_string(),
            port,
        };
        if !services
            .iter()
            .any(|s| s.kind == item.kind && s.endpoint == item.endpoint)
        {
            services.push(item);
        }
    }
    services
}

/// Extracts the Android device's local Wi-Fi IPv4 address from `ip -4 route` or `ip -4 addr` output.
pub fn parse_android_wlan_ip(output: &str) -> Option<String> {
    parse_android_iface_ip(output, &["wlan", "swlan", "wifi"], true)
}

/// Extracts the Android device's Bluetooth PAN tethering IPv4 address (`bt-pan` or `bnep*`).
pub fn parse_android_bt_pan_ip(output: &str) -> Option<String> {
    parse_android_iface_ip(output, &["bt-pan", "bnep", "bt_pan"], false)
}

fn parse_android_iface_ip(
    output: &str,
    iface_prefixes: &[&str],
    allow_non_cellular_fallback: bool,
) -> Option<String> {
    let mut fallback_ip = None;
    let mut in_target_iface = false;

    for raw_line in output.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }

        if allow_non_cellular_fallback {
            if let Some(ip) = parse_valid_lan_ipv4(line) {
                return Some(ip);
            }
        }

        if line.chars().next().is_some_and(|c| c.is_ascii_digit()) && line.contains(':') {
            let lower = line.to_ascii_lowercase();
            in_target_iface = iface_prefixes.iter().any(|p| lower.contains(p));
        }

        let lower_line = line.to_ascii_lowercase();
        let is_target_route = iface_prefixes
            .iter()
            .any(|p| lower_line.contains(&format!("dev {p}")));

        if let Some(src_ip) = extract_token_after(line, "src") {
            if let Some(ip) = parse_valid_lan_ipv4(src_ip) {
                if is_target_route {
                    return Some(ip);
                }
                if allow_non_cellular_fallback
                    && fallback_ip.is_none()
                    && !lower_line.contains("rmnet")
                    && !lower_line.contains("ccmni")
                    && !lower_line.contains("bt-pan")
                    && !lower_line.contains("bnep")
                {
                    fallback_ip = Some(ip);
                }
            }
        }

        if let Some(inet_tok) = extract_token_after(line, "inet") {
            let ip_part = inet_tok.split('/').next().unwrap_or(inet_tok);
            if let Some(ip) = parse_valid_lan_ipv4(ip_part) {
                if in_target_iface {
                    return Some(ip);
                }
                if allow_non_cellular_fallback
                    && fallback_ip.is_none()
                    && !lower_line.contains("scope host")
                {
                    fallback_ip = Some(ip);
                }
            }
        }
    }

    fallback_ip
}

fn extract_token_after<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    let mut iter = line.split_whitespace();
    while let Some(tok) = iter.next() {
        if tok == key {
            return iter.next();
        }
    }
    None
}

fn parse_valid_lan_ipv4(raw: &str) -> Option<String> {
    let addr: Ipv4Addr = raw.trim().parse().ok()?;
    if addr.is_loopback() || addr.is_unspecified() || addr.is_link_local() || addr.is_multicast() {
        return None;
    }
    Some(addr.to_string())
}

/// Groups ADB entries into distinct physical phones by hardware serial (`ro.serialno`).
pub fn group_logical_devices(
    entries_with_hw: &[(AdbDeviceEntry, Option<String>)],
    pref: ConnectionPreference,
) -> Vec<LogicalDeviceGroup> {
    let mut groups: Vec<LogicalDeviceGroup> = Vec::new();

    for (entry, hw_opt) in entries_with_hw {
        if entry.state != DeviceAuthState::Authorized || !matches_preference(entry, pref) {
            continue;
        }
        let hw_serial = hw_opt
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&entry.serial)
            .to_string();

        if let Some(existing) = groups.iter_mut().find(|g| g.hardware_serial == hw_serial) {
            match entry.connection_type {
                ConnectionType::Usb => {
                    if existing.usb_serial.is_none() {
                        existing.usb_serial = Some(entry.serial.clone());
                    }
                }
                ConnectionType::Wifi => {
                    if existing.wifi_serial.is_none() {
                        existing.wifi_serial = Some(entry.serial.clone());
                    }
                }
                ConnectionType::BluetoothPan => {
                    if existing.bt_pan_serial.is_none() {
                        existing.bt_pan_serial = Some(entry.serial.clone());
                    }
                }
            }
            if existing.model_hint.is_none() {
                existing.model_hint = entry.model.clone();
            }
        } else {
            let (usb_serial, wifi_serial, bt_pan_serial) = match entry.connection_type {
                ConnectionType::Usb => (Some(entry.serial.clone()), None, None),
                ConnectionType::Wifi => (None, Some(entry.serial.clone()), None),
                ConnectionType::BluetoothPan => (None, None, Some(entry.serial.clone())),
            };
            groups.push(LogicalDeviceGroup {
                hardware_serial: hw_serial,
                usb_serial,
                wifi_serial,
                bt_pan_serial,
                usb_rtt_ms: None,
                wifi_rtt_ms: None,
                bt_pan_rtt_ms: None,
                model_hint: entry.model.clone(),
            });
        }
    }

    groups
}

pub fn parse_wm_size(output: &str) -> Option<(u32, u32)> {
    let mut physical = None;
    let mut override_size = None;
    for line in output.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("Override size:") {
            override_size = parse_dimensions(rest.trim());
        } else if let Some(rest) = trimmed.strip_prefix("Physical size:") {
            physical = parse_dimensions(rest.trim());
        }
    }
    override_size.or(physical)
}

fn parse_dimensions(s: &str) -> Option<(u32, u32)> {
    let (w, h) = s.split_once('x')?;
    let w = w.trim().parse::<u32>().ok()?;
    let h = h.trim().parse::<u32>().ok()?;
    if w > 0 && h > 0 {
        Some((w, h))
    } else {
        None
    }
}

pub fn matches_preference(entry: &AdbDeviceEntry, pref: ConnectionPreference) -> bool {
    match pref {
        ConnectionPreference::Any => true,
        ConnectionPreference::UsbOnly => entry.connection_type == ConnectionType::Usb,
        ConnectionPreference::WifiOnly => matches!(
            entry.connection_type,
            ConnectionType::Wifi | ConnectionType::BluetoothPan
        ),
    }
}

#[cfg(windows)]
#[repr(C)]
#[derive(Clone, Copy)]
struct RmBtDevice {
    name: [c_char; 128],
    address: [c_char; 32],
    connected: c_int,
    authenticated: c_int,
    is_phone: c_int,
}

#[cfg(windows)]
extern "C" {
    fn rm_list_bluetooth_devices(
        out_list: *mut RmBtDevice,
        max_count: c_int,
        out_has_radio: *mut c_int,
    ) -> c_int;
    fn rm_read_clipboard_utf8(out_buf: *mut c_char, max_bytes: c_int) -> c_int;
}

/// Queries paired/connected Windows Bluetooth devices cleanly without blocking.
pub fn query_windows_bluetooth_devices() -> (bool, Vec<BluetoothDeviceSummary>) {
    #[cfg(windows)]
    {
        let mut raw = [RmBtDevice {
            name: [0; 128],
            address: [0; 32],
            connected: 0,
            authenticated: 0,
            is_phone: 0,
        }; 16];
        let mut has_radio: c_int = 0;
        let count = unsafe {
            rm_list_bluetooth_devices(raw.as_mut_ptr(), raw.len() as c_int, &mut has_radio)
        };
        let mut out = Vec::new();
        for item in raw.iter().take((count.max(0) as usize).min(raw.len())) {
            let name = unsafe { CStr::from_ptr(item.name.as_ptr()) }
                .to_string_lossy()
                .into_owned();
            let address = unsafe { CStr::from_ptr(item.address.as_ptr()) }
                .to_string_lossy()
                .into_owned();
            out.push(BluetoothDeviceSummary {
                name,
                address,
                connected: item.connected != 0,
                authenticated: item.authenticated != 0,
                is_phone: item.is_phone != 0,
            });
        }
        // Prioritize Android phones & connected devices at top of list.
        out.sort_by_key(|d| (!d.is_phone, !d.connected, !d.authenticated));
        (has_radio != 0, out)
    }
    #[cfg(not(windows))]
    {
        (false, Vec::new())
    }
}

pub fn read_windows_clipboard_utf8() -> Option<String> {
    #[cfg(windows)]
    {
        let mut buf = vec![0u8; 65536];
        let len =
            unsafe { rm_read_clipboard_utf8(buf.as_mut_ptr() as *mut c_char, buf.len() as c_int) };
        if len > 0 {
            let slice = &buf[..(len as usize).min(buf.len())];
            let s = String::from_utf8_lossy(slice).to_string();
            if !s.is_empty() {
                return Some(s);
            }
        }
        None
    }
    #[cfg(not(windows))]
    {
        None
    }
}
