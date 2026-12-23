use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::watch;
use tokio_rustls::TlsConnector;
use tracing::{info, warn};

pub const DDI_REQUIRED_FILES: [&str; 3] =
    ["Image.dmg", "BuildManifest.plist", "Image.dmg.trustcache"];

const MAX_REDIRECTS: usize = 5;
const HTTP_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const HTTP_READ_TIMEOUT: Duration = Duration::from_secs(15);
const HTTP_MAX_HEADER_BYTES: usize = 32 * 1024;
const STREAM_CHUNK_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DdiFileSpec {
    pub name: &'static str,
    pub size: u64,
    pub sha256_hex: &'static str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DdiBuildManifest {
    pub ios_build: &'static str,
    pub ios_version: &'static str,
    pub ddi_tag: &'static str,
    pub source_label: &'static str,
    pub release_url: &'static str,
    pub base_url: &'static str,
    pub files: &'static [DdiFileSpec],
}

impl DdiBuildManifest {
    pub fn total_bytes(&self) -> u64 {
        self.files.iter().map(|f| f.size).sum()
    }

    pub fn file_url(&self, file: &DdiFileSpec) -> String {
        format!("{}/{}", self.base_url.trim_end_matches('/'), file.name)
    }
}

/// Verified personalized DDI for iOS 27.2 (build `24B119`) from `doronz88/DeveloperDiskImage` tag `ddi-27B52`.
/// Commit: `a9ae4c1c47105d195d860badf04c0e2a835b99d8` (same tree as release `v0.3.1`).
const DDI_FILES_27B52: &[DdiFileSpec] = &[
    DdiFileSpec {
        name: "Image.dmg",
        size: 17_084_416,
        sha256_hex: "0de55b0ccde9d5790c9c9f4e1a413225443fce7ea75acb503aca11e7d8156646",
    },
    DdiFileSpec {
        name: "BuildManifest.plist",
        size: 800_656,
        sha256_hex: "3c4eee2be4a0a853044dc32dbbd62699302b1dfd317aaf4f1cf36368b7639bb0",
    },
    DdiFileSpec {
        name: "Image.dmg.trustcache",
        size: 1_851,
        sha256_hex: "f0fb56da2829f69b8aae113584349635738e68d77c82a726ed72040890f16bf4",
    },
];

const KNOWN_DDI_MANIFESTS: &[DdiBuildManifest] = &[DdiBuildManifest {
    ios_build: "24B119",
    ios_version: "27.2",
    ddi_tag: "ddi-27B52",
    source_label: "doronz88/DeveloperDiskImage (tag ddi-27B52)",
    release_url: "https://github.com/doronz88/DeveloperDiskImage/tree/ddi-27B52/PersonalizedImages/Xcode_iOS_DDI_Personalized",
    base_url: "https://raw.githubusercontent.com/doronz88/DeveloperDiskImage/ddi-27B52/PersonalizedImages/Xcode_iOS_DDI_Personalized",
    files: DDI_FILES_27B52,
}];

