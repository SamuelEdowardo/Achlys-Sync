use crate::state::ConnectionPreference;
use std::net::Ipv4Addr;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionType {
    Usb,
    Wifi,
}

impl ConnectionType {
    pub fn label(self) -> &'static str {
        match self {
            Self::Usb => "USB",
            Self::Wifi => "Wi-Fi",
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreferredTransport {
    AutoUsbFirst,
    WifiFirst,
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

/// Unified representation of one physical Android phone across USB and Wi-Fi links.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogicalDeviceGroup {
    pub hardware_serial: String,
    pub usb_serial: Option<String>,
    pub wifi_serial: Option<String>,
    pub model_hint: Option<String>,
}

impl LogicalDeviceGroup {
    pub fn select_transport(&self, priority: PreferredTransport) -> Option<(&str, ConnectionType)> {
        match priority {
            PreferredTransport::AutoUsbFirst => {
                if let Some(ref usb) = self.usb_serial {
                    Some((usb.as_str(), ConnectionType::Usb))
                } else {
                    self.wifi_serial
                        .as_deref()
                        .map(|w| (w, ConnectionType::Wifi))
                }
            }
            PreferredTransport::WifiFirst => {
                if let Some(ref wifi) = self.wifi_serial {
                    Some((wifi.as_str(), ConnectionType::Wifi))
                } else {
                    self.usb_serial
                        .as_deref()
                        .map(|u| (u, ConnectionType::Usb))
                }
            }
        }
    }

    pub fn contains_serial(&self, serial: &str) -> bool {
        self.usb_serial.as_deref() == Some(serial)
            || self.wifi_serial.as_deref() == Some(serial)
            || self.hardware_serial == serial
    }

    pub fn display_label(&self) -> String {
        let base = self
            .model_hint
            .clone()
            .unwrap_or_else(|| self.hardware_serial.clone());
        match (&self.usb_serial, &self.wifi_serial) {
            (Some(_), Some(_)) => format!("{base} (USB + Wi-Fi)"),
            (Some(_), None) => format!("{base} (USB)"),
            (None, Some(_)) => format!("{base} (Wi-Fi)"),
            (None, None) => base,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AndroidDeviceInfo {
    pub hardware_serial: String,
    pub serial: String,
    pub usb_serial: Option<String>,
    pub wifi_serial: Option<String>,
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

    pub fn has_dual_transport(&self) -> bool {
        self.usb_serial.is_some() && self.wifi_serial.is_some()
    }

    pub fn alternate_serial(&self) -> Option<&str> {
        match self.connection_type {
            ConnectionType::Usb => self.wifi_serial.as_deref(),
            ConnectionType::Wifi => self.usb_serial.as_deref(),
        }
    }

    pub fn transport_label(&self) -> &'static str {
        if self.has_dual_transport() {
            match self.connection_type {
                ConnectionType::Usb => "USB + Wi-Fi (USB active)",
                ConnectionType::Wifi => "USB + Wi-Fi (Wi-Fi active)",
            }
        } else {
            self.connection_type.label()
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
        // Android mDNS names typically look like "adb-SERIAL-random". Strip redundant noise cleanly.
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

    /// Returns a probable hardware serial prefix when Android uses `adb-<SERIAL>-<suffix>`.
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
    pub unauthorized_serial: Option<String>,
    pub offline_serial: Option<String>,
    pub extra_device_count: usize,
}

pub fn parse_adb_devices_output(output: &str) -> Vec<AdbDeviceEntry> {
    let mut entries = Vec::new();
    for raw_line in output.lines() {
        let line = raw_line.trim();
        if line.is_empty()
            || line.starts_with("List of devices")
            || line.starts_with('*')
        {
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

        entries.push(AdbDeviceEntry {
            serial: serial.to_string(),
            state: DeviceAuthState::from_adb_state(state_str),
            connection_type: ConnectionType::from_serial(serial),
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
        if line.is_empty()
            || line.starts_with("List of discovered")
            || line.starts_with('*')
        {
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
    // 1. Prefer Wi-Fi interfaces explicitly (`wlan`, `swlan`, `wifi`) in `ip -4 route`.
    let mut fallback_ip = None;
    let mut in_wifi_iface = false;

    for raw_line in output.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }

        // Handle plain single-line property output (e.g. `getprop dhcp.wlan0.ipaddress`).
        if let Some(ip) = parse_valid_lan_ipv4(line) {
            return Some(ip);
        }

        // Check `ip -4 addr` interface header (`3: wlan0: <BROADCAST,...>`).
        if line.chars().next().is_some_and(|c| c.is_ascii_digit()) && line.contains(':') {
            let lower = line.to_ascii_lowercase();
            in_wifi_iface = lower.contains("wlan") || lower.contains("wifi");
        }

        // Check `ip -4 route` line (`192.168.1.0/24 dev wlan0 proto kernel scope link src 192.168.1.42`).
        let is_wifi_route = line.contains("dev wlan")
            || line.contains("dev swlan")
            || line.contains("dev wifi");

        if let Some(src_ip) = extract_token_after(line, "src") {
            if let Some(ip) = parse_valid_lan_ipv4(src_ip) {
                if is_wifi_route {
                    return Some(ip);
                }
                if fallback_ip.is_none() && !line.contains("rmnet") && !line.contains("ccmni") {
                    fallback_ip = Some(ip);
                }
            }
        }

        // Check `ip -4 addr` `inet 192.168.1.42/24` line.
        if let Some(inet_tok) = extract_token_after(line, "inet") {
            let ip_part = inet_tok.split('/').next().unwrap_or(inet_tok);
            if let Some(ip) = parse_valid_lan_ipv4(ip_part) {
                if in_wifi_iface {
                    return Some(ip);
                }
                if fallback_ip.is_none() && !line.contains("scope host") {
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
            }
            if existing.model_hint.is_none() {
                existing.model_hint = entry.model.clone();
            }
        } else {
            let (usb_serial, wifi_serial) = match entry.connection_type {
                ConnectionType::Usb => (Some(entry.serial.clone()), None),
                ConnectionType::Wifi => (None, Some(entry.serial.clone())),
            };
            groups.push(LogicalDeviceGroup {
                hardware_serial: hw_serial,
                usb_serial,
                wifi_serial,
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
        ConnectionPreference::WifiOnly => entry.connection_type == ConnectionType::Wifi,
    }
}
