use crate::state::{AppError, AppResult};
use std::net::IpAddr;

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
    let valid_host = trimmed.chars().all(|c| {
        c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_')
    }) && !trimmed.starts_with('-')
        && !trimmed.ends_with('.');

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
    let port: u16 = trimmed.parse().map_err(|_| {
        AppError::InvalidInput("Port must be a number between 1 and 65535".into())
    })?;
    if port == 0 {
        return Err(AppError::InvalidInput(
            "Port must be between 1 and 65535".into(),
        ));
    }
    Ok(port)
}

/// Validates Android Wireless Debugging 6-digit pairing code without logging its value.
pub fn validate_pairing_code(raw: &str) -> AppResult<String> {
    let digits: String = raw.trim().chars().filter(|c| !c.is_ascii_whitespace() && *c != '-').collect();
    if digits.len() != 6 || !digits.chars().all(|c| c.is_ascii_digit()) {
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
    let forbidden = " ;'\"*$?&`#\\|<>[]{}()!~\r\n\t";
    if trimmed.chars().any(|c| forbidden.contains(c)) {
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