/// Explicit, source-verified mapping from iOS build string to pinned DDI manifest.
/// Never guesses download URLs for unknown builds.
pub fn lookup_ddi_manifest(build_version: &str) -> Option<&'static DdiBuildManifest> {
    let trimmed = build_version.trim();
    KNOWN_DDI_MANIFESTS.iter().find(|m| m.ios_build == trimmed)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DdiConsentReason {
    MissingCache,
    CorruptCache(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DdiConsentRequest {
    pub ios_version: String,
    pub build_version: String,
    pub source_label: String,
    pub release_url: String,
    pub target_dir: PathBuf,
    pub total_bytes: u64,
    pub reason: DdiConsentReason,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DdiConsentDecision {
    Download,
    RetryCache,
    Decline,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DdiCacheValidation {
    Valid,
    Missing,
    Corrupt { detail: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DdiImportResult {
    pub target_dir: PathBuf,
    pub verified_checksums: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DdiDownloadError {
    Cancelled,
    Network(String),
    HttpStatus(u16, String),
    SizeMismatch {
        file: String,
        expected: u64,
        actual: u64,
    },
    ChecksumMismatch {
        file: String,
        expected: String,
        actual: String,
    },
    Io(String),
}

impl std::fmt::Display for DdiDownloadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Cancelled => write!(f, "download cancelled"),
            Self::Network(msg) => write!(f, "network error: {msg}"),
            Self::HttpStatus(code, url) => write!(f, "HTTP {code} from {url}"),
            Self::SizeMismatch {
                file,
                expected,
                actual,
            } => write!(
                f,
                "{file} size mismatch (expected {expected} bytes, got {actual})"
            ),
            Self::ChecksumMismatch {
                file,
                expected,
                actual,
            } => write!(
                f,
                "{file} SHA-256 mismatch (expected {expected}, got {actual})"
            ),
            Self::Io(msg) => write!(f, "filesystem error: {msg}"),
        }
    }
}

pub fn appdata_ddi_target_dir(build_version: &str) -> Option<PathBuf> {
    let appdata = std::env::var_os("APPDATA")?;
    let base = PathBuf::from(appdata).join("AchlysSync").join("ddi");
    let build = build_version.trim();
    if build.is_empty() {
        Some(base)
    } else {
        Some(base.join(build))
    }
}

pub fn build_ddi_search_paths(
    build_version: &str,
    appdata_dir: Option<PathBuf>,
    exe_path: Option<PathBuf>,
) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    let build = build_version.trim();
    let mut push_unique = |p: PathBuf| {
        if !paths.iter().any(|existing| existing == &p) {
            paths.push(p);
        }
    };

    // 1. Primary persistent per-user cache: %APPDATA%\AchlysSync\ddi\<build>.
    if let Some(appdata) = appdata_dir {
        let base = appdata.join("AchlysSync").join("ddi");
        if !build.is_empty() {
            push_unique(base.join(build));
        }
    }

    // 2. Explicit portable cache placed beside the executable (independent of cwd).
    if let Some(exe_dir) = exe_path.and_then(|p| p.parent().map(PathBuf::from)) {
        for sub in ["ddi", "resources\\ddi"] {
            let base = exe_dir.join(sub);
            if !build.is_empty() {
                push_unique(base.join(build));
            }
        }
    }

    paths
}

pub fn default_ddi_search_paths(build_version: &str) -> Vec<PathBuf> {
    build_ddi_search_paths(
        build_version,
        std::env::var_os("APPDATA").map(PathBuf::from),
        std::env::current_exe().ok(),
    )
}

fn sha256_file_hex(path: &Path) -> Result<(u64, String), std::io::Error> {
    use std::io::Read;
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; STREAM_CHUNK_BYTES];
    let mut total: u64 = 0;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total = total.saturating_add(n as u64);
    }
    Ok((total, bytes_to_hex_lower(&hasher.finalize())))
}

fn bytes_to_hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

pub fn validate_ddi_dir_against_manifest(
    dir: &Path,
    manifest: Option<&DdiBuildManifest>,
) -> DdiCacheValidation {
    let present_count = DDI_REQUIRED_FILES
        .iter()
        .filter(|name| dir.join(name).is_file())
        .count();
    if present_count == 0 {
        return DdiCacheValidation::Missing;
    }
    if present_count < DDI_REQUIRED_FILES.len() {
        let missing: Vec<&str> = DDI_REQUIRED_FILES
            .iter()
            .copied()
            .filter(|name| !dir.join(name).is_file())
            .collect();
        return DdiCacheValidation::Corrupt {
            detail: format!(
                "incomplete cache in {}, missing: {}",
                dir.display(),
                missing.join(", ")
            ),
        };
    }

    if let Some(m) = manifest {
        for spec in m.files {
            let path = dir.join(spec.name);
            match sha256_file_hex(&path) {
                Ok((actual_size, actual_hash)) => {
                    if actual_size != spec.size {
                        return DdiCacheValidation::Corrupt {
                            detail: format!(
                                "{} size mismatch (expected {} bytes, got {})",
                                spec.name, spec.size, actual_size
                            ),
                        };
                    }
                    if actual_hash != spec.sha256_hex {
                        return DdiCacheValidation::Corrupt {
                            detail: format!(
                                "{} SHA-256 mismatch (expected {}, got {})",
                                spec.name, spec.sha256_hex, actual_hash
                            ),
                        };
                    }
                }
                Err(e) => {
                    return DdiCacheValidation::Corrupt {
                        detail: format!("failed reading {}: {e}", spec.name),
                    };
                }
            }
        }
        return DdiCacheValidation::Valid;
    }

    // Unknown build: accept manually imported non-empty complete triplets.
    for name in DDI_REQUIRED_FILES {
        match std::fs::metadata(dir.join(name)) {
            Ok(meta) if meta.is_file() && meta.len() > 0 => {}
            _ => {
                return DdiCacheValidation::Corrupt {
                    detail: format!("{name} is empty or unreadable"),
                };
            }
        }
    }
    DdiCacheValidation::Valid
}

pub fn validate_ddi_dir(dir: &Path, build_version: &str) -> DdiCacheValidation {
    validate_ddi_dir_against_manifest(dir, lookup_ddi_manifest(build_version))
}

pub fn locate_verified_local_ddi(
    build_version: &str,
) -> (Option<PathBuf>, DdiCacheValidation, Vec<PathBuf>) {
    let searched = default_ddi_search_paths(build_version);
    let manifest = lookup_ddi_manifest(build_version);
    let mut first_corrupt: Option<DdiCacheValidation> = None;

    for dir in &searched {
        match validate_ddi_dir_against_manifest(dir, manifest) {
            DdiCacheValidation::Valid => {
                return (Some(dir.clone()), DdiCacheValidation::Valid, searched);
            }
            DdiCacheValidation::Corrupt { detail } => {
                warn!("Rejected corrupt DDI cache at {}: {detail}", dir.display());
                if first_corrupt.is_none() {
                    first_corrupt = Some(DdiCacheValidation::Corrupt { detail });
                }
            }
            DdiCacheValidation::Missing => {}
        }
    }

    (
        None,
        first_corrupt.unwrap_or(DdiCacheValidation::Missing),
        searched,
    )
}

fn part_path(target_dir: &Path, file_name: &str) -> PathBuf {
    target_dir.join(format!("{file_name}.part"))
}

fn cleanup_part_files(target_dir: &Path, file_names: &[&str]) {
    for name in file_names {
        let _ = std::fs::remove_file(part_path(target_dir, name));
    }
}

fn commit_part_files_atomic(target_dir: &Path, file_names: &[&str]) -> Result<(), String> {
    for name in file_names {
        let src = part_path(target_dir, name);
        let dst = target_dir.join(name);
        if dst.exists() {
            std::fs::remove_file(&dst)
                .map_err(|e| format!("remove old {} failed: {e}", dst.display()))?;
        }
        std::fs::rename(&src, &dst)
            .map_err(|e| format!("rename {} -> {} failed: {e}", src.display(), dst.display()))?;
    }
    Ok(())
}

/// Validates and imports a manually selected folder into `%APPDATA%\AchlysSync\ddi\<build>\`.
/// Verifies SHA-256 and exact sizes for known builds before writing anything to the cache.
pub fn verify_and_import_ddi_dir(
    src_dir: &Path,
    build_version: &str,
) -> Result<DdiImportResult, String> {
    let dest_dir = appdata_ddi_target_dir(build_version)
        .ok_or_else(|| "cannot resolve %APPDATA% DDI cache directory".to_string())?;
    verify_and_import_ddi_dir_to(src_dir, &dest_dir, build_version)
}

pub fn verify_and_import_ddi_dir_to(
    src_dir: &Path,
    dest_dir: &Path,
    build_version: &str,
) -> Result<DdiImportResult, String> {
    let manifest = lookup_ddi_manifest(build_version);
    match validate_ddi_dir_against_manifest(src_dir, manifest) {
        DdiCacheValidation::Valid => {}
        DdiCacheValidation::Missing => {
            return Err(format!(
                "Selected folder does not contain DDI files ({})",
                DDI_REQUIRED_FILES.join(", ")
            ));
        }
        DdiCacheValidation::Corrupt { detail } => {
            return Err(format!(
                "Selected DDI folder failed verification and was NOT imported: {detail}"
            ));
        }
    }

    if src_dir != dest_dir {
        std::fs::create_dir_all(dest_dir)
            .map_err(|e| format!("failed creating DDI cache dir {}: {e}", dest_dir.display()))?;
        cleanup_part_files(dest_dir, &DDI_REQUIRED_FILES);
        for name in DDI_REQUIRED_FILES {
            let src = src_dir.join(name);
            let tmp = part_path(dest_dir, name);
            if let Err(e) = std::fs::copy(&src, &tmp) {
                cleanup_part_files(dest_dir, &DDI_REQUIRED_FILES);
                return Err(format!("failed copying {name}: {e}"));
            }
        }
        if let Err(e) = commit_part_files_atomic(dest_dir, &DDI_REQUIRED_FILES) {
            cleanup_part_files(dest_dir, &DDI_REQUIRED_FILES);
            return Err(e);
        }
    }

    Ok(DdiImportResult {
        target_dir: dest_dir.to_path_buf(),
        verified_checksums: manifest.is_some(),
    })
}

pub fn copy_ddi_to_dir(src_dir: &Path, dest_dir: &Path) -> std::io::Result<()> {
    if src_dir == dest_dir {
        return Ok(());
    }
    std::fs::create_dir_all(dest_dir)?;
    for name in DDI_REQUIRED_FILES {
        let src = src_dir.join(name);
        let dst = dest_dir.join(name);
        let same_size = match (std::fs::metadata(&src), std::fs::metadata(&dst)) {
            (Ok(sm), Ok(dm)) => dm.is_file() && sm.len() == dm.len(),
            _ => false,
        };
        if !same_size {
            std::fs::copy(&src, &dst)?;
        }
    }
    Ok(())
}

/// Streams all files of a verified `DdiBuildManifest` to `.part` files, checks exact byte size
/// and SHA-256 checksum, then atomically renames into `target_dir`. Cleans up `.part` files on any failure.
pub async fn download_and_verify_ddi<F>(
    manifest: &DdiBuildManifest,
    target_dir: &Path,
    cancel_rx: &mut watch::Receiver<bool>,
    mut on_progress: F,
) -> Result<(), DdiDownloadError>
where
    F: FnMut(u64, u64, &str),
{
    let names: Vec<&str> = manifest.files.iter().map(|f| f.name).collect();
    std::fs::create_dir_all(target_dir).map_err(|e| DdiDownloadError::Io(e.to_string()))?;
    cleanup_part_files(target_dir, &names);

    let total_bytes = manifest.total_bytes();
    let mut completed_before: u64 = 0;

    for spec in manifest.files {
        let url = manifest.file_url(spec);
        let tmp_path = part_path(target_dir, spec.name);
        let res = download_single_file_https(
            &url,
            &tmp_path,
            spec,
            cancel_rx,
            completed_before,
            total_bytes,
            &mut on_progress,
        )
        .await;
        if let Err(err) = res {
            cleanup_part_files(target_dir, &names);
            return Err(err);
        }
        completed_before = completed_before.saturating_add(spec.size);
    }

    if let Err(msg) = commit_part_files_atomic(target_dir, &names) {
        cleanup_part_files(target_dir, &names);
        return Err(DdiDownloadError::Io(msg));
    }

    info!(
        "Downloaded and verified DDI {} ({} bytes) into {}",
        manifest.ddi_tag,
        total_bytes,
        target_dir.display()
    );
    Ok(())
}

struct ParsedHttpsUrl {
    host: String,
    authority: String,
    port: u16,
    path: String,
}

fn parse_https_url(url: &str) -> Result<ParsedHttpsUrl, DdiDownloadError> {
    let rest = url
        .strip_prefix("https://")
        .ok_or_else(|| DdiDownloadError::Network(format!("refusing non-HTTPS URL: {url}")))?;
    let auth_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..auth_end];
    if authority.is_empty() {
        return Err(DdiDownloadError::Network(format!("missing host in {url}")));
    }
    let path_part = &rest[auth_end..];
    let hostport = authority.rsplit('@').next().unwrap_or(authority);
    let (host, port_str) = if let Some(after) = hostport.strip_prefix('[') {
        let close = after
            .find(']')
            .ok_or_else(|| DdiDownloadError::Network(format!("bad IPv6 host in {url}")))?;
        let h = &after[..close];
        let p = after[close + 1..].strip_prefix(':');
        (h.to_string(), p)
    } else if let Some((h, p)) = hostport.rsplit_once(':') {
        (h.to_string(), Some(p))
    } else {
        (hostport.to_string(), None)
    };
    if host.is_empty() {
        return Err(DdiDownloadError::Network(format!("empty host in {url}")));
    }
    let port = match port_str {
        Some(p) => p
            .parse::<u16>()
            .map_err(|_| DdiDownloadError::Network(format!("invalid port in {url}")))?,
        None => 443,
    };
    let path = if path_part.is_empty() || path_part.starts_with(['?', '#']) {
        format!("/{path_part}")
    } else {
        path_part.to_string()
    };
    Ok(ParsedHttpsUrl {
        host,
        authority: hostport.to_string(),
        port,
        path,
    })
}

