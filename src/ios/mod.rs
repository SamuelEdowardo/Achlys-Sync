pub mod audio;
pub mod ddi;
pub mod hid;
pub mod session;

pub use ddi::{
    verify_and_import_ddi_dir, DdiConsentDecision, DdiConsentReason, DdiConsentRequest,
    DdiImportResult,
};
pub use session::IosBackend;

use idevice::lockdown::LockdownClient;
use idevice::usbmuxd::{Connection, UsbmuxdAddr, UsbmuxdConnection};
use idevice::IdeviceService;
use std::time::Duration;

/// Lightweight summary of a USB-connected iOS device exposed to the UI without leaking `idevice` types.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IosDeviceSummary {
    pub udid: String,
    pub name: String,
    pub product_type: String,
    pub ios_version: String,
    pub build_version: String,
}

/// Fast non-blocking USB presence probe against `usbmuxd` for disconnect detection.
pub async fn is_usb_device_attached(udid: &str) -> bool {
    let Ok(Ok(mut mux)) =
        tokio::time::timeout(Duration::from_millis(600), UsbmuxdConnection::default()).await
    else {
        return false;
    };
    let Ok(Ok(devs)) = tokio::time::timeout(Duration::from_millis(600), mux.get_devices()).await
    else {
        return false;
    };
    devs.iter()
        .any(|d| d.connection_type == Connection::Usb && d.udid == udid)
}

/// Passively scans `usbmuxd` for USB-connected iOS devices and reads public untrusted metadata.
/// Returns an empty list quietly if Apple Mobile Device Service is absent or no iPhone is attached.
pub async fn scan_usb_ios_devices() -> Vec<IosDeviceSummary> {
    let Ok(Ok(mut mux)) =
        tokio::time::timeout(Duration::from_millis(800), UsbmuxdConnection::default()).await
    else {
        return Vec::new();
    };
    let Ok(Ok(devs)) = tokio::time::timeout(Duration::from_millis(800), mux.get_devices()).await
    else {
        return Vec::new();
    };
    let Ok(addr) = UsbmuxdAddr::from_env_var() else {
        return Vec::new();
    };

    let mut out = Vec::new();
    for dev in devs
        .into_iter()
        .filter(|d| d.connection_type == Connection::Usb)
    {
        let provider = dev.to_provider(addr.clone(), "achlys-sync-ios-scan");
        let (mut name, mut product_type, mut ios_version, mut build_version) = (
            format!("iPhone ({})", &dev.udid[..dev.udid.len().min(8)]),
            "iPhone".to_string(),
            String::new(),
            String::new(),
        );
        if let Ok(Ok(mut lockdown)) = tokio::time::timeout(
            Duration::from_millis(800),
            LockdownClient::connect(&provider),
        )
        .await
        {
            for (key, target) in [
                ("DeviceName", &mut name),
                ("ProductType", &mut product_type),
                ("ProductVersion", &mut ios_version),
                ("BuildVersion", &mut build_version),
            ] {
                if let Ok(Ok(val)) = tokio::time::timeout(
                    Duration::from_millis(400),
                    lockdown.get_value(Some(key), None),
                )
                .await
                {
                    if let Some(s) = val.as_string() {
                        *target = s.to_string();
                    }
                }
            }
        }
        out.push(IosDeviceSummary {
            udid: dev.udid,
            name,
            product_type,
            ios_version,
            build_version,
        });
    }
    out
}
