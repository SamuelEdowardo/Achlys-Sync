use crate::state::{AppError, AppResult};
use std::net::IpAddr;
use std::sync::atomic::{compiler_fence, Ordering};

/// Validates an IPv4/IPv6 literal or a safe local hostname for ADB wireless connections.
pub fn validate_ip_or_host(raw: &str) -> AppResult<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(AppError::InvalidInput(
            "IP address or host must not be empty".into(),
        ));
    }
    if trimmed.len() > 253 {
        return Err(AppError::InvalidInput("Host value is too long".into()));
    }
    if trimmed.parse::<IpAddr>().is_ok() {
        return Ok(trimmed.to_string());
    }
    let valid_host = !trimmed.starts_with('-')
        && !trimmed.starts_with('.')
        && !trimmed.ends_with('.')
        && !trimmed.contains("..")
        && trimmed
            .split('.')
            .all(|label| !label.is_empty() && !label.starts_with('-') && !label.ends_with('-'))
        && trimmed
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-'));

    if !valid_host {
        return Err(AppError::InvalidInput(
            "Enter a valid IPv4 address (for example 192.168.1.25) or local hostname".into(),
        ));
    }
    Ok(trimmed.to_string())
}

pub fn validate_port(raw: &str) -> AppResult<u16> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(AppError::InvalidInput("Port must not be empty".into()));
    }
    let port: u16 = trimmed
        .parse()
        .map_err(|_| AppError::InvalidInput("Port must be a number between 1 and 65535".into()))?;
    if port == 0 {
        return Err(AppError::InvalidInput(
            "Port must be between 1 and 65535".into(),
        ));
    }
    Ok(port)
}

/// Validates Android Wireless Debugging 6-digit pairing code without logging its value.
pub fn validate_pairing_code(raw: &str) -> AppResult<String> {
    let mut digits: String = raw
        .trim()
        .chars()
        .filter(|c| !c.is_ascii_whitespace() && *c != '-')
        .collect();
    if digits.len() != 6 || !digits.chars().all(|c| c.is_ascii_digit()) {
        zeroize_string(&mut digits);
        return Err(AppError::InvalidInput(
            "Pairing code must be 6 digits from Android Wireless Debugging".into(),
        ));
    }
    Ok(digits)
}

pub fn validate_serial(serial: &str) -> AppResult<()> {
    let trimmed = serial.trim();
    if trimmed.is_empty() || trimmed.len() > 128 {
        return Err(AppError::InvalidInput("Invalid device serial".into()));
    }
    if trimmed.starts_with('-') {
        return Err(AppError::InvalidInput(
            "Device serial must not start with '-'".into(),
        ));
    }
    let forbidden = " ;'\"*$?&`#\\|<>[]{}()!~\r\n\t";
    if trimmed
        .chars()
        .any(|c| !c.is_ascii() || c.is_ascii_control() || forbidden.contains(c))
    {
        return Err(AppError::InvalidInput(
            "Device serial contains forbidden characters".into(),
        ));
    }
    Ok(())
}

/// Validates a DNS-SD / mDNS service name discovered by ADB.
pub fn validate_mdns_service_name(name: &str) -> AppResult<String> {
    let trimmed = name.trim();
    if trimmed.is_empty() || trimmed.len() > 253 {
        return Err(AppError::InvalidInput("Invalid mDNS service name".into()));
    }
    if trimmed.starts_with('-') || trimmed.starts_with('.') || trimmed.contains("..") {
        return Err(AppError::InvalidInput(
            "Discovered service name has invalid boundaries".into(),
        ));
    }
    let valid = trimmed
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    if !valid {
        return Err(AppError::InvalidInput(
            "Discovered service name contains invalid characters".into(),
        ));
    }
    Ok(trimmed.to_string())
}

/// Overwrites sensitive byte slices in place with volatile writes so secrets do not linger in freed RAM.
pub fn zeroize_bytes(bytes: &mut [u8]) {
    for b in bytes.iter_mut() {
        // SAFETY: `b` points to an initialized byte in the exclusive mutable slice.
        unsafe {
            std::ptr::write_volatile(b as *mut u8, 0);
        }
    }
    compiler_fence(Ordering::SeqCst);
}

/// Zeroes active capacity of a UTF-8 buffer before clearing its length.
pub fn zeroize_string(s: &mut String) {
    // SAFETY: Overwriting allocated UTF-8 backing storage with ASCII `0x00` keeps valid UTF-8,
    // and we immediately clear length to zero afterward.
    unsafe {
        let vec = s.as_mut_vec();
        zeroize_bytes(vec.as_mut_slice());
        vec.clear();
    }
}