fn resolve_https_redirect(base: &str, location: &str) -> Result<String, DdiDownloadError> {
    if location.starts_with("https://") {
        return Ok(location.to_string());
    }
    if location.starts_with("http://") {
        return Err(DdiDownloadError::Network(format!(
            "refusing insecure redirect to HTTP: {location}"
        )));
    }
    let parsed = parse_https_url(base)?;
    if let Some(abs) = location.strip_prefix('/') {
        Ok(format!("https://{}/{abs}", parsed.authority))
    } else {
        let dir = match parsed.path.rfind('/') {
            Some(i) => &parsed.path[..=i],
            None => "/",
        };
        Ok(format!("https://{}{dir}{location}", parsed.authority))
    }
}

fn build_tls_connector() -> Result<TlsConnector, DdiDownloadError> {
    let provider = rustls::crypto::CryptoProvider::get_default()
        .cloned()
        .ok_or_else(|| DdiDownloadError::Network("TLS crypto provider not initialized".into()))?;
    let roots = rustls::RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| DdiDownloadError::Network(format!("TLS init failed: {e}")))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(TlsConnector::from(Arc::new(config)))
}

async fn download_single_file_https<F>(
    initial_url: &str,
    tmp_path: &Path,
    spec: &DdiFileSpec,
    cancel_rx: &mut watch::Receiver<bool>,
    completed_before: u64,
    total_bytes: u64,
    on_progress: &mut F,
) -> Result<(), DdiDownloadError>
where
    F: FnMut(u64, u64, &str),
{
    let connector = build_tls_connector()?;
    let mut current_url = initial_url.to_string();

    for _ in 0..=MAX_REDIRECTS {
        if *cancel_rx.borrow() {
            return Err(DdiDownloadError::Cancelled);
        }
        let parsed = parse_https_url(&current_url)?;
        let tcp = tokio::select! {
            biased;
            _ = cancel_rx.changed() => return Err(DdiDownloadError::Cancelled),
            res = tokio::time::timeout(
                HTTP_CONNECT_TIMEOUT,
                TcpStream::connect((parsed.host.as_str(), parsed.port)),
            ) => res
                .map_err(|_| DdiDownloadError::Network(format!("connection timed out ({})", parsed.host)))?
                .map_err(|e| DdiDownloadError::Network(format!("connect {} failed: {e}", parsed.host)))?,
        };
        let server_name = rustls::pki_types::ServerName::try_from(parsed.host.clone())
            .map_err(|_| DdiDownloadError::Network(format!("invalid TLS host: {}", parsed.host)))?;
        let mut tls = tokio::select! {
            biased;
            _ = cancel_rx.changed() => return Err(DdiDownloadError::Cancelled),
            res = tokio::time::timeout(HTTP_CONNECT_TIMEOUT, connector.connect(server_name, tcp)) => res
                .map_err(|_| DdiDownloadError::Network(format!("TLS handshake timed out ({})", parsed.host)))?
                .map_err(|e| DdiDownloadError::Network(format!("TLS handshake failed ({}): {e}", parsed.host)))?,
        };

        let req = format!(
            "GET {} HTTP/1.1\r\nHost: {}\r\nUser-Agent: AchlysSync/0.4.0\r\nAccept: */*\r\nConnection: close\r\n\r\n",
            parsed.path, parsed.authority
        );
        tls.write_all(req.as_bytes())
            .await
            .map_err(|e| DdiDownloadError::Network(format!("request write failed: {e}")))?;
        tls.flush()
            .await
            .map_err(|e| DdiDownloadError::Network(format!("request flush failed: {e}")))?;

        let mut head_buf = Vec::with_capacity(2048);
        let mut chunk = vec![0u8; STREAM_CHUNK_BYTES];
        let head_end = loop {
            if let Some(pos) = head_buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos;
            }
            if head_buf.len() >= HTTP_MAX_HEADER_BYTES {
                return Err(DdiDownloadError::Network("HTTP headers too large".into()));
            }
            let n = tokio::select! {
                biased;
                _ = cancel_rx.changed() => return Err(DdiDownloadError::Cancelled),
                res = tokio::time::timeout(HTTP_READ_TIMEOUT, tls.read(&mut chunk)) => res
                    .map_err(|_| DdiDownloadError::Network("timed out waiting for HTTP headers".into()))?
                    .map_err(|e| DdiDownloadError::Network(format!("read failed: {e}")))?,
            };
            if n == 0 {
                return Err(DdiDownloadError::Network(
                    "connection closed before HTTP headers".into(),
                ));
            }
            head_buf.extend_from_slice(&chunk[..n]);
        };

        let (status, headers) = parse_http_head(&head_buf[..head_end])?;
        if matches!(status, 301 | 302 | 303 | 307 | 308) {
            let loc = headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("location"))
                .map(|(_, v)| v.as_str())
                .ok_or_else(|| DdiDownloadError::HttpStatus(status, current_url.clone()))?;
            current_url = resolve_https_redirect(&current_url, loc)?;
            continue;
        }
        if status != 200 {
            return Err(DdiDownloadError::HttpStatus(status, current_url));
        }

        let is_chunked = headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("transfer-encoding"))
            .is_some_and(|(_, v)| v.to_ascii_lowercase().contains("chunked"));
        if is_chunked {
            return Err(DdiDownloadError::Network(
                "unexpected chunked transfer encoding".into(),
            ));
        }

        let mut out_file = std::fs::File::create(tmp_path).map_err(|e| {
            DdiDownloadError::Io(format!("create {} failed: {e}", tmp_path.display()))
        })?;
        let mut hasher = Sha256::new();
        let mut written: u64 = 0;

        let initial_body = &head_buf[head_end + 4..];
        if !initial_body.is_empty() {
            written =
                write_and_hash_checked(&mut out_file, &mut hasher, initial_body, written, spec)?;
            on_progress(
                completed_before.saturating_add(written),
                total_bytes,
                spec.name,
            );
        }

        loop {
            let n = tokio::select! {
                biased;
                _ = cancel_rx.changed() => return Err(DdiDownloadError::Cancelled),
                res = tokio::time::timeout(HTTP_READ_TIMEOUT, tls.read(&mut chunk)) => res
                    .map_err(|_| DdiDownloadError::Network(format!("timed out downloading {}", spec.name)))?
                    .map_err(|e| DdiDownloadError::Network(format!("stream read error for {}: {e}", spec.name)))?,
            };
            if n == 0 {
                break;
            }
            written =
                write_and_hash_checked(&mut out_file, &mut hasher, &chunk[..n], written, spec)?;
            on_progress(
                completed_before.saturating_add(written),
                total_bytes,
                spec.name,
            );
        }

        use std::io::Write;
        out_file
            .flush()
            .map_err(|e| DdiDownloadError::Io(format!("flush {} failed: {e}", spec.name)))?;
        drop(out_file);

        if written != spec.size {
            return Err(DdiDownloadError::SizeMismatch {
                file: spec.name.to_string(),
                expected: spec.size,
                actual: written,
            });
        }
        let actual_hash = bytes_to_hex_lower(&hasher.finalize());
        if actual_hash != spec.sha256_hex {
            return Err(DdiDownloadError::ChecksumMismatch {
                file: spec.name.to_string(),
                expected: spec.sha256_hex.to_string(),
                actual: actual_hash,
            });
        }
        return Ok(());
    }

    Err(DdiDownloadError::Network(format!(
        "too many redirects downloading {}",
        spec.name
    )))
}

