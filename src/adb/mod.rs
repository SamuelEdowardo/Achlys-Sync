pub mod client;
pub mod connection;
pub mod discovery;

pub use client::AdbClient;
pub use connection::{
    validate_ip_or_host, validate_mdns_service_name, validate_pairing_code, validate_port,
    validate_serial,
};
pub use discovery::{
    group_logical_devices, parse_adb_devices_output, parse_adb_mdns_services,
    parse_android_wlan_ip, AdbDeviceEntry, AndroidDeviceInfo, ConnectionType, DeviceAuthState,
    DiscoverySnapshot, LogicalDeviceGroup, MdnsAdbService, MdnsServiceKind, PreferredTransport,
};