fn write_and_hash_checked(
    file: &mut std::fs::File,
    hasher: &mut Sha256,
    data: &[u8],
    written: u64,
    spec: &DdiFileSpec,
) -> Result<u64, DdiDownloadError> {
    use std::io::Write;
    let next = written.saturating_add(data.len() as u64);
    if next > spec.size {
        return Err(DdiDownloadError::SizeMismatch {
            file: spec.name.to_string(),
            expected: spec.size,
            actual: next,
        });
    }
    file.write_all(data)
        .map_err(|e| DdiDownloadError::Io(format!("write {} failed: {e}", spec.name)))?;
    hasher.update(data);
    Ok(next)
}

fn parse_http_head(head: &[u8]) -> Result<(u16, Vec<(String, String)>), DdiDownloadError> {
    let text = std::str::from_utf8(head)
        .map_err(|_| DdiDownloadError::Network("non-UTF-8 HTTP headers".into()))?;
    let mut lines = text.split("\r\n");
    let status_line = lines
        .next()
        .ok_or_else(|| DdiDownloadError::Network("empty HTTP response".into()))?;
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| {
            DdiDownloadError::Network(format!("malformed status line: {status_line}"))
        })?;
    let mut headers = Vec::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.push((k.trim().to_string(), v.trim().to_string()));
        }
    }
    Ok((status, headers))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_test_dir(label: &str) -> PathBuf {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        std::env::temp_dir().join(format!("achlys_ddi_{label}_{stamp}"))
    }

    #[test]
    fn build_to_asset_mapping_is_explicit_and_exact() {
        let m = lookup_ddi_manifest("24B119").expect("iOS 27.2 (24B119) must be mapped");
        assert_eq!(m.ddi_tag, "ddi-27B52");
        assert_eq!(m.ios_version, "27.2");
        assert_eq!(m.total_bytes(), 17_084_416 + 800_656 + 1_851);
        assert_eq!(m.files.len(), 3);
        assert_eq!(
            m.file_url(&m.files[0]),
            "https://raw.githubusercontent.com/doronz88/DeveloperDiskImage/ddi-27B52/PersonalizedImages/Xcode_iOS_DDI_Personalized/Image.dmg"
        );
        // Unknown builds must never be guessed.
        assert!(lookup_ddi_manifest("24B120").is_none());
        assert!(lookup_ddi_manifest("22A3354").is_none());
        assert!(lookup_ddi_manifest("").is_none());
    }

    #[test]
    fn checksum_verification_accepts_match_and_rejects_mismatch() {
        let root = temp_test_dir("verify");
        std::fs::create_dir_all(&root).unwrap();
        let data = b"hello ddi";
        let expected_hash = bytes_to_hex_lower(&Sha256::digest(data));
        std::fs::write(root.join("Image.dmg"), data).unwrap();
        std::fs::write(root.join("BuildManifest.plist"), data).unwrap();
        std::fs::write(root.join("Image.dmg.trustcache"), data).unwrap();

        let files: &[DdiFileSpec] = Box::leak(Box::new([
            DdiFileSpec {
                name: "Image.dmg",
                size: data.len() as u64,
                sha256_hex: Box::leak(expected_hash.clone().into_boxed_str()),
            },
            DdiFileSpec {
                name: "BuildManifest.plist",
                size: data.len() as u64,
                sha256_hex: Box::leak(expected_hash.clone().into_boxed_str()),
            },
            DdiFileSpec {
                name: "Image.dmg.trustcache",
                size: data.len() as u64,
                sha256_hex: Box::leak(expected_hash.clone().into_boxed_str()),
            },
        ]));
        let manifest = DdiBuildManifest {
            ios_build: "TEST",
            ios_version: "0.0",
            ddi_tag: "test",
            source_label: "test",
            release_url: "https://example.invalid",
            base_url: "https://example.invalid",
            files,
        };

        assert_eq!(
            validate_ddi_dir_against_manifest(&root, Some(&manifest)),
            DdiCacheValidation::Valid
        );

        // Flip one byte (same size) -> checksum mismatch.
        std::fs::write(root.join("Image.dmg.trustcache"), b"hello ddj").unwrap();
        match validate_ddi_dir_against_manifest(&root, Some(&manifest)) {
            DdiCacheValidation::Corrupt { detail } => {
                assert!(detail.contains("Image.dmg.trustcache"));
                assert!(detail.contains("SHA-256 mismatch"));
            }
            other => panic!("expected Corrupt, got {other:?}"),
        }

        // Wrong size -> size mismatch.
        std::fs::write(root.join("Image.dmg.trustcache"), b"short").unwrap();
        match validate_ddi_dir_against_manifest(&root, Some(&manifest)) {
            DdiCacheValidation::Corrupt { detail } => {
                assert!(detail.contains("size mismatch"));
            }
            other => panic!("expected Corrupt, got {other:?}"),
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn corrupt_or_incomplete_cache_is_rejected_and_not_imported() {
        let root = temp_test_dir("corrupt");
        let src = root.join("src");
        let dst = root.join("dst");
        std::fs::create_dir_all(&src).unwrap();

        // Missing files -> Missing.
        assert_eq!(
            validate_ddi_dir(&src, "24B119"),
            DdiCacheValidation::Missing
        );

        // Incomplete directory -> Corrupt.
        std::fs::write(src.join("Image.dmg"), b"partial").unwrap();
        match validate_ddi_dir(&src, "24B119") {
            DdiCacheValidation::Corrupt { detail } => {
                assert!(detail.contains("incomplete cache"));
            }
            other => panic!("expected Corrupt, got {other:?}"),
        }

        // Full triplet with wrong content for known build 24B119 -> rejected before import.
        std::fs::write(src.join("BuildManifest.plist"), b"bad").unwrap();
        std::fs::write(src.join("Image.dmg.trustcache"), b"bad").unwrap();
        let err = verify_and_import_ddi_dir_to(&src, &dst, "24B119").unwrap_err();
        assert!(err.contains("failed verification"));
        assert!(!dst.exists(), "corrupt import must not create target cache");

        // Unknown build with valid non-empty triplet -> imports cleanly without checksum claim.
        let imported = verify_and_import_ddi_dir_to(&src, &dst, "99Z999").unwrap();
        assert!(!imported.verified_checksums);
        assert_eq!(validate_ddi_dir(&dst, "99Z999"), DdiCacheValidation::Valid);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn search_paths_only_check_appdata_and_exe_not_spike() {
        let appdata = PathBuf::from(r"C:\Users\u\AppData\Roaming");
        let exe = PathBuf::from(r"D:\repo\dist\Achlys-Sync\AchlysSync.exe");
        let paths = build_ddi_search_paths("24B119", Some(appdata), Some(exe));
        assert_eq!(
            paths[0],
            PathBuf::from(r"C:\Users\u\AppData\Roaming\AchlysSync\ddi\24B119")
        );
        assert_eq!(
            paths[1],
            PathBuf::from(r"D:\repo\dist\Achlys-Sync\ddi\24B119")
        );
        assert!(!paths
            .iter()
            .any(|p| p.to_string_lossy().contains("iphone_spike")));
    }

    #[test]
    fn redirect_refuses_http_downgrade() {
        let ok = resolve_https_redirect(
            "https://raw.githubusercontent.com/a/b/c",
            "https://objects.githubusercontent.com/x",
        )
        .unwrap();
        assert_eq!(ok, "https://objects.githubusercontent.com/x");
        assert!(resolve_https_redirect(
            "https://raw.githubusercontent.com/a/b/c",
            "http://example.com/evil"
        )
        .is_err());
    }
}
